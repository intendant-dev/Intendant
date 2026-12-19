//! WebRTC-based display transport.
//!
//! A `DisplaySession` connects a platform-native capture backend to one or more
//! WebRTC peers through a shared multi-codec, multi-layer encoder pool. The
//! pipeline is:
//!
//! ```text
//! [CaptureBackend] --mpsc(4)--> [capture bridge] --I420 feed--> [EncoderPool]
//!                                     |                              |
//!                              latest_frame (RwLock)          per-codec/RID
//!                                                             subscriptions
//!                                                            /      |      \
//!                                                   [WebRtcPeer] [WebRtcPeer] ...
//!                                                        |
//!                                                 track.write_sample()
//! ```
//!
//! Backpressure rules:
//! - PipeWire -> tokio: bounded `mpsc(4)`, frames dropped via `try_send`.
//! - Capture bridge -> encoder pool: latest-wins I420 feed.
//! - Encoder pool subscriptions: `broadcast(16)`, lagging peer forwarders skip.
//! - Per-peer forwarders run inside `WebRtcPeer` and write only negotiated
//!   codec/RID frames.
//! - `latest_frame`: always overwritten, latest-wins.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc, Mutex, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use intendant_core::error::CallerError;

pub mod aggregator;
pub mod capture;
pub mod clipboard;
pub mod encode;
pub mod forward;
pub(crate) mod input_queue;
/// Absolute bound used by both the caller's per-connection handoff and the
/// display session's ordered browser-input queue. Keeping one exported value
/// prevents the transport shim from growing a larger hidden backlog.
pub const BROWSER_INPUT_QUEUE_HARD_CAP: usize = input_queue::INPUT_QUEUE_HARD_CAP;
const BROWSER_CLIPBOARD_TASK_HARD_CAP: usize = 64;
pub mod input_telemetry;
pub mod keymap;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "macos")]
pub mod macos_keymap;
pub mod synthetic;
pub mod tile;
pub mod tile_socket;
pub mod twcc_tap;
pub mod visual_marker;
#[cfg(target_os = "linux")]
pub mod wayland;
pub mod webrtc;
#[cfg(windows)]
pub mod windows;
#[cfg(windows)]
pub mod windows_keymap;
#[cfg(target_os = "linux")]
pub mod x11;
#[cfg(target_os = "linux")]
pub mod x11_input;

// ---------------------------------------------------------------------------
// Display enumeration
// ---------------------------------------------------------------------------

/// Information about a single physical display.
///
/// `id` is the intendant-stable identifier (0 = primary / user session default).
/// `platform_id` carries the native display identifier (CGDisplayID on macOS,
/// X11 screen number, PipeWire node_id on Wayland).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayInfo {
    /// Intendant-stable display ID.  0 is always the primary display.
    pub id: u32,
    /// Platform-native display identifier.
    pub platform_id: u64,
    /// Human-readable name (e.g. "Built-in Retina Display", "HDMI-1").
    pub name: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Whether this display is the primary / main display.
    pub is_primary: bool,
    /// What this entry captures. Most platforms currently expose physical
    /// displays; macOS also exposes individual native windows.
    #[serde(default)]
    pub kind: DisplayInfoKind,
    /// Owning application for window entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_name: Option<String>,
    /// Native window title for window entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DisplayInfoKind {
    #[default]
    Display,
    Window,
}

/// Enumerate displays available on the current platform.
///
/// Returns a list of `DisplayInfo` with the primary display at index 0 (id=0).
/// On single-monitor setups this returns exactly one entry.  If enumeration
/// fails, returns a single fallback entry with default resolution.
///
/// Note: on Wayland, platform enumeration cannot know the true capture
/// resolution before a portal session is opened — it returns a placeholder.
/// Callers that have access to the live session registry should prefer
/// [`enumerate_displays_with_sessions`], which patches each entry with the
/// session's actual stream resolution.
/// Single-flight + short-TTL guard for platform enumeration. The platform
/// enumerators block on OS capture services (macOS `SCShareableContent`
/// parks a thread on a WindowServer callback; X11 round-trips the display
/// connection). Uncoalesced hammering — a browser pool re-fetching
/// `/api/displays` over kept-alive connections — degrades those services
/// until the callback never fires, and every subsequent caller parks with
/// it (2026-07-13 soak: all tokio workers wedged in
/// `SCShareableContent::get`, daemon unresponsive, RSS climbing). One
/// enumeration in flight at a time; results are fresh enough for 2s.
static ENUM_CACHE: Mutex<Option<(Instant, Vec<DisplayInfo>)>> = Mutex::const_new(None);
static ENUM_FLIGHT: Mutex<()> = Mutex::const_new(());
const ENUM_CACHE_TTL: Duration = Duration::from_secs(2);

pub async fn enumerate_displays() -> Vec<DisplayInfo> {
    // Synthetic display mode (headless test rigs): serve the deterministic
    // synthetic list and never touch a platform enumerator (macOS SCK's
    // SCShareableContent is itself a TCC-gated capture-API call). Inert
    // unless the embedder's fail-closed gate armed it — see the module docs.
    if synthetic::armed() {
        return synthetic::enumerate_displays();
    }
    if let Some((at, cached)) = ENUM_CACHE.lock().await.as_ref() {
        if at.elapsed() < ENUM_CACHE_TTL && !cached.is_empty() {
            return cached.clone();
        }
    }
    let _flight = ENUM_FLIGHT.lock().await;
    // Re-check under the flight lock: a concurrent caller may have just
    // refreshed the cache while this one waited on it.
    if let Some((at, cached)) = ENUM_CACHE.lock().await.as_ref() {
        if at.elapsed() < ENUM_CACHE_TTL && !cached.is_empty() {
            return cached.clone();
        }
    }
    let displays = enumerate_displays_platform().await;
    let displays = if displays.is_empty() {
        // macOS ScreenCaptureKit may not be ready on first call (TCC prompt,
        // cold start). Retry once after a brief delay before falling back.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let retry = enumerate_displays_platform().await;
        if retry.is_empty() {
            return vec![DisplayInfo {
                id: 0,
                platform_id: 0,
                name: "Default Display".to_string(),
                width: 1920,
                height: 1080,
                is_primary: true,
                kind: DisplayInfoKind::Display,
                application_name: None,
                window_title: None,
            }];
            // Deliberately uncached: the fallback answers "enumeration
            // failed", and the next caller should retry the real thing.
        } else {
            retry
        }
    } else {
        displays
    };
    *ENUM_CACHE.lock().await = Some((Instant::now(), displays.clone()));
    displays
}

/// Enumerate displays and overlay each entry with the live resolution from
/// its active capture session, when one exists.
///
/// This exists because [`enumerate_displays`] cannot see the session registry
/// and therefore cannot report the true resolution on Wayland, where the
/// portal grants a stream at whatever size it likes (often a downscale of the
/// compositor resolution). Agents calling `list_displays` need the true
/// capture size so their click coordinates match the screenshot they receive.
pub async fn enumerate_displays_with_sessions(
    registry: &Option<SharedSessionRegistry>,
) -> Vec<DisplayInfo> {
    let mut displays = enumerate_displays().await;
    if let Some(reg) = registry.as_ref() {
        let reg = reg.read().await;
        for d in &mut displays {
            if let Some(session) = reg.get(d.id) {
                let (w, h) = session.resolution();
                if w > 0 && h > 0 {
                    d.width = w;
                    d.height = h;
                }
            }
        }
    }
    displays
}

/// Platform-specific display enumeration.
#[cfg(target_os = "macos")]
async fn enumerate_displays_platform() -> Vec<DisplayInfo> {
    macos::enumerate_displays().await
}

#[cfg(target_os = "linux")]
async fn enumerate_displays_platform() -> Vec<DisplayInfo> {
    // Try X11 first (works on both X11 sessions and Xwayland).
    let displays = x11::enumerate_displays().await;
    if !displays.is_empty() {
        return displays;
    }
    // On pure Wayland (no Xwayland), the portal doesn't expose enumeration
    // but we return a placeholder so callers know a display exists.
    if std::env::var("WAYLAND_DISPLAY").is_ok() {
        return wayland::enumerate_displays().await;
    }
    Vec::new()
}

/// Enumerate Windows displays via DXGI output enumeration (the same DXGI
/// objects the Desktop Duplication capture backend uses). Returns an empty
/// `Vec` on failure; [`enumerate_displays`] then supplies a fallback entry.
#[cfg(target_os = "windows")]
async fn enumerate_displays_platform() -> Vec<DisplayInfo> {
    windows::enumerate_displays().await
}

// ---------------------------------------------------------------------------
// Core types
// ---------------------------------------------------------------------------

/// A raw, uncompressed video frame from the capture backend.
pub struct Frame {
    pub data: Vec<u8>,
    pub format: FrameFormat,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub timestamp: Instant,
    /// Platform-native damage metadata for this exact frame, when available.
    ///
    /// ScreenCaptureKit delivers dirty rects alongside the sample buffer; the
    /// tile bridge consumes them before falling back to polling/frame-diff.
    pub dirty_rects: Option<Vec<capture::damage::Rect>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameFormat {
    Bgra,
    Rgba,
}

/// Encoded video frame -- shared across peers, each peer packetizes independently.
///
/// Carries a [`encode::PayloadSpec`] so the per-peer WebRTC driver can
/// verify the frame matches the peer-negotiated RTP codec before packetizing.
/// H.264 frames in particular need the full spec (profile-level-id +
/// packetization-mode) because browser negotiation discriminates parameter
/// sets, not just codec names.
#[derive(Clone)]
pub struct EncodedFrame {
    /// Encoded payload. `Bytes` (not `Vec<u8>`) so the per-peer WebRTC
    /// drivers can hand the payload to the RTP packetizer with a
    /// refcount bump instead of copying the whole frame once per peer
    /// per frame.
    pub data: bytes::Bytes,
    pub pts_ms: u64,
    pub duration_ms: u64,
    pub is_keyframe: bool,
    /// Codec + fmtp identity of this frame. Set by the encoder at
    /// construction time; propagated unchanged through the pipeline.
    pub payload_spec: encode::PayloadSpec,
}

/// Browser input event -- carries DOM key identifiers and normalised mouse
/// coordinates (0.0..1.0).
///
/// Phase 1: physical key semantics only.  The `code` field (DOM physical key
/// position) is used for injection; the `key` field is carried but not used.
/// Non-US keyboard layouts will produce incorrect character output.  A future
/// phase will add character-level injection via the `key` field where the
/// platform supports it.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "t")]
pub enum InputEvent {
    #[serde(rename = "kd")]
    KeyDown {
        code: String,
        key: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    },
    #[serde(rename = "ku")]
    KeyUp {
        code: String,
        key: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
        meta: bool,
    },
    #[serde(rename = "md")]
    MouseDown { x: f64, y: f64, b: u8 },
    #[serde(rename = "mu")]
    MouseUp { x: f64, y: f64, b: u8 },
    #[serde(rename = "mm")]
    MouseMove {
        x: f64,
        y: f64,
        #[serde(default)]
        buttons: u8,
    },
    #[serde(rename = "sc")]
    Scroll { x: f64, y: f64, dx: f64, dy: f64 },
}

impl InputEvent {
    pub(crate) fn wire_tag(&self) -> &'static str {
        match self {
            Self::KeyDown { .. } => "kd",
            Self::KeyUp { .. } => "ku",
            Self::MouseDown { .. } => "md",
            Self::MouseUp { .. } => "mu",
            Self::MouseMove { .. } => "mm",
            Self::Scroll { .. } => "sc",
        }
    }
}

/// Live browser-input authority plus an optional monotonic authority revision.
///
/// A versioned admission snapshots the revision around the live predicate;
/// the pump requires that exact revision immediately before injection. This
/// closes fast A -> B -> A handoffs where an identity-only predicate could be
/// true again before an asynchronous reset observer runs.
#[derive(Clone)]
pub struct BrowserInputAuthorization {
    predicate: Arc<dyn Fn() -> bool + Send + Sync>,
    revision: Option<Arc<std::sync::atomic::AtomicU64>>,
}

impl BrowserInputAuthorization {
    pub fn new(predicate: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            predicate,
            revision: None,
        }
    }

    pub fn versioned(
        predicate: Arc<dyn Fn() -> bool + Send + Sync>,
        revision: Arc<std::sync::atomic::AtomicU64>,
    ) -> Self {
        Self {
            predicate,
            revision: Some(revision),
        }
    }

    fn with_predicate(&self, predicate: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            predicate,
            revision: self.revision.clone(),
        }
    }

    /// Return the stable revision under which this event may be admitted.
    /// A concurrent transition drops the event; the browser's next frame can
    /// retry under the settled state.
    fn admission_revision(&self) -> Result<Option<u64>, ()> {
        let before = self
            .revision
            .as_ref()
            .map(|revision| revision.load(Ordering::SeqCst));
        if !(self.predicate)() {
            return Err(());
        }
        let after = self
            .revision
            .as_ref()
            .map(|revision| revision.load(Ordering::SeqCst));
        if before == after {
            Ok(after)
        } else {
            Err(())
        }
    }

    fn remains_current(&self, admitted_revision: Option<u64>) -> bool {
        let before = self
            .revision
            .as_ref()
            .map(|revision| revision.load(Ordering::SeqCst));
        if before != admitted_revision || !(self.predicate)() {
            return false;
        }
        self.revision
            .as_ref()
            .map(|revision| revision.load(Ordering::SeqCst))
            == admitted_revision
    }
}

#[derive(Default)]
struct SourceHeldEdges {
    keys: HashSet<String>,
    buttons: HashSet<u8>,
    queue_generation: Option<u64>,
}

impl SourceHeldEdges {
    fn observe(&mut self, event: &InputEvent, queue_generation: u64) {
        if self.queue_generation != Some(queue_generation) {
            self.keys.clear();
            self.buttons.clear();
            self.queue_generation = Some(queue_generation);
        }
        match event {
            InputEvent::KeyDown { code, .. } => {
                self.keys.insert(code.clone());
            }
            InputEvent::KeyUp { code, .. } => {
                self.keys.remove(code);
            }
            InputEvent::MouseDown { b, .. } => {
                self.buttons.insert(*b);
            }
            InputEvent::MouseUp { b, .. } => {
                self.buttons.remove(b);
            }
            InputEvent::MouseMove { .. } | InputEvent::Scroll { .. } => {}
        }
    }

    fn take_active(&mut self, queue_generation: u64) -> bool {
        let active = self.queue_generation == Some(queue_generation)
            && (!self.keys.is_empty() || !self.buttons.is_empty());
        self.keys.clear();
        self.buttons.clear();
        self.queue_generation = None;
        active
    }
}

/// One authority- and transport-bound producer for browser input.
///
/// The source owns a liveness bit embedded in every queued event's guard.
/// Dropping a WebRTC peer, WebSocket, or dashboard-control worker therefore
/// invalidates that source's buffered events without letting a passive viewer
/// reset another controller. If this source has an unmatched submitted down
/// edge, teardown also asks the shared pump for a recoverable safety reset.
pub struct BrowserInputSource {
    queue: std::sync::Weak<input_queue::InputQueue>,
    authorization: BrowserInputAuthorization,
    alive: Arc<AtomicBool>,
    lifecycle_gate: Arc<std::sync::RwLock<bool>>,
    held_edges: std::sync::Mutex<SourceHeldEdges>,
}

impl BrowserInputSource {
    fn new(
        queue: &Arc<input_queue::InputQueue>,
        external_authorization: BrowserInputAuthorization,
    ) -> Arc<Self> {
        let alive = Arc::new(AtomicBool::new(true));
        let lifecycle_gate = Arc::new(std::sync::RwLock::new(true));
        Self::new_with_liveness(queue, external_authorization, alive, lifecycle_gate)
    }

    fn new_with_liveness(
        queue: &Arc<input_queue::InputQueue>,
        external_authorization: BrowserInputAuthorization,
        alive: Arc<AtomicBool>,
        lifecycle_gate: Arc<std::sync::RwLock<bool>>,
    ) -> Arc<Self> {
        let alive_for_guard = Arc::clone(&alive);
        let external_predicate = Arc::clone(&external_authorization.predicate);
        let predicate: Arc<dyn Fn() -> bool + Send + Sync> =
            Arc::new(move || alive_for_guard.load(Ordering::SeqCst) && external_predicate());
        let authorization = external_authorization.with_predicate(predicate);
        Arc::new(Self {
            queue: Arc::downgrade(queue),
            authorization,
            alive,
            lifecycle_gate,
            held_edges: std::sync::Mutex::new(SourceHeldEdges::default()),
        })
    }

    /// Gate and enqueue one event without blocking the transport poll loop.
    pub fn enqueue(&self, event: InputEvent) {
        // Hold the same lifecycle read gate used by authority-channel
        // dispatch across admission, queue insertion, and source-held-edge
        // bookkeeping. invalidate() takes the write side before marking this
        // source dead, so it cannot observe an empty source ledger while an
        // already-admitted down edge is between push and observe.
        let live = self
            .lifecycle_gate
            .read()
            .unwrap_or_else(|error| error.into_inner());
        if !*live {
            input_telemetry::record_authority_drop(event.wire_tag());
            return;
        }
        let kind = event.wire_tag();
        let Ok(admitted_revision) = self.authorization.admission_revision() else {
            drop(live);
            input_telemetry::record_authority_drop(kind);
            self.reset_if_active("an interactive display source lost live authority");
            return;
        };
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let observed_event = event.clone();
        if let Some(queue_generation) =
            queue.push_browser_authorized(event, self.authorization.clone(), admitted_revision)
        {
            // Track exactly the generation stamped while the queue lock was
            // held. A reset between admission and this bookkeeping makes the
            // source state stale (and therefore harmless on Drop); the reset
            // itself owns the release cycle for that generation.
            self.held_edges
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .observe(&observed_event, queue_generation);
        }
    }

    /// Invalidate only this transport/source. Its queued events fail their
    /// live guard; any unmatched submitted down requests a recoverable,
    /// generation-bound release. The queue's all-discrete hard cap remains
    /// the terminal overload circuit breaker.
    pub fn invalidate(&self, reason: &str) {
        {
            // Authority-channel dispatch holds a read guard across its
            // mutation. Taking write here orders close against grant: either
            // the grant finishes before close (and close-side release wins),
            // or it observes false and cannot run afterward.
            let mut live = self
                .lifecycle_gate
                .write()
                .unwrap_or_else(|error| error.into_inner());
            *live = false;
            self.alive.store(false, Ordering::SeqCst);
        }
        self.reset_if_active(reason);
    }

    fn reset_if_active(&self, reason: &str) {
        let Some(queue) = self.queue.upgrade() else {
            return;
        };
        let queue_generation = queue.current_generation();
        let active = self
            .held_edges
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take_active(queue_generation);
        if active {
            // The unmatched down may still be pending and therefore absent
            // from the pump's native held-edge count. Couple the reset to the
            // exact observed generation so a concurrent handoff/new source
            // cannot be cleared by this stale source.
            let _ = queue.reset_if_generation(queue_generation, reason);
        }
    }
}

impl Drop for BrowserInputSource {
    fn drop(&mut self) {
        // Invalidate balanced buffered events too. An unmatched submitted down
        // additionally requests an immediate release/clear cycle.
        self.invalidate("an interactive display source transport closed");
    }
}

/// Keep authority-channel mutation ordered with this peer's transport
/// teardown. The read guard intentionally spans the handler call: teardown
/// takes the matching write guard before marking the source dead, so a grant
/// either completes before close-side cleanup or cannot run afterward.
fn lifecycle_gated_authority_handler(
    source: &Arc<BrowserInputSource>,
    inner: self::webrtc::AuthorityChannelHandler,
) -> self::webrtc::AuthorityChannelHandler {
    let lifecycle_gate = Arc::clone(&source.lifecycle_gate);
    Arc::new(move |message| {
        let live = lifecycle_gate
            .read()
            .unwrap_or_else(|error| error.into_inner());
        if *live {
            inner(message);
        }
    })
}

// ---------------------------------------------------------------------------
// ICE configuration
// ---------------------------------------------------------------------------

/// WebRTC ICE configuration.  Defaults to empty (local-only, no STUN/TURN).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct IceConfig {
    pub ice_servers: Vec<IceServer>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct IceServer {
    pub urls: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

// ---------------------------------------------------------------------------
// Display backend trait
// ---------------------------------------------------------------------------

pub type PeerId = u64;

// ---------------------------------------------------------------------------
// Display metrics (atomic counters for the hot path)
// ---------------------------------------------------------------------------

/// Atomic counters embedded in the capture/encode/fan-out pipeline.
///
/// All counters are updated with `Relaxed` ordering -- they are advisory
/// telemetry, not synchronisation primitives.  Rate computation happens in
/// `DisplayMetricsSnapshot::from_counters()`, never on the hot path.
/// Lifecycle/telemetry events a display session emits to its host.
///
/// The display pipeline is deliberately decoupled from the daemon's
/// EventBus: hosts pass an [`DisplayEventSender`] and adapt these onto
/// their own event vocabulary (the caller's `display_event_forwarder`
/// maps them to `AppEvent`s), so this module has no dependency on the
/// event layer.
#[derive(Debug, Clone)]
pub enum DisplayEvent {
    /// The capture backend stopped without a clean shutdown.
    CaptureLost { display_id: u32, reason: String },
    /// Periodic metrics snapshot from `spawn_metrics_logger`. Boxed:
    /// the snapshot dwarfs the other variants (clippy
    /// `large_enum_variant`), and every other event would otherwise
    /// pay its footprint on the channel.
    Metrics {
        snapshot: Box<DisplayMetricsSnapshot>,
    },
    /// The source changed resolution; encoders were recreated.
    Resize {
        display_id: u32,
        width: u32,
        height: u32,
    },
}

/// Sender half hosts pass into [`DisplaySession::start`] and
/// [`DisplaySession::spawn_metrics_logger`].
pub type DisplayEventSender = tokio::sync::mpsc::UnboundedSender<DisplayEvent>;

pub struct DisplayMetricsCounters {
    /// Total raw frames received from the capture backend.
    pub capture_frames: AtomicU64,
    /// Frames dropped at the broadcast send (no subscribers or lagging).
    pub capture_drops: AtomicU64,
    /// Of `capture_frames`, the deliveries the backend explicitly marked
    /// as "content unchanged" (empty dirty-rect set — ScreenCaptureKit's
    /// `Idle` status frames are the canonical source). Splitting these
    /// out is what lets a low `capture_fps` window be classified from
    /// the log: a mostly-idle desktop shows low capture with the
    /// remainder here, while "source starved/throttled" shows low
    /// capture with zero idle deliveries. Backends that never annotate
    /// dirty rects contribute nothing (their frames all count as
    /// content).
    pub capture_idle_frames: AtomicU64,
    /// Frames the platform capture producer built but could not enqueue
    /// because the bounded backend→bridge channel was full (the
    /// `try_send` drop-on-full contract in [`DisplayBackend::start_capture`]).
    /// This is the *before-the-bridge* drop point that `capture_frames`
    /// (counted at the bridge) never sees — without it, "the source
    /// delivered at full rate but the consumer was starved" is
    /// indistinguishable from "the source delivered slowly".
    ///
    /// `Arc<AtomicU64>` so [`DisplaySession::start`] can hand the same
    /// counter to the backend via
    /// [`DisplayBackend::install_capture_frame_drop_counter`].
    pub capture_backend_drops: Arc<AtomicU64>,
    /// Of `capture_frames`, the frames the capture bridge received but
    /// superseded without broadcasting because a fresher frame was
    /// already queued behind them (the drain-to-newest pass on each
    /// bridge wake). Every consumer of the frame bus keeps latest-wins
    /// state, so replaying a stale burst serially would only add
    /// latency; a nonzero window here is the "runtime was starved and
    /// recovered" signal — capture kept pace, the scheduler did not.
    pub capture_coalesced: AtomicU64,

    /// Total frames successfully VP8-encoded.
    pub encode_frames: AtomicU64,
    /// I420 buffers dropped by try_send to the encoder thread.
    pub encode_drops: AtomicU64,
    /// Cumulative time from frame arrival in the encoder queue to encoded
    /// output, in microseconds. **NOT** a measure of encoder processing time
    /// alone — includes the wait the frame did in the encoder's input queue
    /// before it was picked up. On an idle Wayland desktop where the only
    /// thing that fires the encoder is the 30-second periodic snapshot,
    /// this can climb to 30+ seconds even though the actual encode pass
    /// took milliseconds. Reported by `DisplayMetricsSnapshot` as
    /// `encode_freshness_avg_ms`; the metric tells you how stale the
    /// emitted frames are at output time, not how slow the encoder is.
    pub encode_freshness_us_sum: AtomicU64,

    /// Total per-peer try_send failures in the fan-out task.
    ///
    /// `Arc<AtomicU64>` (not bare `AtomicU64`) so the per-peer
    /// `pool_frame_intake` task at `webrtc/pool_glue.rs` can share the same
    /// counter via `Arc::clone(&self.counters.peer_drops)`.
    pub peer_drops: Arc<AtomicU64>,
    /// Current number of connected WebRTC peers.
    pub peer_count: AtomicU64,

    /// BGRA→I420 conversions performed by the pool-feed bridge. The
    /// bridge skips conversion entirely while the encoder pool has no
    /// active (unpaused, subscribed) consumer — this counter is how the
    /// idle-cost gate is observable (and unit-testable) without exposing
    /// bridge internals.
    pub pool_feed_conversions: AtomicU64,
    /// Pool-feed pushes forwarded because the I420 buffer changed since
    /// the last send (fresh capture content). See
    /// [`pool_feed_push_reason`] for the gate taxonomy.
    pub pool_feed_push_changed: AtomicU64,
    /// Pool-feed pushes forwarded by the 1 Hz idle heartbeat — a
    /// **re-push of the previous buffer with its original arrival
    /// stamp**, so each one re-encodes stale content and drags
    /// `encode_freshness_avg_ms` up by design. This counter is what
    /// makes "encode_fps exceeds capture_fps and freshness looks awful"
    /// self-explaining on an idle desktop instead of reading like an
    /// encoder stall.
    pub pool_feed_push_heartbeat: AtomicU64,
    /// Pool-feed pushes forwarded by an open peer-join burst window
    /// (encoder clocked through to a keyframe after attach).
    pub pool_feed_push_burst: AtomicU64,

    /// Tile-stream damage samples processed in the current metrics window.
    pub tile_damage_samples: AtomicU64,
    /// Total dirty rects reported by the damage source in the current window.
    pub tile_dirty_rects: AtomicU64,
    /// Total dirty tiles selected in the current window.
    pub tile_dirty_tiles: AtomicU64,
    /// Sum of dirty fractions in parts-per-million for averaging.
    pub tile_dirty_fraction_ppm_sum: AtomicU64,
    /// Capture ticks the delta cadence gate deferred while known
    /// (OS-reported or in-frame) damage was pending. On platforms
    /// using the frame-diff fallback the diff itself runs at the
    /// delta cadence, so deferred ticks there carry no known damage
    /// and are not counted.
    pub tile_delta_cadence_skips: AtomicU64,
    /// Tile records packed into delta frames.
    pub tile_delta_records: AtomicU64,
    /// Tile delta wire frames generated.
    pub tile_delta_frames: AtomicU64,
    /// Tile delta wire bytes generated.
    pub tile_delta_bytes: AtomicU64,
    /// Tile records packed into snapshot frames.
    pub tile_snapshot_records: AtomicU64,
    /// Tile snapshot wire frames generated.
    pub tile_snapshot_frames: AtomicU64,
    /// Tile snapshot wire bytes generated.
    pub tile_snapshot_bytes: AtomicU64,

    /// Monotonic microsecond timestamp of the last metrics reset.
    pub epoch_us: AtomicU64,
}

impl Default for DisplayMetricsCounters {
    fn default() -> Self {
        Self::new()
    }
}

impl DisplayMetricsCounters {
    pub fn new() -> Self {
        let now_us = Instant::now().elapsed().as_micros() as u64;
        Self {
            capture_frames: AtomicU64::new(0),
            capture_drops: AtomicU64::new(0),
            capture_idle_frames: AtomicU64::new(0),
            capture_backend_drops: Arc::new(AtomicU64::new(0)),
            capture_coalesced: AtomicU64::new(0),
            encode_frames: AtomicU64::new(0),
            encode_drops: AtomicU64::new(0),
            encode_freshness_us_sum: AtomicU64::new(0),
            peer_drops: Arc::new(AtomicU64::new(0)),
            peer_count: AtomicU64::new(0),
            pool_feed_conversions: AtomicU64::new(0),
            pool_feed_push_changed: AtomicU64::new(0),
            pool_feed_push_heartbeat: AtomicU64::new(0),
            pool_feed_push_burst: AtomicU64::new(0),
            tile_damage_samples: AtomicU64::new(0),
            tile_dirty_rects: AtomicU64::new(0),
            tile_dirty_tiles: AtomicU64::new(0),
            tile_dirty_fraction_ppm_sum: AtomicU64::new(0),
            tile_delta_cadence_skips: AtomicU64::new(0),
            tile_delta_records: AtomicU64::new(0),
            tile_delta_frames: AtomicU64::new(0),
            tile_delta_bytes: AtomicU64::new(0),
            tile_snapshot_records: AtomicU64::new(0),
            tile_snapshot_frames: AtomicU64::new(0),
            tile_snapshot_bytes: AtomicU64::new(0),
            epoch_us: AtomicU64::new(now_us),
        }
    }

    fn record_tile_damage_sample(&self, rect_count: usize, tile_count: usize, dirty_fraction: f32) {
        self.tile_damage_samples.fetch_add(1, Ordering::Relaxed);
        self.tile_dirty_rects
            .fetch_add(rect_count as u64, Ordering::Relaxed);
        self.tile_dirty_tiles
            .fetch_add(tile_count as u64, Ordering::Relaxed);
        let ppm = (dirty_fraction.clamp(0.0, 1.0) * 1_000_000.0).round() as u64;
        self.tile_dirty_fraction_ppm_sum
            .fetch_add(ppm, Ordering::Relaxed);
    }

    fn record_tile_delta_cadence_skip(&self) {
        self.tile_delta_cadence_skips
            .fetch_add(1, Ordering::Relaxed);
    }

    fn record_tile_delta_source(&self, records: usize, frames: usize, bytes: usize) {
        self.tile_delta_records
            .fetch_add(records as u64, Ordering::Relaxed);
        self.tile_delta_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
        self.tile_delta_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    fn record_tile_snapshot_source(&self, records: usize, frames: usize, bytes: usize) {
        self.tile_snapshot_records
            .fetch_add(records as u64, Ordering::Relaxed);
        self.tile_snapshot_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
        self.tile_snapshot_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// How the capture bridge classifies one delivered [`Frame`] for the
/// idle/content split (see
/// [`DisplayMetricsCounters::capture_idle_frames`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturedFrameKind {
    /// The backend reported content change for this frame (non-empty
    /// dirty rects), or did not annotate damage at all (`None` — the
    /// conservative default: unknown damage counts as content).
    Content,
    /// The backend explicitly reported "nothing changed" (`Some` with an
    /// empty rect set — ScreenCaptureKit's `Idle` status verdict).
    Idle,
}

/// Classify a captured frame's damage annotation for the metrics split.
pub fn captured_frame_kind(dirty_rects: Option<&[capture::damage::Rect]>) -> CapturedFrameKind {
    match dirty_rects {
        Some([]) => CapturedFrameKind::Idle,
        _ => CapturedFrameKind::Content,
    }
}

/// Drain the backend channel to the newest immediately-available frame.
///
/// A runtime stall (post-boot CPU storms are the live specimen —
/// agenda 01KZ2PM87Q) queues captured frames behind a starved capture
/// bridge; replaying them serially on wake would broadcast stale
/// content one scheduling gap late, and every consumer of the frame
/// bus keeps latest-wins state anyway. Skipping straight to the newest
/// bounds recovery latency at one frame. Returns the newest frame plus
/// the damage kinds of the frames it superseded (oldest first) so the
/// caller can count them — they WERE captured and must show in the
/// capture rate, or a coalescing window would masquerade as a slow
/// source.
///
/// The surviving frame carries the damage UNION of everything it
/// superseded: per-frame dirty rects are not cumulative (the tile
/// bridge accumulates them frame by frame for exactly that reason), so
/// dropping a coalesced content frame's rects would leave its region
/// stale in the tile lane until a periodic snapshot. Any unannotated
/// frame in the run (`None` = damage unknown) poisons the union to
/// `None` — consumers already treat that as full-frame damage.
///
/// The union serves CONSUMERS (repaint instructions); the metrics
/// split serves DELIVERY TRUTH. The survivor's kind is therefore
/// classified from its original annotation and returned separately —
/// deriving it from the mutated frame would count an idle delivery
/// that survived a coalescing run as content and understate
/// `capture_idle_fps` exactly in the windows the split exists to
/// classify.
pub fn drain_capture_rx_to_newest(
    rx: &mut mpsc::Receiver<Frame>,
    mut newest: Frame,
) -> (Frame, CapturedFrameKind, Vec<CapturedFrameKind>) {
    let mut superseded = Vec::new();
    let mut damage_union = newest.dirty_rects.clone();
    let mut coalesced_any = false;
    while let Ok(fresher) = rx.try_recv() {
        superseded.push(captured_frame_kind(newest.dirty_rects.as_deref()));
        damage_union = match (damage_union, fresher.dirty_rects.clone()) {
            (Some(mut acc), Some(rects)) => {
                acc.extend(rects);
                Some(acc)
            }
            _ => None,
        };
        newest = fresher;
        coalesced_any = true;
    }
    let newest_kind = captured_frame_kind(newest.dirty_rects.as_deref());
    if coalesced_any {
        newest.dirty_rects = damage_union;
    }
    (newest, newest_kind, superseded)
}

/// Which gate let one pool-feed forward through (see the bridge's
/// changed / heartbeat / burst decision in
/// `DisplaySession::spawn_pool_feed_bridge`). Precedence mirrors the
/// semantic weight of the gates: fresh content > idle heartbeat > join
/// burst — a push that qualifies under several gates is attributed to
/// the strongest one so the counters partition the pushes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoolFeedPushReason {
    /// A fresher I420 buffer than last sent (real captured change).
    Changed,
    /// The 1 Hz idle heartbeat re-pushing the previous buffer (stale
    /// re-encode by design; carries the original arrival stamp).
    Heartbeat,
    /// An open peer-join burst window clocking the encoder to a
    /// keyframe.
    Burst,
}

/// The pool-feed bridge's forward gate as a pure decision: `None` =
/// nothing to forward this tick.
pub fn pool_feed_push_reason(
    changed: bool,
    heartbeat_due: bool,
    in_burst: bool,
) -> Option<PoolFeedPushReason> {
    if changed {
        Some(PoolFeedPushReason::Changed)
    } else if heartbeat_due {
        Some(PoolFeedPushReason::Heartbeat)
    } else if in_burst {
        Some(PoolFeedPushReason::Burst)
    } else {
        None
    }
}

/// Coarse capture-rate bucket for the pipeline-state fingerprint: the
/// startup-flake triage question is "was the source delivering nothing,
/// a trickle, or full rate", not the exact fps (which the metrics line
/// already carries). Boundaries: < 0.5 fps = `none`, < 10 fps =
/// `trickle`, otherwise `full`.
pub fn capture_rate_bucket(fps: f64) -> &'static str {
    if fps < 0.5 {
        "none"
    } else if fps < 10.0 {
        "trickle"
    } else {
        "full"
    }
}

/// The per-display pipeline-state fingerprint logged by
/// [`DisplaySession::spawn_metrics_logger`] whenever it changes between
/// metrics ticks (`[display/pipeline-state]`). Deliberately built from
/// *classifications*, not raw counts, so ordinary frame-count jitter
/// never flaps it: capture bucket, the paused always-on layers, whether
/// the pool has an active consumer, and whether the backend reported
/// pre-bridge drops in the window.
pub fn pipeline_state_fingerprint(snapshot: &DisplayMetricsSnapshot) -> String {
    format!(
        "capture={} paused=[{}] consumer={} backend_drops={}",
        capture_rate_bucket(snapshot.capture_fps),
        snapshot.paused_layers.join(","),
        if snapshot.active_consumer { 1 } else { 0 },
        match snapshot.capture_backend_drops {
            None => "n/a",
            Some(0) => "no",
            Some(_) => "yes",
        },
    )
}

/// A point-in-time snapshot of display pipeline metrics, suitable for
/// serialisation and logging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayMetricsSnapshot {
    pub display_id: u32,
    pub capture_fps: f64,
    pub capture_drops: u64,
    /// Idle-verdict deliveries per second (see
    /// [`DisplayMetricsCounters::capture_idle_frames`]). Subset of
    /// `capture_fps`.
    #[serde(default)]
    pub capture_idle_fps: f64,
    /// Pre-bridge backend drops in the window (`None` = this backend has
    /// not wired the drop counter, so absence of drops is *unknown*, not
    /// zero — rendered as `n/a` in the log line).
    #[serde(default)]
    pub capture_backend_drops: Option<u64>,
    /// Frames the capture bridge superseded in its drain-to-newest pass
    /// this window (counted in `capture_fps`, never broadcast). Nonzero
    /// = the runtime stalled behind capture and recovered by skipping
    /// stale frames instead of replaying them late.
    #[serde(default)]
    pub capture_coalesced: u64,
    pub encode_fps: f64,
    pub encode_freshness_avg_ms: f64,
    pub encode_drops: u64,
    pub peer_count: u64,
    pub peer_drops: u64,
    pub resolution: (u32, u32),
    /// Seconds since the owning session was created. 0 when the snapshot
    /// was built outside a session (bare `from_counters` callers).
    #[serde(default)]
    pub uptime_secs: u64,
    /// Pool-feed pushes attributed to fresh content in the window.
    #[serde(default)]
    pub pool_feed_pushes_changed: u64,
    /// Pool-feed pushes attributed to the 1 Hz idle heartbeat (stale
    /// re-encodes by design — each carries its original arrival stamp,
    /// so a heartbeat-dominated window legitimately shows
    /// `encode_fps > capture_fps` with high freshness).
    #[serde(default)]
    pub pool_feed_pushes_heartbeat: u64,
    /// Pool-feed pushes attributed to a peer-join burst window.
    #[serde(default)]
    pub pool_feed_pushes_burst: u64,
    /// RIDs of always-on baseline layers currently paused by the layer
    /// policy, in spec order. Empty when nothing is paused (or the pool
    /// is not constructed yet).
    #[serde(default)]
    pub paused_layers: Vec<String>,
    /// Whether the encoder pool had at least one active (unpaused,
    /// subscribed) consumer at snapshot time — the pool-feed bridge's F2
    /// idle gate. `false` explains a window with zero conversions and
    /// zero encodes without implicating capture.
    #[serde(default)]
    pub active_consumer: bool,
    pub tile_damage_samples: u64,
    pub tile_dirty_rects: u64,
    pub tile_dirty_tiles: u64,
    pub tile_dirty_fraction_avg: f64,
    pub tile_delta_cadence_skips: u64,
    pub tile_delta_records: u64,
    pub tile_delta_fps: f64,
    pub tile_delta_kbps: f64,
    pub tile_snapshot_records: u64,
    pub tile_snapshot_frames: u64,
    pub tile_snapshot_kbps: f64,
}

impl DisplayMetricsSnapshot {
    /// Read the atomic counters and compute rates over the elapsed window.
    /// Resets counters after reading so the next call covers a fresh window.
    pub fn from_counters(
        counters: &DisplayMetricsCounters,
        display_id: u32,
        resolution: (u32, u32),
        elapsed: &Instant,
    ) -> Self {
        let capture_frames = counters.capture_frames.swap(0, Ordering::Relaxed);
        let capture_drops = counters.capture_drops.swap(0, Ordering::Relaxed);
        let capture_idle_frames = counters.capture_idle_frames.swap(0, Ordering::Relaxed);
        let capture_backend_drops = counters.capture_backend_drops.swap(0, Ordering::Relaxed);
        let capture_coalesced = counters.capture_coalesced.swap(0, Ordering::Relaxed);
        let pool_feed_push_changed = counters.pool_feed_push_changed.swap(0, Ordering::Relaxed);
        let pool_feed_push_heartbeat = counters.pool_feed_push_heartbeat.swap(0, Ordering::Relaxed);
        let pool_feed_push_burst = counters.pool_feed_push_burst.swap(0, Ordering::Relaxed);
        let encode_frames = counters.encode_frames.swap(0, Ordering::Relaxed);
        let encode_drops = counters.encode_drops.swap(0, Ordering::Relaxed);
        let encode_freshness_us = counters.encode_freshness_us_sum.swap(0, Ordering::Relaxed);
        let peer_drops = counters.peer_drops.swap(0, Ordering::Relaxed);
        let peer_count = counters.peer_count.load(Ordering::Relaxed);
        let tile_damage_samples = counters.tile_damage_samples.swap(0, Ordering::Relaxed);
        let tile_dirty_rects = counters.tile_dirty_rects.swap(0, Ordering::Relaxed);
        let tile_dirty_tiles = counters.tile_dirty_tiles.swap(0, Ordering::Relaxed);
        let tile_dirty_fraction_ppm_sum = counters
            .tile_dirty_fraction_ppm_sum
            .swap(0, Ordering::Relaxed);
        let tile_delta_cadence_skips = counters.tile_delta_cadence_skips.swap(0, Ordering::Relaxed);
        let tile_delta_records = counters.tile_delta_records.swap(0, Ordering::Relaxed);
        let tile_delta_frames = counters.tile_delta_frames.swap(0, Ordering::Relaxed);
        let tile_delta_bytes = counters.tile_delta_bytes.swap(0, Ordering::Relaxed);
        let tile_snapshot_records = counters.tile_snapshot_records.swap(0, Ordering::Relaxed);
        let tile_snapshot_frames = counters.tile_snapshot_frames.swap(0, Ordering::Relaxed);
        let tile_snapshot_bytes = counters.tile_snapshot_bytes.swap(0, Ordering::Relaxed);

        let elapsed_secs = elapsed.elapsed().as_secs_f64().max(0.001);

        let encode_freshness_avg_ms = if encode_frames > 0 {
            (encode_freshness_us as f64 / encode_frames as f64) / 1000.0
        } else {
            0.0
        };
        let tile_dirty_fraction_avg = if tile_damage_samples > 0 {
            (tile_dirty_fraction_ppm_sum as f64 / tile_damage_samples as f64) / 1_000_000.0
        } else {
            0.0
        };

        Self {
            display_id,
            capture_fps: capture_frames as f64 / elapsed_secs,
            capture_drops,
            capture_idle_fps: capture_idle_frames as f64 / elapsed_secs,
            // `Some` here because the counter itself always exists; the
            // session-level `metrics()` downgrades to `None` when the
            // backend never acknowledged the install (unwired = unknown).
            capture_backend_drops: Some(capture_backend_drops),
            capture_coalesced,
            encode_fps: encode_frames as f64 / elapsed_secs,
            encode_freshness_avg_ms,
            encode_drops,
            peer_count,
            peer_drops,
            resolution,
            uptime_secs: 0,
            pool_feed_pushes_changed: pool_feed_push_changed,
            pool_feed_pushes_heartbeat: pool_feed_push_heartbeat,
            pool_feed_pushes_burst: pool_feed_push_burst,
            paused_layers: Vec::new(),
            active_consumer: false,
            tile_damage_samples,
            tile_dirty_rects,
            tile_dirty_tiles,
            tile_dirty_fraction_avg,
            tile_delta_cadence_skips,
            tile_delta_records,
            tile_delta_fps: tile_delta_frames as f64 / elapsed_secs,
            tile_delta_kbps: (tile_delta_bytes as f64 * 8.0) / elapsed_secs / 1000.0,
            tile_snapshot_records,
            tile_snapshot_frames,
            tile_snapshot_kbps: (tile_snapshot_bytes as f64 * 8.0) / elapsed_secs / 1000.0,
        }
    }
}

// ---------------------------------------------------------------------------
// Display backend trait
// ---------------------------------------------------------------------------

/// What a [`DisplayBackend::paste_text`] did to the clipboard beyond the
/// paste itself.
#[derive(Debug, Clone, Default)]
pub struct PasteOutcome {
    /// Honest note on the previous clipboard content: restored, cleared, or
    /// left holding the pasted text (and why). `None` only when there is
    /// nothing worth reporting.
    pub clipboard_note: Option<String>,
}

/// Platform-specific display capture and input injection.
///
/// # Capture lifecycle contract
///
/// [`Self::start_capture`] / [`Self::stop_capture`] form a session lifecycle
/// that every backend must implement with the same observable semantics, so
/// the capture bridge ([`DisplaySession::start`]) can reason about teardown
/// identically on every platform:
///
/// - **Serialized calls.** Callers serialize `start_capture` / `stop_capture`
///   per backend instance (`DisplaySession` owns its backend and does so).
///   Backends are not required to make *concurrent* start/stop calls
///   linearizable, but every serialized call must leave the backend in a
///   state where the next call upholds this contract.
/// - **`start_capture` yields a fresh session.** Each successful call
///   returns a new bounded frame channel (capacity 4; producers `try_send`
///   and drop frames when the buffer is full). Starting while a previous
///   session is still running first tears that session down (its channel
///   closes) and then starts clean — an implicit `stop_capture`. A *failed*
///   `start_capture` leaves no capture state behind: no threads, no OS
///   streams, and `stop_capture` remains a no-op.
/// - **The channel may close early.** When the OS source ends on its own
///   (portal revoked, display disconnected, capture thread died), the
///   producer side drops and the receiver sees `None`. Consumers must treat
///   channel-close as capture-lost — the capture bridge emits
///   [`DisplayEvent::CaptureLost`].
///
/// # Teardown contract (`stop_capture`)
///
/// After `stop_capture().await` returns:
///
/// 1. **The frame channel closes within bounded time.** The receiver from
///    the most recent `start_capture` drains at most the few buffered frames
///    and then sees `None`. Thread-backed backends (x11, wayland, windows)
///    join the producer thread before returning, so the close is immediate;
///    the macOS callback backend empties its shared sender slot before
///    returning. ("Bounded" presumes the one in-flight OS capture call
///    itself returns — a hung X server or SCK daemon can extend it.)
/// 2. **No captured-frame side effect may touch freed state.** The backend
///    owns whatever quiesce its OS needs: joining capture threads where
///    possible, or — where the OS delivery queue cannot be joined (macOS
///    ScreenCaptureKit) — keeping handler state alive until the OS truly
///    stops calling it *and* gating the handler body on a per-session
///    shutdown flag so post-stop callbacks are no-ops. This clause is paid
///    for: on 2026-07-08 SCK delivered a frame ~53 s after `stop_capture()`
///    and the then-current screencapturekit crate had freed the handler
///    state on `Drop` — the late callback segfaulted the daemon.
/// 3. **Double-stop and stop-without-start are no-ops** — cheap and
///    side-effect-free beyond taking the state mutex.
/// 4. **Start after stop yields a fresh, clean session** — a new channel and
///    new per-session teardown state. Nothing from a previous session (late
///    frames, a stale shutdown flag, an unjoined producer) may leak into or
///    tear down the new one.
///
/// The `capture_teardown_contract` tests in this crate hammer these
/// guarantees on synthetic backends in both conformance styles (join-on-stop
/// and detached-callbacks); each real OS backend additionally has an
/// `#[ignore]`d start/stop stress test for operator hardware (Wayland
/// excepted: every portal session re-prompts for user approval, so it cannot
/// run unattended).
#[async_trait]
pub trait DisplayBackend: Send + Sync + 'static {
    /// Begin capturing frames at the target framerate.
    /// Returns the receiver of a bounded frame channel (capacity 4, backend
    /// `try_send`s and drops on full).
    ///
    /// Implements the fresh-session semantics of the [capture lifecycle
    /// contract](DisplayBackend): implicit teardown of any session still
    /// running, and no residual capture state when it returns `Err`.
    async fn start_capture(&self, fps: u32) -> Result<mpsc::Receiver<Frame>, CallerError>;

    /// Stop capturing and quiesce the platform source.
    ///
    /// Upholds the [teardown contract](DisplayBackend): on return the frame
    /// channel closes within bounded time, no late captured-frame side effect
    /// can touch freed state, double-stop / stop-without-start are no-ops,
    /// and a subsequent `start_capture` gets a clean slate.
    async fn stop_capture(&self);

    /// Install a demand probe the backend MAY consult to pace capture
    /// (see [`capture::pacing`]): full configured fps while the probe
    /// reports demand, the 1 fps keepalive cadence while it reports
    /// none, waking within one poll slice when demand returns. A rate
    /// reduction, never a stop — a stopped capture has cold-start
    /// latency and breaks `latest_frame` consumers, while the 1 fps
    /// keepalive keeps `latest_frame` fresh enough for an instant
    /// first paint and the FrameRegistry's 1 Hz sampler.
    ///
    /// Default: ignore the probe (capture at full rate). Only polling
    /// backends benefit — event-driven backends (ScreenCaptureKit,
    /// PipeWire, DXGI) already emit nothing while the desktop is idle.
    /// [`DisplaySession::start`] installs a probe composed from the
    /// session's demand sources; pacing is a CPU optimization and must
    /// never become a correctness gate (probe absent = full rate).
    fn set_capture_demand_probe(&self, probe: capture::pacing::CaptureDemandProbe) {
        let _ = probe;
    }

    /// Install the shared counter for frames the capture producer built
    /// but dropped at the bounded channel's `try_send` (the drop-on-full
    /// contract in [`Self::start_capture`]). Purely observational — the
    /// drop behavior itself is unchanged; the counter is what lets a
    /// metrics window distinguish "the source delivered slowly" from
    /// "the source delivered at rate but the consumer was starved"
    /// (the two are otherwise identical in bridge-side `capture_fps`).
    ///
    /// Returns `true` when the backend wires the counter to its drop
    /// site; the default ignores it and returns `false`, which the
    /// session reports as `bdrops=n/a` (unknown) rather than a
    /// misleading zero. Wired: ScreenCaptureKit (macOS) and the
    /// synthetic test backend. The remaining `try_send` backends
    /// (X11, Wayland/PipeWire, Windows DXGI) are mechanical follow-ups:
    /// route this counter to their capture loop's send site and return
    /// `true`.
    ///
    /// Install before [`Self::start_capture`]; like the demand probe,
    /// the installed counter applies to sessions started afterwards.
    fn install_capture_frame_drop_counter(&self, counter: Arc<AtomicU64>) -> bool {
        let _ = counter;
        false
    }

    /// Inject a browser input event into the display.
    async fn inject_input(&self, event: InputEvent) -> Result<(), CallerError>;

    /// Inject literal text into the display.
    async fn inject_text(&self, text: &str) -> Result<(), CallerError> {
        let _ = text;
        Err(CallerError::Display(format!(
            "{} backend does not support exact text injection",
            self.kind()
        )))
    }

    /// Paste literal text via the display's clipboard: set the clipboard,
    /// then press the platform paste chord. Backends without clipboard
    /// access keep this default error.
    ///
    /// The outcome reports what happened to the *previous* clipboard
    /// content — restored, cleared, or left holding the pasted text — so
    /// callers can surface residue honestly instead of guessing.
    async fn paste_text(&self, text: &str) -> Result<PasteOutcome, CallerError> {
        let _ = text;
        Err(CallerError::Display(format!(
            "the {} display backend does not support clipboard paste — use a type action instead",
            self.kind()
        )))
    }

    /// Current display resolution (width, height).
    fn resolution(&self) -> (u32, u32);

    /// Human-readable backend name (e.g. "wayland", "x11").
    fn kind(&self) -> &'static str;

    /// The exact X11 connection this backend captures, for consumers that
    /// must open an independent authenticated connection to the same server
    /// (the XDamage tile-damage backend in particular). `None` for non-X11
    /// backends; the damage layer then falls back to the process `DISPLAY`.
    fn x11_damage_hint(&self) -> Option<X11DamageHint> {
        None
    }
}

/// In-process X11 damage-tracker connection material. This deliberately has
/// no serialization or debug representation: private-display authorization
/// must not enter logs, events, or portable receipts.
#[derive(Clone)]
pub struct X11DamageHint {
    #[cfg(target_os = "linux")]
    display: String,
    #[cfg(target_os = "linux")]
    connection: x11_input::X11Connection,
}

// ---------------------------------------------------------------------------
// DisplaySession
// ---------------------------------------------------------------------------

/// Manages a single display's capture pipeline, encoder, and WebRTC peers.
pub struct DisplaySession {
    pub display_id: u32,
    backend: Arc<dyn DisplayBackend>,
    frame_tx: broadcast::Sender<Arc<Frame>>,
    latest_frame: Arc<RwLock<Option<Arc<Frame>>>>,
    peers: Arc<RwLock<HashMap<PeerId, Arc<self::webrtc::WebRtcPeer>>>>,
    capture_handle: Mutex<Option<JoinHandle<()>>>,
    shutdown: CancellationToken,
    counters: Arc<DisplayMetricsCounters>,
    /// Whether the backend acknowledged
    /// [`DisplayBackend::install_capture_frame_drop_counter`] during
    /// [`Self::start`]. `false` = backend never wired it, so
    /// [`Self::metrics`] reports pre-bridge drops as unknown (`None`)
    /// instead of a misleading zero.
    backend_drop_counter_wired: AtomicBool,
    /// Instant used as the epoch for rate computations.
    metrics_epoch: Mutex<Instant>,
    /// Clipboard monitor for bidirectional clipboard sync.
    clipboard_monitor: Arc<clipboard::ClipboardMonitor>,
    /// Handle for the clipboard forwarding task (remote -> browser).
    clipboard_handle: Mutex<Option<JoinHandle<()>>>,
    /// Browser-to-system clipboard mutations already admitted by a live
    /// interactive authority. A synchronous mutex makes admission + task
    /// registration atomic with proof sealing; sealing then drains every
    /// admitted mutation before direct automation begins.
    browser_clipboard_tasks: Arc<std::sync::Mutex<Vec<JoinHandle<()>>>>,
    /// Ordered browser-input queue (see [`input_queue`]). Every browser
    /// input lane — the WebRTC data channels, the dashboard-control
    /// tunnel, and the legacy `/ws` socket — enqueues here via
    /// [`Self::enqueue_input`]; a single pump task drains it so
    /// injection order equals wire arrival order. Direct
    /// [`Self::inject_input`] stays available for callers that need
    /// completion semantics (computer use awaits the injection before
    /// screenshotting).
    input_queue: Arc<input_queue::InputQueue>,
    /// Lazy-spawn guard for the input pump (first enqueue spawns it).
    input_pump_started: AtomicBool,
    /// Join handle for the input pump. `std` mutex: taken from the sync
    /// `enqueue_input` path (spawn) and briefly from async `stop()`
    /// (join) — never held across an await.
    input_pump_handle: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// 0 = browser interactive lanes open, 1 = sealing, 2 = sealed, 3 =
    /// failed sealing. Proof automation permanently seals its ephemeral
    /// display before direct input; every existing and future browser-input
    /// or clipboard predicate observes this shared state.
    browser_interactive_seal_state: Arc<AtomicU8>,
    /// Wakes the pool-feed bridge to open a peer-join burst window
    /// when a new pool peer attaches. `Some` after
    /// [`Self::spawn_pool_feed_bridge`] has run (eagerly from
    /// [`Self::start`] since 3c.4d).
    ///
    /// **Why a burst is needed even though the pool also sets
    /// `force_keyframe`:** [`crate::encode::pool::EncoderPool::request_keyframe_all`]
    /// sets a per-encoder atomic flag that VP8 and macOS H.264 honor
    /// on their next encode. Linux H.264 (ffmpeg-pipe) explicitly
    /// ignores the flag (see `h264_linux.rs::encode`'s `_force_keyframe`
    /// underscore) — there's no per-frame "emit IDR now" path on a
    /// long-running rawvideo pipe. Compensation: clock the encoder
    /// at tick rate for ~one GOP boundary so its `-g 30` natural
    /// cadence emits a keyframe inside the burst window. Without
    /// this, an idle-desktop pool peer-join on Linux H.264 stays
    /// black for many seconds.
    pool_feed_keyframe_tx: Mutex<Option<mpsc::UnboundedSender<()>>>,
    /// Shared multi-codec encoder pool. Constructed lazily on the first
    /// `start()` call once the backend's resolution and fps are known;
    /// ownership is `Arc` so subsequent integration code can hand it to
    /// per-peer forwarders without lifetime juggling.
    ///
    /// `std::sync::OnceLock` (stable since 1.70) is the right shape:
    /// one-time init with shared read access afterward, synchronous so
    /// the blocking portion of `start()` can construct it inline, no
    /// tokio dependency. Concurrent `start()` callers (not expected but
    /// cheap to tolerate) converge on a single pool.
    pool: std::sync::OnceLock<Arc<encode::pool::EncoderPool>>,
    /// Handle for the capture-to-I420 bridge task. `Some` for the
    /// lifetime of a started session: spawned eagerly by
    /// [`Self::spawn_pool_feed_bridge`] during [`Self::start`]
    /// (since 3c.4d, was lazy on first offer before that). Owns the
    /// BGRA→I420 conversion and `pool.push_i420_frame` loop. Drained
    /// on `stop()` for deterministic teardown ordering.
    pool_feed_bridge_handle: Mutex<Option<JoinHandle<()>>>,
    /// D-3c: federated peers that opted into dirty-region tile
    /// streaming. Local DisplaySlot peers do not create tile data
    /// channels yet, so subscribers are registered explicitly by the
    /// federated offer path instead of inferred from `peers`.
    tile_subscribers: Arc<RwLock<HashSet<PeerId>>>,
    /// Lock-free mirror of `tile_subscribers.len()`, maintained inside
    /// every mutation's write-lock critical section. Exists so the
    /// capture demand probe (evaluated on the backend's capture
    /// thread) can read tile demand without an async lock.
    tile_subscriber_gauge: Arc<AtomicUsize>,
    /// Whether the tile bridge is currently in video-fallback mode
    /// (`true` after a `FallbackToVideo` transition, `false` in tile
    /// mode). Written only by the tile-stream bridge; read by the
    /// tile-control `Subscribe` handler to decide whether a newly
    /// subscribing peer starts in video standby (see
    /// [`webrtc::WebRtcPeer::set_video_standby`]).
    tile_video_active: Arc<AtomicBool>,
    /// Wakes the layer-policy coordinator for an immediate evaluation
    /// when per-peer video demand changes (tile standby edges). The
    /// coordinator still owns every pause/resume decision — the kick
    /// only collapses its up-to-one-tick reaction latency so the
    /// `fallback_to_video` SLA (prompt first paint) holds.
    layer_policy_kick: Arc<tokio::sync::Notify>,
    /// Millisecond deadline (relative to `session_epoch`) until which
    /// the peer-join burst window counts as capture demand. Written by
    /// [`Self::signal_peer_join_burst`]; read by the capture demand
    /// probe. 0 = no burst.
    capture_burst_until_ms: Arc<AtomicU64>,
    /// Millisecond deadline (relative to `session_epoch`) until which
    /// recent *external* frame reads count as capture demand. Public
    /// frame accessors ([`Self::latest_frame`], [`Self::current_frame`],
    /// [`Self::fresh_frame`], the screenshot wrappers) and
    /// [`Self::inject_input`] refresh it, so pull-style consumers —
    /// the recording bridge's `latest_frame` polling, CU action
    /// screenshots — hold capture at full rate while they are active.
    /// Session-internal readers (FrameRegistry sampler, tile snapshot
    /// senders) deliberately bypass these accessors: the 1 fps
    /// keepalive already serves them, and marking them would pin
    /// capture at full rate forever.
    external_frame_demand_until_ms: Arc<AtomicU64>,
    /// Count of session-internal `frame_tx` subscriptions (the pool-feed
    /// and tile-stream bridges). The demand probe treats
    /// `frame_tx.receiver_count()` above this baseline as external
    /// frame demand (CU quiesce observation, `fresh_frame` waiters, any
    /// caller-side [`Self::subscribe_frames`] consumer).
    internal_frame_subscribers: Arc<AtomicUsize>,
    /// D-3c: capture-damage-to-tile bridge task. Sends initial
    /// snapshots and XDamage-driven tile updates to `tile_subscribers`
    /// over WebRTC data channels while leaving the VP8 video track alive
    /// as the current fallback.
    tile_stream_handle: Mutex<Option<JoinHandle<()>>>,
    /// D-4d: bounded replay buffer for recently sent tile deltas.
    /// Browser gap reports can be satisfied from this buffer when the
    /// complete missing sequence range is still present; otherwise
    /// recovery falls back to a fresh snapshot.
    tile_replay: Arc<RwLock<tile::recovery::TileUpdateReplayBuffer>>,
    tile_epoch: Arc<AtomicU32>,
    tile_snapshot_id: Arc<AtomicU32>,
    /// **Phase 0 visual-freshness diagnostic marker.** When `true`, the
    /// pool-feed bridge stamps a 32-bit binary timestamp into the top-left
    /// 128×64 px of each I420 Y plane before forwarding it to the encoder
    /// pool. The browser-side sampler in `PeerDisplayConnection` reads
    /// the marker per video frame to measure visual-freshness (effective
    /// fps, freeze intervals, transition gap p50/p95/max) without relying
    /// on getStats counters that proved misleading on task #81.
    ///
    /// **Off by default.** Toggled at runtime via
    /// `ControlMsg::SetDiagnosticsVisualMarker { display_id, enabled }`.
    /// Visible to ALL viewers of this display when on (the marker is
    /// stamped pre-encoder so it lands in every encoded layer);
    /// acceptable for an opt-in diagnostic flag. See task #80's standing
    /// quality bar (visual freshness, not packet counters) and task #83
    /// (Phase 0 scaffold) for context. The encoded marker value is the
    /// lower 32 bits of `(arrived - session_epoch).as_millis()`, so each
    /// frame carries its capture-time timestamp without a side channel.
    diagnostics_visual_marker: Arc<AtomicBool>,
    /// **Agent visibility.** `true` (the default) means this display may be
    /// seen and driven by agents: it appears in agent-facing registry
    /// lookups ([`SessionRegistry::get`], [`SessionRegistry::display_ids`])
    /// and its 1 Hz FrameRegistry sampler publishes `display_<id>` frames
    /// for model feeds. `false` marks a **private user view** ("View this
    /// machine"): the session still streams to the owner's dashboards over
    /// WebRTC and accepts dashboard input, but every agent-facing lookup
    /// skips it and the FrameRegistry sampler stays silent, so agent
    /// screenshot/CU/frame paths cannot reach it (fail closed). Flipped to
    /// `true` in place when the user later shares the display with the
    /// agent — no capture restart needed; frames start publishing on the
    /// next sampler tick. Never downgraded automatically.
    agent_visible: Arc<AtomicBool>,
    /// Reference instant for the diagnostic marker's 32-bit timestamp.
    /// Set once in [`Self::new`]; the bridge computes
    /// `arrived.duration_since(session_epoch).as_millis() as u32` per
    /// frame so the wrap horizon is ~49.7 days from session start
    /// (effectively irrelevant for any realistic smoke run).
    session_epoch: Instant,
    /// **Phase 4d.3b** layer-policy coordinator handle. `Some` for
    /// the lifetime of a started session: spawned eagerly by
    /// [`Self::start`] after the pool-feed bridge, awaited in
    /// [`Self::stop`] after the bridge is drained.
    ///
    /// The coordinator is the single owner of `pool.pause_layer` /
    /// `pool.resume_layer` decisions for this display. It composes
    /// three per-policy votes by intersection — pause wins; resume
    /// requires every active policy to agree:
    ///
    /// - **Presence policy** (zero-peer debounce): votes empty
    ///   when `presence_state` is Idle, full current rid set
    ///   otherwise. Owns the pause-after-5s-at-zero-peers and
    ///   resume-on-first-peer behaviour the original 4d.2
    ///   `spawn_zero_peer_aggregator` provided.
    /// - **Aggregate-TWCC policy** (per-peer cascaded loss):
    ///   votes floor + cascade-projected upper layers. Active on
    ///   the rtc 0.20 / WKWebView stack via
    ///   [`crate::twcc_tap`].
    /// - **Per-RID RR policy** (per-(peer, RID) `fraction_lost`):
    ///   votes floor + per-RID Wanted-state-projection. Currently
    ///   inert on the rtc 0.20 stack (RR stats never populate),
    ///   stays warm so future stacks that surface fresh RR
    ///   activate it without code changes.
    ///
    /// See [`crate::aggregator::spawn_layer_policy_coordinator`]
    /// for the composition machinery and
    /// [`crate::aggregator::compose_effective_wanted`]
    /// for the intersection rule. `None` before `start()` / after
    /// `stop()`.
    layer_policy_handle: Mutex<Option<JoinHandle<()>>>,
    /// See [`Self::disable_video_bank`]: treat this session like a
    /// synthetic one for encoder-bank purposes (empty always-on set, no
    /// small-source guard).
    video_bank_disabled: AtomicBool,
}

/// Convert one BGRA frame to I420 for the pool-feed bridge.
///
/// Phase 0 visual-freshness stamps are applied later, at pool *push* time
/// (into a per-push copy of the cached buffer), so heartbeat re-sends of a
/// static desktop still carry a fresh marker timestamp; encoder threads
/// re-stamp only after per-layer downscale so shrunken markers are redrawn
/// at final output resolution.
///
/// `reuse` is a retired I420 buffer to convert into (pass an empty
/// `Vec` when none is available) — the bridge recycles buffers whose
/// broadcast refcount has drained so the steady state performs no
/// multi-MB allocation per frame.
fn convert_for_pool_feed(
    bgra: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    reuse: Vec<u8>,
) -> Vec<u8> {
    let mut i420 = reuse;
    encode::bgra_to_i420_into(bgra, width, height, stride, &mut i420);

    // Windows black-frame diagnostic (hop A of the capture → encoder chain):
    // log the average byte of the BGRA going INTO bgra_to_i420 and the I420
    // coming OUT, for the first few converted frames. The capture thread logs
    // the same BGRA buffer as `avg_byte` (~189 on a live desktop); if the
    // value here differs, the buffer changed between capture and the bridge.
    // If BGRA-in is bright but I420-out is ~0, the conversion (or its
    // dimensions/stride) is the offending hop.
    #[cfg(target_os = "windows")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static BRIDGE_FRAME_COUNT: AtomicU64 = AtomicU64::new(0);
        let n = BRIDGE_FRAME_COUNT.fetch_add(1, Ordering::Relaxed);
        if n < 5 {
            eprintln!(
                "[display/pool-feed] frame #{} convert {}x{} stride={} \
                 bgra avg={} -> i420 avg={} (i420 len={})",
                n + 1,
                width,
                height,
                stride,
                encode::sampled_avg_byte(bgra),
                encode::sampled_avg_byte(&i420),
                i420.len(),
            );
        }
    }

    i420
}

const TILE_STREAM_TILE_SIZE_PX: u16 = 64;
const TILE_DELTA_TARGET_FPS: u32 = 15;

/// Peer-join burst window. Sized to comfortably exceed one Linux ffmpeg
/// H.264 GOP at 30fps (`-g 30` → ~1s) so the natural keyframe lands
/// inside the window even though `force_keyframe` is ignored on the
/// rawvideo pipe. Shared by the pool-feed bridge's burst arm and the
/// capture demand probe (the burst also counts as capture demand so a
/// joining peer's first frames are captured at full rate immediately).
const PEER_JOIN_BURST: Duration = Duration::from_millis(1500);

/// How long a single external frame read ([`DisplaySession::latest_frame`]
/// and friends) or an injected input event counts as capture demand.
/// Long enough that continuous pollers (the recording bridge at its
/// configured framerate, a CU action sequence) never fall back to the
/// keepalive cadence between touches; short enough that one stray
/// screenshot doesn't hold full-rate capture for long.
const EXTERNAL_FRAME_DEMAND_WINDOW: Duration = Duration::from_secs(3);

/// Stamp the capture demand probe's burst deadline to
/// `now + PEER_JOIN_BURST`, expressed as milliseconds since
/// `session_epoch` (an `Instant` cannot live in an atomic). Shared by
/// [`DisplaySession::signal_peer_join_burst`] and the tile bridge's
/// `fallback_to_video` edge so the two burst writers cannot drift.
fn stamp_capture_burst(burst_until_ms: &AtomicU64, session_epoch: Instant) {
    let now_ms = Instant::now()
        .saturating_duration_since(session_epoch)
        .as_millis() as u64;
    burst_until_ms.store(
        now_ms.saturating_add(PEER_JOIN_BURST.as_millis() as u64),
        Ordering::Relaxed,
    );
}

fn tile_delta_min_interval() -> Duration {
    Duration::from_millis(1_000 / TILE_DELTA_TARGET_FPS as u64)
}

fn should_emit_tile_delta(
    now: Instant,
    last_sent_at: Option<Instant>,
    min_interval: Duration,
) -> bool {
    match last_sent_at {
        None => true,
        Some(last) => now.saturating_duration_since(last) >= min_interval,
    }
}

fn tile_snapshot_period(mode: tile::policy::TileMode) -> Duration {
    match mode {
        tile::policy::TileMode::Tiles => Duration::from_secs(30),
        tile::policy::TileMode::Video => Duration::from_secs(60),
    }
}

fn tile_pixel_format(format: FrameFormat) -> tile::encode::TilePixelFormat {
    match format {
        FrameFormat::Bgra => tile::encode::TilePixelFormat::Bgra,
        FrameFormat::Rgba => tile::encode::TilePixelFormat::Rgba,
    }
}

fn tile_grid_for_frame(frame: &Frame) -> Option<tile::grid::TileGrid> {
    tile::grid::TileGrid::new(frame.width, frame.height, TILE_STREAM_TILE_SIZE_PX)
}

fn all_tile_ids(grid: &tile::grid::TileGrid) -> Vec<tile::grid::TileId> {
    let mut out = Vec::with_capacity(grid.total_tiles());
    for y in 0..grid.height_tiles {
        for x in 0..grid.width_tiles {
            out.push(tile::grid::TileId::new(x, y));
        }
    }
    out
}

/// Resolve the final dirty rects for one allowed delta tick from the
/// damage collected since the last tick. Shared by the WebRTC tile
/// bridge and the socket tile stream so both lanes make identical
/// dirt decisions.
///
/// Frame-diff mode (`uses_frame_diff` — the platforms without a
/// per-frame damage source): hash every tile of the frame against the
/// tracker's baseline. This walks the whole frame, so it runs on the
/// blocking pool, never inline on the runtime, and only on allowed
/// ticks. Skipping frames is safe: the baseline only advances when a
/// diff runs, so a change landing on a skipped frame is caught by the
/// next diff.
///
/// Rect mode (in-frame dirty rects or OS damage events): platform
/// damage metadata says where to *look*, never what changed — OS
/// damage over-reports by design, and under a compositing WM
/// root-window XDamage degenerates to full-root bounding boxes over
/// pixel-identical content (see
/// [`capture::frame_diff::FrameDiffDamageTracker::verify_damage`]).
/// The collected rects are pixel-verified against the tracker's tile
/// baseline; only tiles that really changed survive. Verification
/// errors fail open to the rects as reported: over-encoding is
/// recoverable, a dropped real change would stay stale until the
/// periodic snapshot.
///
/// `tracker_slot` round-trips the tracker through the blocking task
/// (moved in, moved back out). A cancelled/panicked task loses it; the
/// replacement re-baselines on the next tick.
async fn resolve_tile_tick_damage(
    frame: &Arc<Frame>,
    mut collected: Vec<capture::damage::Rect>,
    uses_frame_diff: bool,
    tracker_slot: &mut Option<capture::frame_diff::FrameDiffDamageTracker>,
    display_id: u32,
    log_prefix: &'static str,
) -> Vec<capture::damage::Rect> {
    if uses_frame_diff {
        let tracker = tracker_slot.take().unwrap_or_else(|| {
            capture::frame_diff::FrameDiffDamageTracker::new(TILE_STREAM_TILE_SIZE_PX)
        });
        let diff_result = tokio::task::spawn_blocking({
            let frame = Arc::clone(frame);
            move || {
                let mut tracker = tracker;
                let rects = tracker.diff_frame(&frame);
                (tracker, rects)
            }
        })
        .await;
        match diff_result {
            Ok((tracker, Ok(diff_rects))) => {
                *tracker_slot = Some(tracker);
                collected.extend(diff_rects);
            }
            Ok((tracker, Err(e))) => {
                *tracker_slot = Some(tracker);
                eprintln!("{log_prefix} display {display_id} frame-diff failed: {e}");
            }
            Err(e) => {
                eprintln!("{log_prefix} display {display_id} frame-diff task failed: {e}");
            }
        }
    } else if !collected.is_empty() {
        let tracker = tracker_slot.take().unwrap_or_else(|| {
            capture::frame_diff::FrameDiffDamageTracker::new(TILE_STREAM_TILE_SIZE_PX)
        });
        let verify_result = tokio::task::spawn_blocking({
            let frame = Arc::clone(frame);
            let candidates = collected.clone();
            move || {
                let mut tracker = tracker;
                let verified = tracker.verify_damage(&frame, &candidates);
                (tracker, verified)
            }
        })
        .await;
        match verify_result {
            Ok((tracker, Ok(verified))) => {
                *tracker_slot = Some(tracker);
                collected = verified;
            }
            Ok((tracker, Err(e))) => {
                *tracker_slot = Some(tracker);
                eprintln!("{log_prefix} display {display_id} damage verify failed: {e}");
            }
            Err(e) => {
                eprintln!("{log_prefix} display {display_id} damage verify task failed: {e}");
            }
        }
    }
    collected
}

fn encode_tile_records(
    frame: &Frame,
    tiles: Vec<tile::grid::TileId>,
    visual_marker_value: Option<u32>,
) -> Result<Vec<tile::transport::TileRecord>, tile::encode::TileEncodeError> {
    let src = tile::encode::TileSource {
        data: &frame.data,
        width: frame.width,
        height: frame.height,
        stride: frame.stride,
        format: tile_pixel_format(frame.format),
        tile_size_px: TILE_STREAM_TILE_SIZE_PX,
    };
    tiles
        .into_iter()
        .map(|tile| {
            let mut raw = tile::encode::raw_bgra_tile(&src, tile)?;
            if let Some(value) = visual_marker_value {
                stamp_visual_marker_bgra_tile(&mut raw, tile, src.tile_size_px, value);
            }
            tile::encode::encode_raw_bgra_payload(tile, raw, src.tile_size_px)
        })
        .collect()
}

fn current_visual_marker_value(marker_flag: &AtomicBool, session_epoch: Instant) -> Option<u32> {
    if marker_flag.load(Ordering::Relaxed) {
        Some(
            Instant::now()
                .saturating_duration_since(session_epoch)
                .as_millis() as u32,
        )
    } else {
        None
    }
}

fn stamp_visual_marker_bgra_tile(
    raw_bgra: &mut [u8],
    tile: tile::grid::TileId,
    tile_size_px: u16,
    value: u32,
) {
    let tile_size = tile_size_px as usize;
    if tile_size == 0 || raw_bgra.len() < tile_size * tile_size * 4 {
        return;
    }

    let tile_x0 = tile.x as usize * tile_size;
    let tile_y0 = tile.y as usize * tile_size;
    let tile_x1 = tile_x0 + tile_size;
    let tile_y1 = tile_y0 + tile_size;

    if tile_x0 >= visual_marker::MARKER_W || tile_y0 >= visual_marker::MARKER_H {
        return;
    }

    for row in 0..visual_marker::ROWS {
        for col in 0..visual_marker::COLS {
            let bit_idx = row * visual_marker::COLS + col;
            let bit = (value >> bit_idx) & 1;
            let luma = if bit == 1 {
                visual_marker::LUMA_HIGH
            } else {
                visual_marker::LUMA_LOW
            };
            let marker_x0 = col * visual_marker::TILE_PX;
            let marker_y0 = row * visual_marker::TILE_PX;
            let marker_x1 = marker_x0 + visual_marker::TILE_PX;
            let marker_y1 = marker_y0 + visual_marker::TILE_PX;

            let x0 = marker_x0.max(tile_x0);
            let y0 = marker_y0.max(tile_y0);
            let x1 = marker_x1.min(tile_x1);
            let y1 = marker_y1.min(tile_y1);
            if x0 >= x1 || y0 >= y1 {
                continue;
            }

            for y in y0..y1 {
                let local_y = y - tile_y0;
                for x in x0..x1 {
                    let local_x = x - tile_x0;
                    let idx = (local_y * tile_size + local_x) * 4;
                    if idx + 3 < raw_bgra.len() {
                        raw_bgra[idx] = luma;
                        raw_bgra[idx + 1] = luma;
                        raw_bgra[idx + 2] = luma;
                        raw_bgra[idx + 3] = 255;
                    }
                }
            }
        }
    }
}

#[allow(dead_code)]
fn should_try_xdamage_for_tile_stream(backend_kind: &str) -> bool {
    backend_kind == "x11"
}

fn make_damage_backend(
    width: u32,
    height: u32,
    backend_kind: &'static str,
    x11_damage_hint: Option<&X11DamageHint>,
) -> Box<dyn capture::damage::DamageBackend> {
    #[cfg(not(target_os = "linux"))]
    let _ = (backend_kind, x11_damage_hint);

    #[cfg(target_os = "linux")]
    {
        if should_try_xdamage_for_tile_stream(backend_kind) {
            // The capturing backend's exact authenticated connection wins: a
            // private session on :99 must neither attach to process DISPLAY
            // nor rely on ambient Xauthority discovery.
            let fallback_display = std::env::var("DISPLAY").unwrap_or_else(|_| ":0".to_string());
            let display = x11_damage_hint
                .map(|hint| hint.display.as_str())
                .unwrap_or(fallback_display.as_str());
            let result = match x11_damage_hint {
                Some(hint) => {
                    capture::x11_damage::X11DamageBackend::with_connection(&hint.connection)
                }
                None => capture::x11_damage::X11DamageBackend::new(display),
            };
            match result {
                Ok(backend) => {
                    eprintln!("[display/tile] XDamage backend enabled on DISPLAY={display}");
                    return Box::new(backend);
                }
                Err(e) => {
                    eprintln!(
                        "[display/tile] XDamage unavailable on DISPLAY={display}: {e}; \
                         tile stream will use frame-diff fallback"
                    );
                }
            }
        } else {
            eprintln!("[display/tile] backend={backend_kind} uses frame-diff tile damage fallback");
        }
    }

    Box::new(capture::damage::NullDamageBackend::new(width, height))
}

/// RIDs of the pool's always-on baseline bank
/// ([`encode::pool::BASELINE_CODEC`]), in spec order (descending
/// bitrate; last entry is the floor). This is the layer set the
/// layer-policy coordinator manages: on-demand slots are excluded by
/// `always_on_ids` (they're lease-refcounted, not policy-managed), and
/// non-baseline always-on entries don't exist today but are filtered
/// for robustness. Keyed to `BASELINE_CODEC` — not a codec literal —
/// so the Windows H.264 bank is governed the same way as the VP8
/// simulcast bank on macOS/Linux.
fn baseline_always_on_rids(ids: Vec<encode::pool::EncoderId>) -> Vec<encode::pool::SimulcastRid> {
    ids.into_iter()
        .filter(|id| id.codec == encode::pool::BASELINE_CODEC)
        .map(|id| id.rid)
        .collect()
}

/// Encode a full-screen tile snapshot into wire frames **once**; the
/// caller fans the refcounted frames out to any number of peers. The
/// raw-copy + RLE + lossless-WebP encode of the whole screen is the
/// expensive part of a snapshot, and it is identical for every peer —
/// per-peer re-encoding scaled that cost with viewer count.
///
/// Returns `None` (after logging) when encoding or packing fails.
/// Records one `record_tile_snapshot_source` sample per snapshot
/// encoded (not per peer served — the counters measure generated wire
/// frames/bytes).
async fn encode_tile_snapshot_frames(
    frame: Arc<Frame>,
    epoch: u32,
    snapshot_id: u32,
    visual_marker_value: Option<u32>,
    counters: &DisplayMetricsCounters,
) -> Option<Vec<bytes::Bytes>> {
    let grid = tile_grid_for_frame(&frame)?;
    let encode_result = tokio::task::spawn_blocking(move || {
        let records = encode_tile_records(&frame, all_tile_ids(&grid), visual_marker_value)?;
        Ok::<_, tile::encode::TileEncodeError>((grid, records))
    })
    .await;

    let Ok(Ok((grid, records))) = encode_result else {
        eprintln!("[display/tile] snapshot tile encode failed");
        return None;
    };

    let record_count = records.len();
    let frames = match tile::transport::pack_snapshot_chunks(
        epoch,
        snapshot_id,
        grid.width_tiles,
        grid.height_tiles,
        grid.tile_size_px,
        records,
    ) {
        Ok(frames) => frames,
        Err(e) => {
            eprintln!("[display/tile] snapshot pack failed: {e}");
            return None;
        }
    };

    let mut out = Vec::with_capacity(frames.len());
    let mut byte_count = 0usize;
    for frame in frames {
        match tile::transport::encode_frame(&frame) {
            Ok(bytes) => {
                byte_count = byte_count.saturating_add(bytes.len());
                out.push(bytes::Bytes::from(bytes));
            }
            Err(e) => eprintln!("[display/tile] snapshot wire encode failed: {e}"),
        }
    }
    counters.record_tile_snapshot_source(record_count, out.len(), byte_count);
    Some(out)
}

/// Publish already-encoded snapshot wire frames to one peer as one
/// **complete group** (refcount bumps per chunk; see
/// [`encode_tile_snapshot_frames`]). Synchronous latest-wins hand-off:
/// the producer never awaits while holding a group, and a cancelled
/// producer publishes nothing — a partial baseline can exist neither
/// upstream (the peer's mailbox) nor in the driver's pre-open queue.
fn send_tile_snapshot_frames_to_peer(
    peer: &Arc<webrtc::WebRtcPeer>,
    frames: &[bytes::Bytes],
    snapshot_id: u32,
) {
    peer.send_tile_snapshot_group(snapshot_id, frames.to_vec());
}

async fn send_tile_snapshot_to_peer(
    peer: Arc<webrtc::WebRtcPeer>,
    frame: Arc<Frame>,
    epoch: u32,
    snapshot_id: u32,
    visual_marker_value: Option<u32>,
    counters: Arc<DisplayMetricsCounters>,
) {
    if let Some(frames) =
        encode_tile_snapshot_frames(frame, epoch, snapshot_id, visual_marker_value, &counters).await
    {
        send_tile_snapshot_frames_to_peer(&peer, &frames, snapshot_id);
    }
}

async fn send_tile_control_to_peers(
    peers: &[Arc<webrtc::WebRtcPeer>],
    frame: tile::transport::TileFrame,
    context: &str,
) {
    match tile::transport::encode_frame(&frame) {
        Ok(bytes) => {
            let bytes = bytes::Bytes::from(bytes);
            for peer in peers {
                if let Err(e) = peer.send_tile_control_frame(bytes.clone()).await {
                    eprintln!("[display/tile] {context} send failed: {e}");
                }
            }
        }
        Err(e) => eprintln!("[display/tile] {context} encode failed: {e}"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_latest_tile_snapshot_to_peer_id(
    peers: Arc<RwLock<HashMap<PeerId, Arc<webrtc::WebRtcPeer>>>>,
    latest_frame: Arc<RwLock<Option<Arc<Frame>>>>,
    tile_epoch: Arc<AtomicU32>,
    tile_snapshot_id: Arc<AtomicU32>,
    marker_flag: Arc<AtomicBool>,
    counters: Arc<DisplayMetricsCounters>,
    session_epoch: Instant,
    peer_id: PeerId,
    context: &'static str,
) {
    let peer = peers.read().await.get(&peer_id).cloned();
    let Some(peer) = peer else {
        return;
    };
    let frame = latest_frame.read().await.clone();
    let Some(frame) = frame else {
        eprintln!("[display/tile] {context}: no latest frame available for snapshot");
        return;
    };
    let epoch = tile_epoch.load(Ordering::Relaxed);
    let snapshot_id = tile_snapshot_id.fetch_add(1, Ordering::Relaxed);
    let visual_marker_value = current_visual_marker_value(&marker_flag, session_epoch);
    send_tile_snapshot_to_peer(
        peer,
        frame,
        epoch,
        snapshot_id,
        visual_marker_value,
        counters,
    )
    .await;
}

/// Insert into the tile-subscriber set, refreshing the lock-free gauge
/// inside the same write critical section so the capture demand probe
/// never observes a set/gauge mismatch.
async fn tile_subscribers_insert(
    subscribers: &Arc<RwLock<HashSet<PeerId>>>,
    gauge: &Arc<AtomicUsize>,
    peer_id: PeerId,
) {
    let mut set = subscribers.write().await;
    set.insert(peer_id);
    gauge.store(set.len(), Ordering::Relaxed);
}

/// Remove from the tile-subscriber set; same gauge contract as
/// [`tile_subscribers_insert`].
async fn tile_subscribers_remove(
    subscribers: &Arc<RwLock<HashSet<PeerId>>>,
    gauge: &Arc<AtomicUsize>,
    peer_id: PeerId,
) {
    let mut set = subscribers.write().await;
    set.remove(&peer_id);
    gauge.store(set.len(), Ordering::Relaxed);
}

async fn tile_subscriber_peer_handles(
    peers: &Arc<RwLock<HashMap<PeerId, Arc<webrtc::WebRtcPeer>>>>,
    subscribers: &Arc<RwLock<HashSet<PeerId>>>,
) -> Vec<Arc<webrtc::WebRtcPeer>> {
    let ids: Vec<PeerId> = subscribers.read().await.iter().copied().collect();
    if ids.is_empty() {
        return Vec::new();
    }
    let peers = peers.read().await;
    ids.into_iter()
        .filter_map(|id| peers.get(&id).cloned())
        .collect()
}

/// Core of the per-peer reaper (see [`DisplaySession::spawn_peer_reaper`]):
/// remove `peer_id`'s registration — but only while the map still holds
/// **this** peer (`Arc::ptr_eq`), so a reaper firing late for a replaced
/// peer leaves its successor untouched, and a peer already removed by
/// `remove_peer` is not double-decremented. Returns whether it removed.
async fn reap_peer_registration(
    peers: &Arc<RwLock<HashMap<PeerId, Arc<webrtc::WebRtcPeer>>>>,
    tile_subscribers: &Arc<RwLock<HashSet<PeerId>>>,
    tile_subscriber_gauge: &Arc<AtomicUsize>,
    counters: &Arc<DisplayMetricsCounters>,
    peer_id: PeerId,
    peer: &Arc<webrtc::WebRtcPeer>,
) -> bool {
    let removed = {
        let mut guard = peers.write().await;
        match guard.get(&peer_id) {
            Some(current) if Arc::ptr_eq(current, peer) => {
                guard.remove(&peer_id);
                true
            }
            _ => false,
        }
    };
    if removed {
        tile_subscribers_remove(tile_subscribers, tile_subscriber_gauge, peer_id).await;
        counters.peer_count.fetch_sub(1, Ordering::Relaxed);
    }
    removed
}

impl DisplaySession {
    /// Create a new display session.  Does NOT start capture -- call `start()`.
    pub fn new(display_id: u32, backend: Arc<dyn DisplayBackend>) -> Self {
        let (frame_tx, _) = broadcast::channel(16);
        Self {
            display_id,
            backend,
            frame_tx,
            latest_frame: Arc::new(RwLock::new(None)),
            peers: Arc::new(RwLock::new(HashMap::new())),
            capture_handle: Mutex::new(None),
            shutdown: CancellationToken::new(),
            counters: Arc::new(DisplayMetricsCounters::new()),
            backend_drop_counter_wired: AtomicBool::new(false),
            metrics_epoch: Mutex::new(Instant::now()),
            clipboard_monitor: Arc::new(clipboard::ClipboardMonitor::new()),
            clipboard_handle: Mutex::new(None),
            browser_clipboard_tasks: Arc::new(std::sync::Mutex::new(Vec::new())),
            input_queue: Arc::new(input_queue::InputQueue::new()),
            input_pump_started: AtomicBool::new(false),
            input_pump_handle: std::sync::Mutex::new(None),
            browser_interactive_seal_state: Arc::new(AtomicU8::new(0)),
            pool_feed_keyframe_tx: Mutex::new(None),
            pool: std::sync::OnceLock::new(),
            pool_feed_bridge_handle: Mutex::new(None),
            tile_subscribers: Arc::new(RwLock::new(HashSet::new())),
            tile_subscriber_gauge: Arc::new(AtomicUsize::new(0)),
            tile_video_active: Arc::new(AtomicBool::new(false)),
            layer_policy_kick: Arc::new(tokio::sync::Notify::new()),
            capture_burst_until_ms: Arc::new(AtomicU64::new(0)),
            external_frame_demand_until_ms: Arc::new(AtomicU64::new(0)),
            internal_frame_subscribers: Arc::new(AtomicUsize::new(0)),
            tile_stream_handle: Mutex::new(None),
            tile_replay: Arc::new(RwLock::new(tile::recovery::TileUpdateReplayBuffer::new())),
            tile_epoch: Arc::new(AtomicU32::new(1)),
            tile_snapshot_id: Arc::new(AtomicU32::new(1)),
            diagnostics_visual_marker: Arc::new(AtomicBool::new(false)),
            agent_visible: Arc::new(AtomicBool::new(true)),
            session_epoch: Instant::now(),
            layer_policy_handle: Mutex::new(None),
            video_bank_disabled: AtomicBool::new(false),
        }
    }

    /// Run this session without the always-on video encoder bank, exactly
    /// like a synthetic session does: the empty pool is an explicitly
    /// supported state, and on-demand encoder flows still work. For
    /// sessions whose only viewers ride the tile-socket stream (Codex
    /// Cloud workers), the bank would burn CPU encoding video nobody can
    /// ever subscribe to. Must be called before [`Self::start`].
    pub fn disable_video_bank(&self) {
        self.video_bank_disabled.store(true, Ordering::Relaxed);
    }

    /// Set whether agents may see this display (see the `agent_visible`
    /// field docs). Callers only ever *raise* visibility automatically on
    /// an explicit user grant; creation-time hiding happens before the
    /// session enters the registry.
    pub fn set_agent_visible(&self, visible: bool) {
        self.agent_visible.store(visible, Ordering::Relaxed);
    }

    /// Whether agents may see this display. `false` = private user view.
    pub fn agent_visible(&self) -> bool {
        self.agent_visible.load(Ordering::Relaxed)
    }

    /// Toggle the Phase 0 visual-freshness diagnostic marker on or off.
    /// Idempotent. Effective on the next encoder-tick after the store
    /// (Relaxed ordering is sufficient — this is a diagnostic flag, no
    /// happens-before requirement against the marker's pixel writes).
    ///
    /// Visible to ALL viewers of this display when on, since the marker
    /// is stamped pre-encoder. Operators enable it for a smoke run and
    /// disable it after collecting the NDJSON transcript.
    pub fn set_diagnostics_visual_marker(&self, enabled: bool) {
        self.diagnostics_visual_marker
            .store(enabled, Ordering::Relaxed);
    }

    /// Read the current state of the diagnostic marker flag. Used by the
    /// runtime toggle handler for idempotency reporting.
    pub fn diagnostics_visual_marker_enabled(&self) -> bool {
        self.diagnostics_visual_marker.load(Ordering::Relaxed)
    }

    /// Start the capture and encoding pipeline.
    ///
    /// Spawns:
    /// 1. **Capture bridge** -- reads frames from the backend mpsc, updates
    ///    `latest_frame`, and broadcasts to subscribers.
    /// 2. **Encoder** -- subscribes to the broadcast, converts BGRA->I420,
    ///    VP8-encodes, and fans out `Arc<EncodedFrame>` to each peer's bounded
    ///    channel.
    /// 3. **FrameRegistry sampler** (if provided) -- 1 Hz JPEG capture for
    ///    model sampling and presence tools.
    ///
    /// If `events` is provided, `DisplayEvent::Resize` is emitted when
    /// the capture backend delivers frames at a different resolution than the
    /// current encoder expects.  The encoder is transparently recreated with
    /// the new dimensions.
    pub async fn start(
        &self,
        fps: u32,
        frame_registry: Option<
            std::sync::Arc<tokio::sync::RwLock<intendant_core::frames::FrameRegistry>>,
        >,
        events: Option<DisplayEventSender>,
    ) -> Result<(), CallerError> {
        // Observability: hand the backend the pre-bridge drop counter
        // before capture starts so its very first session is covered.
        // Backends that don't wire it return false and the metrics
        // report the drop count as unknown (`bdrops=n/a`).
        let drop_counter_wired = self
            .backend
            .install_capture_frame_drop_counter(Arc::clone(&self.counters.capture_backend_drops));
        self.backend_drop_counter_wired
            .store(drop_counter_wired, Ordering::Relaxed);

        let mut capture_rx = self.backend.start_capture(fps).await?;

        // Source resolution is resolved AFTER `start_capture` because
        // some backends (Wayland portal) revise dims during capture
        // negotiation. Normalize to even dims as the single point of
        // enforcement for the bridge + pool + encoder chain — VP8
        // encoder construction and `downscale_i420` both require even
        // dims, and most backends already apply `& !1` (X11Backend::new
        // does), but defending here means the contract holds even if a
        // future backend forgets.
        let (raw_width, raw_height) = self.backend.resolution();
        let width = raw_width & !1;
        let height = raw_height & !1;

        // Phase 4b validation guard. If `vp8_simulcast` would produce
        // no encodable layers at these dims, fail loud BEFORE spawning
        // the capture bridge and AFTER cleanly tearing down the
        // backend's capture state. `EncoderPool::new` accepts an empty
        // always-on set deliberately (many unit tests pass
        // `|_, _| vec![]` for on-demand-only flows), but production
        // always-on must be guaranteed — half-initializing a pool that
        // emits no media is the silent-black-screen class.
        //
        // This check runs before the `tokio::spawn` below — leaving a
        // backend capture thread running after `start()` reports
        // failure is the leak class to avoid (X11's capture thread, in
        // particular, ignores send-on-dropped-rx and only exits on
        // explicit `stop_capture`).
        // On Windows the always-on baseline is a single H.264 layer (VP8 is
        // gated off — see `encode::pool::BASELINE_CODEC`), so the guard checks
        // that the single full-resolution layer clears MIN_LAYER_DIM rather
        // than the VP8 simulcast set.
        //
        // Synthetic sessions (headless test rigs — `synthetic::KIND`) run
        // with an EMPTY always-on bank instead: spinning encoders for a test
        // card would touch real codec stacks (Media Foundation H.264 on
        // Windows) and burn CPU in every spawned test daemon for a stream
        // nobody watches. An empty pool is explicitly supported (on-demand
        // flows), so the empty-baseline guard below — which protects real
        // displays from the silent-black-screen class — does not apply.
        let synthetic_source = self.backend.kind() == synthetic::KIND;
        let bankless = synthetic_source || self.video_bank_disabled.load(Ordering::Relaxed);
        #[cfg(not(target_os = "windows"))]
        let baseline_empty = encode::pool::LayerSpec::vp8_simulcast(width, height, fps).is_empty();
        #[cfg(target_os = "windows")]
        let baseline_empty =
            width < encode::pool::MIN_LAYER_DIM || height < encode::pool::MIN_LAYER_DIM;
        if baseline_empty && !bankless {
            self.backend.stop_capture().await;
            return Err(CallerError::Display(format!(
                "source too small for the always-on encoder baseline: \
                 {raw_width}x{raw_height} (normalized to {width}x{height}, \
                 below MIN_LAYER_DIM={})",
                encode::pool::MIN_LAYER_DIM,
            )));
        }

        // --- Task 1: Capture bridge ---
        let frame_tx = self.frame_tx.clone();
        let latest = Arc::clone(&self.latest_frame);
        let shutdown = self.shutdown.clone();
        let cap_counters = Arc::clone(&self.counters);
        let cap_display_id = self.display_id;
        let events_for_encoder = events.clone();

        let capture_handle = tokio::spawn(async move {
            let mut clean_shutdown = false;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => { clean_shutdown = true; break; }
                    frame = capture_rx.recv() => {
                        let Some(frame) = frame else {
                            // Backend stopped — portal session ended, capture
                            // thread crashed, or display was disconnected.
                            eprintln!(
                                "[display/capture] display {} capture backend stopped \
                                 (channel closed), capture bridge exiting",
                                cap_display_id,
                            );
                            break;
                        };
                        // Recover from scheduling stalls by skipping to
                        // the newest queued frame; superseded frames
                        // count toward the capture rate (they arrived)
                        // and the coalesced counter (they were never
                        // broadcast) so a starved-runtime window is
                        // legible in the metrics instead of reading as
                        // a slow source.
                        let (frame, frame_kind, superseded) =
                            drain_capture_rx_to_newest(&mut capture_rx, frame);
                        for kind in &superseded {
                            cap_counters.capture_frames.fetch_add(1, Ordering::Relaxed);
                            cap_counters.capture_coalesced.fetch_add(1, Ordering::Relaxed);
                            if *kind == CapturedFrameKind::Idle {
                                cap_counters
                                    .capture_idle_frames
                                    .fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        cap_counters.capture_frames.fetch_add(1, Ordering::Relaxed);
                        // Delivery truth from the drain, not the frame:
                        // the damage union may have rewritten an idle
                        // survivor's annotation for consumers.
                        if frame_kind == CapturedFrameKind::Idle {
                            cap_counters
                                .capture_idle_frames
                                .fetch_add(1, Ordering::Relaxed);
                        }
                        let arc_frame = Arc::new(frame);
                        *latest.write().await = Some(Arc::clone(&arc_frame));
                        // If no subscribers, the send fails -- count as a drop.
                        if frame_tx.send(arc_frame).is_err() {
                            cap_counters.capture_drops.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            // If the backend stopped unexpectedly (not a clean shutdown),
            // emit DisplayCaptureLost so the session can be cleaned up.
            if !clean_shutdown {
                if let Some(ref events) = events {
                    let _ = events.send(DisplayEvent::CaptureLost {
                        display_id: cap_display_id,
                        reason: "capture backend stopped".to_string(),
                    });
                }
            }
        });
        *self.capture_handle.lock().await = Some(capture_handle);

        // Construct the shared encoder pool with a VP8 simulcast-capable
        // layer factory (full / half / quarter, dropping any below
        // MIN_LAYER_DIM). The pool spawns one VP8 encoder thread per
        // surviving layer immediately; each thread blocks in
        // `blocking_recv` until the pool-feed bridge below starts
        // publishing I420 frames. Idle cost is negligible per layer.
        //
        // Whether each layer actually emits frames is governed by the
        // demand-bound (#48) and capacity policies (4d.3b). Default
        // demand is shaped by the connecting peer:
        //   - local DisplaySlot single-RID viewer (post-#58 default):
        //     demands `f` only → upper layers stay paused;
        //   - federated single-encoding/no-recv-simulcast viewer
        //     (post-#48 floor pick): demands `q` only → upper layers
        //     stay paused;
        //   - opt-in multi-RID viewer (offer carries
        //     `a=simulcast:recv f;h;q`): demands `{f,h,q}` → all
        //     layers emit. This is the experimental adaptive-bandwidth
        //     path, not the standard configuration.
        //
        // `get_or_init` swallows concurrent initializations cheaply;
        // in practice `start()` is called at most once per session.
        // Always-on layer factory. The factory receives the (possibly
        // resized) source dims and re-derives the layout from them — so a
        // runtime resize regenerates the layer set at the new dims rather
        // than rescaling (and accumulating rounding drift on) the previous
        // epoch's handles. This is the contract from 4a-fix-#3: every
        // construction site (initial spawn AND on_resize) goes through the
        // factory's `normalize_layer_dims` filter.
        //
        // macOS/Linux: VP8 simulcast (up to full / half / quarter). The
        // multi-RID end-to-end machinery (answer SDP carrying
        // `a=simulcast:send f;h;q` + per-rid lines, multi-forwarder intake,
        // TWCC-driven per-layer pick) lights up only when a peer offers the
        // matching `a=simulcast:recv f;h;q` hint; the default DisplaySlot and
        // federated paths leave it dormant.
        //
        // Windows: a single full-resolution H.264 layer (`BASELINE_CODEC` is
        // H.264 there because VP8/libvpx is gated off). H.264 isn't
        // simulcast in this pool — matching the existing `LayerSpec::single`
        // rationale — so the always-on bank is one layer the Media
        // Foundation encoder serves.
        // (Synthetic sessions return an empty always-on set — see the
        // `synthetic_source` rationale above the empty-baseline guard.)
        #[cfg(not(target_os = "windows"))]
        let layer_factory = move |w: u32, h: u32| {
            if bankless {
                return Vec::new();
            }
            encode::pool::LayerSpec::vp8_simulcast(w, h, fps)
        };
        #[cfg(target_os = "windows")]
        let layer_factory = move |w: u32, h: u32| {
            if bankless {
                return Vec::new();
            }
            vec![encode::pool::LayerSpec::single(
                encode::pool::CodecKind::H264,
                w,
                h,
                fps,
            )]
        };

        let pool_arc = Arc::clone(self.pool.get_or_init(|| {
            Arc::new(encode::pool::EncoderPool::new(
                width,
                height,
                fps,
                layer_factory,
                // Pool encoders feed the same metrics counters as the
                // capture bridge so DisplayMetricsSnapshot continues to
                // reflect total throughput. Pool is the sole producer
                // since 3c.4b deleted the legacy fan-out.
                Some(Arc::clone(&self.counters)),
            ))
        }));

        // Demand-aware capture pacing: give the backend the composed
        // demand probe before the bridges spawn. Polling backends (X11,
        // synthetic) drop to the 1 fps keepalive while nothing consumes
        // frames; event-driven backends ignore the probe. See
        // [`Self::install_capture_demand_probe`].
        self.install_capture_demand_probe(&pool_arc);

        // 3c.4d: spawn the pool-feed bridge eagerly. The bridge owns
        // BGRA→I420 conversion and `pool.push_i420_frame`; it pumps
        // every always-on encoder for the lifetime of the session,
        // independent of whether any peer is connected. Replaces the
        // previous lazy spawn from `handle_offer_pool_mode` (then
        // `ensure_pool_feed_bridge_started`) — see
        // [`Self::spawn_pool_feed_bridge`] for the rationale.
        self.spawn_pool_feed_bridge(Arc::clone(&pool_arc), fps, events_for_encoder)
            .await;
        self.spawn_tile_stream_bridge(fps).await;

        // 4d.3b: spawn the single layer-policy coordinator. One task
        // owns `pool.pause_layer` / `pool.resume_layer` decisions
        // for this display. Three policies vote (presence,
        // aggregate-TWCC, per-RID-RR) and the coordinator composes
        // by intersection — pause wins; resume requires every
        // active policy to agree. Replaces the previous design that
        // ran each policy as an independent task writing to the
        // pool, which produced opposite actions when one policy had
        // signal and another didn't (the per-RID "no signal →
        // default Wanted" semantic would resume layers the TWCC
        // policy had paused).
        //
        // Three closures, all capturing `Arc<EncoderPool>` and
        // querying it fresh each tick — `pool.on_resize` regenerates
        // always-on layer handles, so snapshots taken at spawn time
        // would go stale.
        //
        // All three are keyed to `encode::pool::BASELINE_CODEC` — the
        // always-on bank's codec (VP8 simulcast on macOS/Linux, the
        // single full-resolution H.264 layer on Windows). A literal
        // `CodecKind::Vp8` here left the coordinator inert on Windows
        // (no VP8 layers → empty rid set → every tick skipped), so the
        // zero-peer pause never fired and an unwatched Windows session
        // converted + encoded at full rate forever.
        //
        //   - `get_current_rids` returns the pool's always-on baseline
        //     layer set in spec order (descending bitrate; last entry
        //     is floor). Coordinator derives the floor + upper-layer
        //     split internally; with the single-layer Windows bank the
        //     one layer IS the floor and the congestion cascade has no
        //     upper layers to act on.
        //   - `is_layer_paused` queries actual pool state for one
        //     RID — diffing against actual (rather than against an
        //     internal `last_applied`) handles the resize-
        //     regenerates-active case correctly.
        //   - `on_action` routes `CapacityAction::PauseLayer` /
        //     `ResumeLayer` to `pool.pause_layer` /
        //     `pool.resume_layer` with `BASELINE_CODEC`.
        //
        // The 5 s zero-peer pause debounce, the 5 s drop /
        // 1 s restore debounces for both TWCC and RR, and the
        // hysteresis between drop (0.05) and recovery (0.02)
        // thresholds all live inside the coordinator and are
        // configured via `CapacityPolicyConfig::default()`.
        let pool_for_rids = Arc::clone(&pool_arc);
        let get_current_rids: Box<dyn Fn() -> Vec<encode::pool::SimulcastRid> + Send + Sync> =
            Box::new(move || baseline_always_on_rids(pool_for_rids.always_on_ids()));
        let pool_for_query = Arc::clone(&pool_arc);
        let is_layer_paused: aggregator::LayerPauseProbe = Box::new(move |rid| {
            pool_for_query.is_layer_paused(encode::pool::BASELINE_CODEC, rid.clone())
        });
        let pool_for_action = Arc::clone(&pool_arc);
        let action_display_id = self.display_id;
        let on_action: Box<dyn Fn(aggregator::CapacityAction) + Send + Sync> =
            Box::new(move |action| {
                // Operational observability: one line per layer-policy
                // action. Volume is bounded by the cascade (max 4
                // events per drop+recover cycle: pause top, pause mid,
                // resume mid, resume top) plus presence transitions.
                // Format mirrors the action variant for grep-ability:
                // `[layer-policy] display <id>: PauseLayer(<rid>)` /
                // `ResumeLayer(<rid>)`; the coordinator logs the vote
                // vector behind the burst on its own `decision:` line.
                match &action {
                    aggregator::CapacityAction::PauseLayer(rid) => {
                        eprintln!(
                            "[layer-policy] display {action_display_id}: PauseLayer({rid:?})"
                        );
                    }
                    aggregator::CapacityAction::ResumeLayer(rid) => {
                        eprintln!(
                            "[layer-policy] display {action_display_id}: ResumeLayer({rid:?})"
                        );
                    }
                }
                match action {
                    aggregator::CapacityAction::PauseLayer(rid) => {
                        pool_for_action.pause_layer(encode::pool::BASELINE_CODEC, rid);
                    }
                    aggregator::CapacityAction::ResumeLayer(rid) => {
                        pool_for_action.resume_layer(encode::pool::BASELINE_CODEC, rid);
                    }
                }
            });
        // Tile-standby reconcile hooks for on-demand slots (the
        // always-on bank's standby falls out of the demanded-layer
        // bound; on-demand slots are lease-refcounted per peer and
        // need their own holder-aware pause/resume). Same
        // closure-injection shape as the always-on hooks above.
        let pool_for_od_ids = Arc::clone(&pool_arc);
        let pool_for_od_probe = Arc::clone(&pool_arc);
        let pool_for_od_action = Arc::clone(&pool_arc);
        let on_demand_hooks = aggregator::OnDemandStandbyHooks {
            subscribed_ids: Box::new(move || pool_for_od_ids.subscribed_on_demand_ids()),
            is_paused: Box::new(move |id: &encode::pool::EncoderId| {
                pool_for_od_probe.is_layer_paused(id.codec, id.rid.clone())
            }),
            set_paused: Box::new(move |id: &encode::pool::EncoderId, paused: bool| {
                if paused {
                    pool_for_od_action.pause_layer(id.codec, id.rid.clone());
                } else {
                    pool_for_od_action.resume_layer(id.codec, id.rid.clone());
                }
            }),
        };
        let pool_for_federated_respec = Arc::clone(&pool_arc);
        let layer_policy_task = aggregator::spawn_layer_policy_coordinator(
            self.display_id,
            Arc::clone(&self.peers),
            get_current_rids,
            is_layer_paused,
            on_action,
            on_demand_hooks,
            Box::new(move |rung| {
                pool_for_federated_respec.respec_federated(rung);
            }),
            Arc::clone(&self.layer_policy_kick),
            aggregator::CapacityPolicyConfig::default(),
            self.shutdown.clone(),
        );
        *self.layer_policy_handle.lock().await = Some(layer_policy_task);

        // --- Task 3: FrameRegistry sampler (1 Hz JPEG for model feeds) ---
        if let Some(registry) = frame_registry {
            let latest = Arc::clone(&self.latest_frame);
            let shutdown_reg = self.shutdown.clone();
            let display_id = self.display_id;
            let agent_visible = Arc::clone(&self.agent_visible);
            let mut frame_counter = 0u64;
            let reg_handle = tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
                // The frame the cached JPEG was encoded from, so an
                // unchanged `latest_frame` (event-driven backends emit
                // nothing while the desktop is idle) re-registers the
                // cached bytes instead of re-encoding the identical
                // image every second.
                let mut last_jpeg: Option<(Arc<Frame>, Vec<u8>)> = None;
                loop {
                    tokio::select! {
                        _ = shutdown_reg.cancelled() => break,
                        _ = interval.tick() => {
                            // The FrameRegistry is a model feed (agent
                            // auto-attach, presence frame tools, MCP
                            // list_frames/read_frame). A private user view
                            // must publish nothing to it — checked per tick
                            // so a later "share with agent" upgrade starts
                            // publishing without a capture restart.
                            if !agent_visible.load(Ordering::Relaxed) { continue }
                            let frame = latest.read().await.clone();
                            let Some(frame) = frame else { continue };
                            let w = frame.width;
                            let h = frame.height;
                            let cache_hit = last_jpeg
                                .as_ref()
                                .is_some_and(|(cached, _)| Arc::ptr_eq(cached, &frame));
                            if !cache_hit {
                                // Encode BGRA/RGBA → JPEG on blocking pool
                                let encode_frame = Arc::clone(&frame);
                                let jpeg = tokio::task::spawn_blocking(move || {
                                    let rgba_data = frame_to_tight_rgba(&encode_frame);
                                    let img = image::RgbaImage::from_raw(w, h, rgba_data)?;
                                    let mut buf = std::io::Cursor::new(Vec::new());
                                    img.write_to(&mut buf, image::ImageFormat::Jpeg).ok()?;
                                    Some(buf.into_inner())
                                }).await.ok().flatten();
                                // On encode failure, register nothing this
                                // tick (matching the old behavior) rather
                                // than re-publishing a stale cache entry
                                // as if it were this frame.
                                let Some(jpeg) = jpeg else { continue };
                                last_jpeg = Some((frame, jpeg));
                            }
                            let Some((_, jpeg_bytes)) = last_jpeg.as_ref() else { continue };
                            frame_counter += 1;
                            let stream = format!("display_{}", display_id);
                            let frame_id = format!("{}-f{}", stream, frame_counter);
                            let meta = presence_core::FrameMeta {
                                frame_id,
                                stream,
                                timestamp: chrono::Utc::now().to_rfc3339(),
                                sent_to_live: false,
                                live_resolution: None,
                                hq_resolution: Some(format!("{}x{}", w, h)),
                                note: None,
                            };
                            let mut reg = registry.write().await;
                            let _ = reg.register(meta, jpeg_bytes);
                        }
                    }
                }
            });
            // Managed by shutdown token; task self-cancels on stop().
            drop(reg_handle);
        }

        Ok(())
    }

    /// Read the current metrics snapshot and reset the rate counters.
    ///
    /// The returned snapshot covers the window since the last call to
    /// `metrics()` (or since `start()` if this is the first call).
    pub async fn metrics(&self) -> DisplayMetricsSnapshot {
        let mut epoch = self.metrics_epoch.lock().await;
        let mut snap = DisplayMetricsSnapshot::from_counters(
            &self.counters,
            self.display_id,
            self.backend.resolution(),
            &epoch,
        );
        *epoch = Instant::now();
        snap.uptime_secs = self.session_epoch.elapsed().as_secs();
        // Unwired backend = the pre-bridge drop count is unknown, not
        // zero; `from_counters` filled `Some(n)` from the (never
        // incremented) counter, so downgrade honestly.
        if !self.backend_drop_counter_wired.load(Ordering::Relaxed) {
            snap.capture_backend_drops = None;
        }
        if let Some(pool) = self.pool.get() {
            snap.paused_layers = pool.paused_baseline_rids();
            snap.active_consumer = pool.has_active_consumer();
        }
        snap
    }

    /// Spawn a background task that logs a one-line metrics summary every 30s.
    ///
    /// The task runs until the session's shutdown token is cancelled.
    /// Returns the join handle so callers can await it if desired, but
    /// typically the shutdown token handles cleanup.
    pub fn spawn_metrics_logger(
        self: &Arc<Self>,
        events: Option<DisplayEventSender>,
    ) -> JoinHandle<()> {
        let session = Arc::clone(self);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(30));
            // Skip the immediate first tick.
            interval.tick().await;
            // Last logged pipeline-state fingerprint; the state line
            // below fires only on change, so it is rate-limited to at
            // most one line per 30 s tick by construction.
            let mut last_state: Option<String> = None;
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = interval.tick() => {
                        let m = session.metrics().await;
                        eprintln!(
                            "[display/metrics] id={} capture={:.1}fps encode={:.1}fps \
                             drops=cap:{}/enc:{}/peer:{} peers={} freshness_avg={:.1}ms res={}x{} \
                             tile=dirty:{}r/{}t/{:.3} delta={:.1}fps/{:.1}kbps/{}rec/skips:{} \
                             snap={}f/{:.1}kbps/{}rec up={}s idle={:.1}fps bdrops={} coal={} \
                             push=c{}/h{}/b{} paused=[{}] consumer={}",
                            m.display_id,
                            m.capture_fps,
                            m.encode_fps,
                            m.capture_drops,
                            m.encode_drops,
                            m.peer_drops,
                            m.peer_count,
                            m.encode_freshness_avg_ms,
                            m.resolution.0,
                            m.resolution.1,
                            m.tile_dirty_rects,
                            m.tile_dirty_tiles,
                            m.tile_dirty_fraction_avg,
                            m.tile_delta_fps,
                            m.tile_delta_kbps,
                            m.tile_delta_records,
                            m.tile_delta_cadence_skips,
                            m.tile_snapshot_frames,
                            m.tile_snapshot_kbps,
                            m.tile_snapshot_records,
                            m.uptime_secs,
                            m.capture_idle_fps,
                            match m.capture_backend_drops {
                                None => "n/a".to_string(),
                                Some(n) => n.to_string(),
                            },
                            m.capture_coalesced,
                            m.pool_feed_pushes_changed,
                            m.pool_feed_pushes_heartbeat,
                            m.pool_feed_pushes_burst,
                            m.paused_layers.join(","),
                            if m.active_consumer { 1 } else { 0 },
                        );
                        // Startup-flake observability: name the pipeline's
                        // throttle state whenever its classification
                        // changes, so a degraded boot window and its
                        // self-heal edge are explicit in the log instead
                        // of inferred from fps deltas 30 s apart.
                        let state = pipeline_state_fingerprint(&m);
                        if last_state.as_deref() != Some(state.as_str()) {
                            eprintln!(
                                "[display/pipeline-state] id={} {} (was: {}) up={}s",
                                m.display_id,
                                state,
                                last_state.as_deref().unwrap_or("<start>"),
                                m.uptime_secs,
                            );
                            last_state = Some(state);
                        }
                        if let Some(ref events) = events {
                            let _ = events.send(DisplayEvent::Metrics {
                                snapshot: Box::new(m),
                            });
                        }
                    }
                }
            }
        })
    }

    /// Stop capture, cancel all tasks, and close all peers.
    pub async fn stop(&self) {
        self.shutdown.cancel();
        self.clipboard_monitor.stop();
        // Close the input queue so the pump (which also observes the
        // shutdown token) drains to a deterministic stop and any
        // late-arriving lane pushes become no-ops.
        self.input_queue.close();
        // Input pump: same deterministic-teardown parity as the other
        // session-owned tasks. Await it BEFORE stopping the capture backend:
        // Wayland's portal session is also the input-injection transport, and
        // safety key/button releases must still have a live backend. The
        // std-mutex guard is dropped before the await (a held guard across
        // `.await` would be the classic deadlock-on-poll hazard).
        let input_pump = self
            .input_pump_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let mut backend_stopped = false;
        if let Some(mut h) = input_pump {
            const INPUT_PUMP_STOP_TIMEOUT: Duration = if cfg!(test) {
                Duration::from_millis(100)
            } else {
                Duration::from_secs(2)
            };
            if tokio::time::timeout(INPUT_PUMP_STOP_TIMEOUT, &mut h)
                .await
                .is_err()
            {
                // A platform injector can be waiting on the same portal or
                // capture transport that stop_capture tears down. Do not let
                // that in-flight call deadlock session shutdown forever: give
                // normal safety releases a bounded head start, then close the
                // backend to unblock it and bound the second wait too.
                eprintln!(
                    "[display/input] input pump did not stop within {:?}; stopping capture to unblock injection",
                    INPUT_PUMP_STOP_TIMEOUT
                );
                self.backend.stop_capture().await;
                backend_stopped = true;
                if tokio::time::timeout(INPUT_PUMP_STOP_TIMEOUT, &mut h)
                    .await
                    .is_err()
                {
                    eprintln!(
                        "[display/input] input pump remained stuck after backend stop; aborting it"
                    );
                    h.abort();
                    let _ = h.await;
                }
            }
        }
        if let Err(error) = self
            .drain_browser_clipboard_mutations(Duration::from_secs(2))
            .await
        {
            eprintln!("[display/clipboard] shutdown drain failed: {error}");
        }
        if !backend_stopped {
            self.backend.stop_capture().await;
        }

        if let Some(h) = self.capture_handle.lock().await.take() {
            let _ = h.await;
        }
        if let Some(h) = self.clipboard_handle.lock().await.take() {
            let _ = h.await;
        }
        // 3c.3b.3c-followup: the pool-feed bridge observes
        // `shutdown.cancel()` above and exits on its own, but for
        // deterministic shutdown ordering (and parity with the
        // other tasks DisplaySession owns) we take the handle and
        // await its completion here too.
        if let Some(h) = self.pool_feed_bridge_handle.lock().await.take() {
            let _ = h.await;
        }
        if let Some(h) = self.tile_stream_handle.lock().await.take() {
            let _ = h.await;
        }
        // 4d.3b: layer-policy coordinator observes the same
        // `shutdown` token and exits its tick loop on its own. Take
        // + await for deterministic teardown ordering (parity with
        // the bridge and capture handles above) and so a follow-up
        // `start()` doesn't leak the previous session's task.
        if let Some(h) = self.layer_policy_handle.lock().await.take() {
            let _ = h.await;
        }

        let mut peers = self.peers.write().await;
        for (_, peer) in peers.drain() {
            peer.close().await;
        }
    }

    /// Subscribe to the raw frame broadcast.
    pub fn subscribe_frames(&self) -> broadcast::Receiver<Arc<Frame>> {
        self.frame_tx.subscribe()
    }

    /// Whether the capture bridge is still live.
    ///
    /// This is a narrow lifecycle probe for callers that must not publish a
    /// newly created display until capture has produced a frame and remained
    /// alive through the readiness check. It is deliberately observational:
    /// normal capture loss is still reported by the display event stream.
    pub async fn capture_bridge_running(&self) -> bool {
        self.capture_handle
            .lock()
            .await
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
    }

    /// Get the most recently captured frame, or `None` if no frame yet.
    ///
    /// Marks external frame demand: repeated polls (the recording
    /// bridge, CU screenshot sequences) hold a demand-paced capture
    /// backend at full rate; a lone read after an idle stretch returns
    /// the keepalive-fresh frame (≤ ~1 s stale — the
    /// [`capture::pacing`] floor) and warms capture for the next one.
    pub async fn latest_frame(&self) -> Option<Arc<Frame>> {
        self.note_external_frame_demand();
        self.latest_frame.read().await.clone()
    }

    /// D-3c: register a federated WebRtcPeer for tile streaming so the
    /// bridge's delta/periodic-snapshot fanout includes it. Local
    /// DisplaySlot peers are not registered in D-3.
    ///
    /// No initial snapshot is sent here. The client requests its
    /// baseline with the reliable `Subscribe` control message once its
    /// `tile-control` channel opens (see [`Self::build_tile_control_handler`];
    /// `SnapshotRequest` covers recovery) — registration-time sends
    /// predate that D-4d2 protocol and encoded/shipped the same
    /// baseline a second time on every federated join.
    pub async fn register_tile_subscriber(&self, peer_id: PeerId) {
        tile_subscribers_insert(&self.tile_subscribers, &self.tile_subscriber_gauge, peer_id).await;
        if self.get_peer(peer_id).await.is_none() {
            // Raced with a fast Close: the peer left the map between
            // handle_offer returning and this registration. Drop the
            // just-inserted entry (mirrors the Close arm's unregister)
            // instead of leaving it for the reaper.
            tile_subscribers_remove(&self.tile_subscribers, &self.tile_subscriber_gauge, peer_id)
                .await;
        }
        // Registration alone does NOT engage video standby: the
        // federated offer path registers every tile-capable peer, but
        // the browser stays on the video surface until its explicit
        // tile-control `Subscribe` lands (the compositor is created on
        // the first snapshot). Standby engages there.
    }

    /// D-3c: unregister a tile subscriber. Safe to call even when the
    /// peer was never registered.
    pub async fn unregister_tile_subscriber(&self, peer_id: PeerId) {
        tile_subscribers_remove(&self.tile_subscribers, &self.tile_subscriber_gauge, peer_id).await;
        // A still-connected peer that leaves tile streaming is back on
        // the video surface: restore its video demand and wake the
        // layer-policy coordinator so paused layers resume promptly.
        if let Some(peer) = self.get_peer(peer_id).await {
            if peer.video_standby() {
                peer.set_video_standby(false);
                self.layer_policy_kick.notify_one();
            }
        }
    }

    fn build_tile_control_handler(&self, peer_id: PeerId) -> self::webrtc::TileControlHandler {
        let peers = Arc::clone(&self.peers);
        let subscribers = Arc::clone(&self.tile_subscribers);
        let subscriber_gauge = Arc::clone(&self.tile_subscriber_gauge);
        let tile_video_active = Arc::clone(&self.tile_video_active);
        let layer_policy_kick = Arc::clone(&self.layer_policy_kick);
        let latest_frame = Arc::clone(&self.latest_frame);
        let tile_epoch = Arc::clone(&self.tile_epoch);
        let tile_snapshot_id = Arc::clone(&self.tile_snapshot_id);
        let tile_replay = Arc::clone(&self.tile_replay);
        let marker_flag = Arc::clone(&self.diagnostics_visual_marker);
        let counters = Arc::clone(&self.counters);
        let session_epoch = self.session_epoch;

        Arc::new(move |msg| {
            let peers = Arc::clone(&peers);
            let subscribers = Arc::clone(&subscribers);
            let subscriber_gauge = Arc::clone(&subscriber_gauge);
            let tile_video_active = Arc::clone(&tile_video_active);
            let layer_policy_kick = Arc::clone(&layer_policy_kick);
            let latest_frame = Arc::clone(&latest_frame);
            let tile_epoch = Arc::clone(&tile_epoch);
            let tile_snapshot_id = Arc::clone(&tile_snapshot_id);
            let tile_replay = Arc::clone(&tile_replay);
            let marker_flag = Arc::clone(&marker_flag);
            let counters = Arc::clone(&counters);

            tokio::spawn(async move {
                match msg {
                    self::webrtc::TileControlMessage::Subscribe { .. } => {
                        tile_subscribers_insert(&subscribers, &subscriber_gauge, peer_id).await;
                        // The browser is now painting tiles (its
                        // compositor is created on this subscription's
                        // snapshot), so its demand on the video
                        // encoders can be released — unless the bridge
                        // is currently in video-fallback mode, where
                        // the video surface is what the peer watches.
                        // The layer-policy coordinator owns the
                        // resulting pause/resume; the kick just makes
                        // it react now instead of on its next tick.
                        if !tile_video_active.load(Ordering::Relaxed) {
                            if let Some(peer) = peers.read().await.get(&peer_id) {
                                if !peer.video_standby() {
                                    peer.set_video_standby(true);
                                    layer_policy_kick.notify_one();
                                }
                            }
                        }
                        send_latest_tile_snapshot_to_peer_id(
                            peers,
                            latest_frame,
                            tile_epoch,
                            tile_snapshot_id,
                            Arc::clone(&marker_flag),
                            Arc::clone(&counters),
                            session_epoch,
                            peer_id,
                            "subscribe",
                        )
                        .await;
                    }
                    self::webrtc::TileControlMessage::SnapshotRequest { .. } => {
                        send_latest_tile_snapshot_to_peer_id(
                            peers,
                            latest_frame,
                            tile_epoch,
                            tile_snapshot_id,
                            Arc::clone(&marker_flag),
                            Arc::clone(&counters),
                            session_epoch,
                            peer_id,
                            "snapshot-request",
                        )
                        .await;
                    }
                    self::webrtc::TileControlMessage::GapReport {
                        epoch,
                        last_seen_seq,
                        expected_seq,
                    } => {
                        let decision = {
                            let mut replay = tile_replay.write().await;
                            replay.replay_gap(epoch, last_seen_seq, expected_seq, Instant::now())
                        };
                        match decision {
                            tile::recovery::ReplayDecision::Frames(frames) => {
                                let peer = peers.read().await.get(&peer_id).cloned();
                                let Some(peer) = peer else {
                                    return;
                                };
                                for frame in frames {
                                    if let Err(e) = peer.send_tile_delta_frame(frame.bytes).await {
                                        eprintln!("[display/tile] gap replay send failed: {e}");
                                    }
                                }
                            }
                            tile::recovery::ReplayDecision::SnapshotRequired => {
                                send_latest_tile_snapshot_to_peer_id(
                                    peers,
                                    latest_frame,
                                    tile_epoch,
                                    tile_snapshot_id,
                                    Arc::clone(&marker_flag),
                                    Arc::clone(&counters),
                                    session_epoch,
                                    peer_id,
                                    "gap-recovery",
                                )
                                .await;
                            }
                            tile::recovery::ReplayDecision::NoGap => {}
                        }
                    }
                }
            });
        })
    }

    /// The latest raw frame, erroring when the session has never captured one.
    /// Raw twin of [`Self::screenshot`] for consumers that transform pixels
    /// (resize, crop, annotate) before encoding — one PNG encode instead of an
    /// encode/decode/re-encode round-trip.
    pub async fn current_frame(&self) -> Result<Arc<Frame>, CallerError> {
        self.latest_frame()
            .await
            .ok_or_else(|| CallerError::Display("no frame available for screenshot".into()))
    }

    /// Encode the latest frame as a PNG screenshot.
    ///
    /// The PNG encode of a multi-MB frame is 50-200ms of pure CPU, so
    /// it runs on the blocking pool — inline it would stall unrelated
    /// tasks on the async runtime for every CU action / dashboard /
    /// MCP screenshot.
    pub async fn screenshot(&self) -> Result<Vec<u8>, CallerError> {
        let frame = self.current_frame().await?;
        tokio::task::spawn_blocking(move || encode_frame_png(&frame))
            .await
            .map_err(|e| CallerError::Display(format!("screenshot encode task failed: {e}")))?
    }

    /// The freshest raw frame captured at or after `min_timestamp`, waiting up
    /// to `timeout` for one to arrive.
    ///
    /// The freshness contract guarantees *recency*, not change: event-driven
    /// backends (ScreenCaptureKit, DXGI, PipeWire) deliver a post-action frame
    /// only when pixels changed, while the X11 backend polls at the capture
    /// rate and re-delivers unchanged content. Both are handled: a
    /// sufficiently-new frame is returned as soon as it lands, and on timeout
    /// the most recent frame seen is returned instead — content-accurate on
    /// the event-driven backends when nothing changed. Errors only when the
    /// session has never captured a frame.
    pub async fn fresh_frame(
        &self,
        min_timestamp: Instant,
        timeout: Duration,
    ) -> Result<Arc<Frame>, CallerError> {
        // Subscribe before checking latest_frame so a frame landing between
        // the check and the subscription is not missed.
        let mut frames = self.subscribe_frames();

        let newest = self.latest_frame().await;
        if let Some(ref frame) = newest {
            if frame.timestamp >= min_timestamp {
                return Ok(Arc::clone(frame));
            }
        }

        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        let mut newest = newest;
        loop {
            tokio::select! {
                recv = frames.recv() => match recv {
                    Ok(frame) => {
                        if frame.timestamp >= min_timestamp {
                            return Ok(frame);
                        }
                        newest = Some(frame);
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = &mut deadline => break,
            }
        }

        // Timed out (or the capture stream ended): fall back to the freshest
        // frame seen.
        match self.latest_frame().await {
            Some(frame) => Some(frame),
            None => newest,
        }
        .ok_or_else(|| CallerError::Display("no frame available for screenshot".into()))
    }

    /// Encode a PNG screenshot from a frame captured at or after
    /// `min_timestamp`, waiting up to `timeout` for one to arrive (the
    /// [`Self::fresh_frame`] contract). Encode runs on the blocking
    /// pool — see [`Self::screenshot`].
    pub async fn screenshot_fresh(
        &self,
        min_timestamp: Instant,
        timeout: Duration,
    ) -> Result<Vec<u8>, CallerError> {
        let frame = self.fresh_frame(min_timestamp, timeout).await?;
        tokio::task::spawn_blocking(move || encode_frame_png(&frame))
            .await
            .map_err(|e| CallerError::Display(format!("screenshot encode task failed: {e}")))?
    }
}

/// Convert a raw captured frame to tightly-packed RGBA bytes: stride
/// padding stripped, BGRA swizzled to RGBA.
///
/// The one shared pixel converter for every screenshot/JPEG path (PNG
/// screenshots, the FrameRegistry sampler). Row-wise with indexed
/// writes into a pre-sized buffer — the previous per-site loops pushed
/// four bounds-checked bytes per pixel (~15M pushes per 1440p frame),
/// which defeated autovectorization and cost tens of milliseconds per
/// conversion on the CU screenshot path.
fn frame_to_tight_rgba(frame: &Frame) -> Vec<u8> {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let row_bytes = w * 4;
    let stride = (frame.stride as usize).max(row_bytes);

    match frame.format {
        FrameFormat::Rgba if stride == row_bytes => frame.data.clone(),
        FrameFormat::Rgba => {
            let mut tight = Vec::with_capacity(row_bytes * h);
            for row in 0..h {
                let start = row * stride;
                tight.extend_from_slice(&frame.data[start..start + row_bytes]);
            }
            tight
        }
        FrameFormat::Bgra => {
            let mut tight = vec![0u8; row_bytes * h];
            for (dst_row, src_row) in tight
                .chunks_exact_mut(row_bytes)
                .zip(frame.data.chunks(stride))
            {
                let src_row = &src_row[..row_bytes];
                for (dst, px) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                    dst[0] = px[2];
                    dst[1] = px[1];
                    dst[2] = px[0];
                    dst[3] = px[3];
                }
            }
            tight
        }
    }
}

/// Convert a raw captured frame to a tightly-packed [`image::RgbaImage`].
///
/// Strips any stride padding and swaps BGRA to RGBA. Public so screenshot
/// consumers can transform the raw pixels (resize, crop, annotate) and encode
/// PNG exactly once, instead of decoding a PNG this crate just encoded.
pub fn frame_to_rgba_image(frame: &Frame) -> Result<image::RgbaImage, CallerError> {
    image::RgbaImage::from_raw(frame.width, frame.height, frame_to_tight_rgba(frame))
        .ok_or_else(|| CallerError::Display("failed to construct image from frame data".into()))
}

/// Encode a raw captured frame as PNG bytes.
fn encode_frame_png(frame: &Frame) -> Result<Vec<u8>, CallerError> {
    let img = frame_to_rgba_image(frame)?;
    let mut png_buf = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png_buf, image::ImageFormat::Png)
        .map_err(|e| CallerError::Display(format!("PNG encode: {e}")))?;

    Ok(png_buf.into_inner())
}

impl DisplaySession {
    /// Handle a WebRTC SDP offer from a browser peer.
    ///
    /// Per-peer codec selection via the encoder pool: each peer's
    /// codec set is negotiated from its own SDP rather than locked
    /// to a session-wide codec, so concurrent peers can use different
    /// codecs without interfering. See [`Self::handle_offer_pool_mode`]
    /// for the implementation; this method is a thin wrapper retained
    /// for the public API surface.
    ///
    /// Creates a `WebRtcPeer`, subscribes it to the pool encoder
    /// output for its negotiated codec, inserts it into the peer
    /// map (closing any displaced peer with the same id), starts
    /// clipboard monitoring, fires a peer-join keyframe + burst,
    /// and returns the SDP answer.
    #[allow(clippy::too_many_arguments)]
    /// `interactive_authorized` is the per-peer gate the data-channel input
    /// handler consults before forwarding events to [`DisplayBackend::inject_input`]
    /// and before either direction of clipboard sync. A display-view grant is
    /// intentionally insufficient for either host mutation.
    /// This display module deliberately does NOT know how authority is
    /// stored — the closure is the entire boundary. Phase 5a.1.
    ///
    /// Test harnesses that do not exercise authority pass
    /// `Arc::new(|| true)` or `Arc::new(|| false)`. The local `/ws`
    /// display-offer path builds a closure over the local holder map; the
    /// federated path builds one over its peer/session holder identity.
    pub async fn handle_offer(
        &self,
        peer_id: PeerId,
        sdp: &str,
        ice_config: &IceConfig,
        tcp_peer_registry: Option<Arc<self::webrtc::TcpPeerRegistry>>,
        tcp_advertised_addr: Option<std::net::SocketAddr>,
        ice_tx: mpsc::Sender<(PeerId, String)>,
        interactive_authorized: BrowserInputAuthorization,
        authority_handler: self::webrtc::AuthorityChannelHandler,
    ) -> Result<String, CallerError> {
        self.handle_offer_pool_mode(
            peer_id,
            sdp,
            ice_config,
            tcp_peer_registry,
            tcp_advertised_addr,
            ice_tx,
            interactive_authorized,
            authority_handler,
        )
        .await
    }

    /// The body of [`Self::handle_offer`]. Kept separate so the
    /// public method stays a thin wrapper that callers can audit at
    /// a glance; 3c.5 may inline this once the env-flag and the last
    /// stale references are gone.
    ///
    /// Pipeline:
    ///   - Codec selection is per-peer in [`webrtc::WebRtcPeer::new`],
    ///     driven by the active codec selected from the pool's initial
    ///     subscribe result. No first-peer codec lock.
    ///   - Peer-join keyframe is wired in two parts at the tail:
    ///     * [`crate::encode::pool::EncoderPool::request_keyframe_all`]
    ///       (3c.3b.4a) fires a coalesced PLI-equivalent across
    ///       every active encoder. Honored by VP8 and macOS H.264.
    ///     * Burst signal via [`Self::signal_peer_join_burst`]
    ///       (3c.3b.4b) wakes the pool-feed bridge to clock the
    ///       encoder at tick rate for ~1.5s. Required for codecs
    ///       that ignore `force_keyframe` on a long-running pipe
    ///       (Linux ffmpeg H.264) — without the burst, an idle-
    ///       desktop pool peer-join on Linux H.264 stays black for
    ///       many seconds waiting on the heartbeat-paced 1 push/sec
    ///       cadence.
    ///       The PLI-driven per-peer explicit request from inbound RTCP
    ///       lands with the simulcast work.
    ///   - No `pool_leases` tracking on `DisplaySession`:
    ///     [`webrtc::WebRtcPeer::new`] hands the lease to
    ///     the per-peer `pool_frame_intake` task, which owns it for
    ///     the peer's lifetime. [`Self::remove_peer`] calls
    ///     `peer.close()`, the shutdown token fires, and the intake
    ///     task drops the lease via `drop(current_lease.take())`
    ///     (RAII releases on-demand refcounts under the existing
    ///     generation gate).
    #[allow(clippy::too_many_arguments)]
    async fn handle_offer_pool_mode(
        &self,
        peer_id: PeerId,
        sdp: &str,
        ice_config: &IceConfig,
        tcp_peer_registry: Option<Arc<self::webrtc::TcpPeerRegistry>>,
        tcp_advertised_addr: Option<std::net::SocketAddr>,
        ice_tx: mpsc::Sender<(PeerId, String)>,
        interactive_authorized: BrowserInputAuthorization,
        authority_handler: self::webrtc::AuthorityChannelHandler,
    ) -> Result<String, CallerError> {
        if self.shutdown.is_cancelled() {
            return Err(CallerError::WebRtc(
                "display session stopped before the offer could be accepted".to_string(),
            ));
        }
        let pool = self.pool.get().ok_or_else(|| {
            CallerError::WebRtc(
                "pool-mode handle_offer: encoder pool not initialized — \
                 caller must invoke DisplaySession::start() before serving \
                 offers"
                    .to_string(),
            )
        })?;

        // Build the peer's codec preferences from its SDP offer. The
        // strict `forward::codec_preferences_from_offer` filters
        // H.264 by the exact profile / packetization / level that our
        // encoder can produce, so an incompatible H.264 variant is
        // excluded here rather than producing a black stream after the
        // driver drops mismatched frames downstream.
        let mut prefs = forward::codec_preferences_from_offer(sdp);
        if prefs.is_empty() {
            return Err(CallerError::WebRtc(format!(
                "pool-mode: peer offer has no compatible codecs (offered: {:?})",
                encode::parse_offered_codecs(sdp),
            )));
        }
        // Mark federated viewers (offer without `a=simulcast:recv`, the
        // `PeerDisplayConnection`-over-TURN signature) so the pool spawns
        // the loss-resilient quarter-resolution / capped-bitrate on-demand
        // H.264 layer instead of the full-resolution one. Local
        // `DisplaySlot` offers inject recv-simulcast (default `f`, opt-in
        // `f;h;q`) and stay non-federated. The same discriminator drives
        // the single-RID vs multi-RID answer path in `WebRtcPeer::new`.
        prefs.federated = self::webrtc::offer_is_federated(sdp);

        let (subs, lease) = pool.subscribe(&prefs).map_err(|e| {
            CallerError::WebRtc(format!(
                "pool-mode subscribe failed for peer prefs {:?}: {:?}",
                prefs.supported, e,
            ))
        })?;

        // Input flows through the session's ordered queue (F1): the
        // handler gates then pushes; the pump injects in arrival order.
        self.ensure_input_pump();
        // Session lifetime is part of interactive authority, not merely a
        // peer-map bookkeeping detail. WebRtcPeer::new starts its driver
        // before the peer can be inserted, so stop() racing construction
        // must also make every input/clipboard callback fail closed during
        // that short pre-registration window.
        let shutdown_for_interactive = self.shutdown.clone();
        let seal_state_for_interactive = Arc::clone(&self.browser_interactive_seal_state);
        let external_interactive_predicate = Arc::clone(&interactive_authorized.predicate);
        let interactive_authorized = interactive_authorized.with_predicate(Arc::new(move || {
            !shutdown_for_interactive.is_cancelled()
                && seal_state_for_interactive.load(Ordering::SeqCst) == 0
                && external_interactive_predicate()
        }));
        let peer_alive = Arc::new(AtomicBool::new(true));
        let peer_lifecycle_gate = Arc::new(std::sync::RwLock::new(true));
        let input_source = BrowserInputSource::new_with_liveness(
            &self.input_queue,
            interactive_authorized,
            Arc::clone(&peer_alive),
            Arc::clone(&peer_lifecycle_gate),
        );
        let interactive_authorization = input_source.authorization.clone();
        let input_handler = gated_input_handler(Arc::clone(&input_source));
        let shutdown_for_authority = self.shutdown.clone();
        let authority_handler: self::webrtc::AuthorityChannelHandler = Arc::new(move |message| {
            if !shutdown_for_authority.is_cancelled() {
                authority_handler(message);
            }
        });
        let authority_handler = lifecycle_gated_authority_handler(&input_source, authority_handler);

        let clipboard_monitor = Arc::clone(&self.clipboard_monitor);
        let browser_clipboard_tasks = Arc::clone(&self.browser_clipboard_tasks);
        let clipboard_authorized = interactive_authorization.clone();
        let clipboard_authorized_for_handler = interactive_authorization;
        let clipboard_handler: Arc<dyn Fn(clipboard::ClipboardContent) + Send + Sync> =
            Arc::new(move |content: clipboard::ClipboardContent| {
                let mut tasks = browser_clipboard_tasks
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                tasks.retain(|task| !task.is_finished());
                if tasks.len() >= BROWSER_CLIPBOARD_TASK_HARD_CAP {
                    eprintln!(
                        "[display/clipboard] refused browser clipboard mutation: task cap reached"
                    );
                    return;
                }
                let Ok(admitted_revision) = clipboard_authorized_for_handler.admission_revision()
                else {
                    return;
                };
                let monitor = Arc::clone(&clipboard_monitor);
                let still_authorized = clipboard_authorized_for_handler.clone();
                let task = tokio::spawn(async move {
                    // The task may sit behind unrelated runtime work after the
                    // data-channel callback returns. Re-check at the mutation
                    // boundary so revocation/teardown in that window wins.
                    if !still_authorized.remains_current(admitted_revision) {
                        return;
                    }
                    match content {
                        clipboard::ClipboardContent::Text(text) => {
                            if let Err(e) = monitor.set_text(&text).await {
                                eprintln!("[display/clipboard] set_text failed: {e}");
                            }
                        }
                        clipboard::ClipboardContent::Image { mime, data } => {
                            if let Err(e) = monitor.set_image(&mime, &data).await {
                                eprintln!("[display/clipboard] set_image failed: {e}");
                            }
                        }
                    }
                });
                tasks.push(task);
            });
        let tile_control_handler = self.build_tile_control_handler(peer_id);

        // Per-peer forwarder drops feed the session's `peer_drops`
        // counter so `DisplayMetricsSnapshot.peer_drops` reflects
        // total drops across all peers. Cheap clone (Arc).
        let drops_counter = Arc::clone(&self.counters.peer_drops);

        let (peer, answer_sdp) = self::webrtc::WebRtcPeer::new(
            peer_id,
            sdp,
            ice_config,
            tcp_peer_registry,
            tcp_advertised_addr,
            input_handler,
            Some(input_source),
            clipboard_handler,
            clipboard_authorized,
            authority_handler,
            tile_control_handler,
            ice_tx,
            Arc::clone(pool),
            subs,
            lease,
            prefs,
            drops_counter,
        )
        .await?;

        // 3c.4d: pool-feed bridge is spawned eagerly in `start()`,
        // not here. Earlier this call gated bridge spawn on prefs
        // validation + `pool.subscribe` + `WebRtcPeer::new` all
        // succeeding (3c.3b.3a finding) — but the bridge has no
        // dependency on peer presence, and gating it on first-offer
        // success added complexity for no benefit. The bridge runs
        // for the lifetime of the session.

        let peer = Arc::new(peer);
        // Same replaced-peer handling as the legacy path: close the
        // displaced peer (if any) so its driver task tears down,
        // skip the gauge bump on replacement so peer_count stays
        // accurate. See the comment block in `handle_offer` (legacy)
        // for the federation-smoke-test backstory.
        let replaced = {
            let mut guard = self.peers.write().await;
            // stop() cancels the token before taking this same write lock and
            // draining the map. Re-check while holding the lock so an offer
            // that finished construction after the drain cannot resurrect a
            // live peer on an already-stopped display session.
            if self.shutdown.is_cancelled() {
                drop(guard);
                peer.close().await;
                return Err(CallerError::WebRtc(
                    "display session stopped while the offer was being accepted".to_string(),
                ));
            }
            guard.insert(peer_id, Arc::clone(&peer))
        };
        match replaced {
            Some(old) => {
                old.close().await;
            }
            None => {
                self.counters.peer_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.spawn_peer_reaper(peer_id, &peer);

        self.ensure_clipboard_forwarding().await;

        // 3c.3b.4a: force a keyframe on every active pool encoder so
        // the new peer's first encoded frame is a decodable I-frame
        // rather than a P-frame referencing a keyframe the peer never
        // received. Coalesced per (codec, rid) — N peers joining in
        // the same beat produce one keyframe per encoder, not N
        // (mediasoup PLI-storm guard). Mirrors the legacy
        // `keyframe_tx.send(())` at the tail of `handle_offer`.
        // Placed AFTER all peer setup so the peer's pool subscription
        // is in place when the keyframe lands in the encoder broadcast.
        pool.request_keyframe_all();

        // Open the peer-join burst window on the pool-feed bridge
        // (always running since `start()`, see 3c.4d). The burst is
        // required for codecs that ignore `force_keyframe` on a
        // long-running pipe (Linux ffmpeg H.264) — without it
        // `pool.request_keyframe_all` above can't reach those
        // encoders. See [`Self::signal_peer_join_burst`].
        self.signal_peer_join_burst().await;

        Ok(answer_sdp)
    }

    /// Open the peer-join burst window on the pool-feed bridge.
    ///
    /// Required for codecs that ignore `force_keyframe` on a
    /// long-running pipe (Linux ffmpeg H.264) — `request_keyframe_all`
    /// alone won't reach those encoders, so the burst clocks the
    /// encoder at tick rate so its `-g 30` natural cadence emits a
    /// keyframe inside the window.
    ///
    /// Since 3c.4d's eager bridge spawn from `start()`, the pool-feed
    /// keyframe channel is installed unconditionally for the lifetime
    /// of a started session — the `if let Some` is defense-in-depth
    /// for a session whose `start()` hasn't run yet.
    async fn signal_peer_join_burst(&self) {
        // Mirror the burst deadline for the capture demand probe: the
        // burst must count as capture demand (a joining peer's first
        // frames need capturing at full rate even before the layer
        // policy's resume lands), and the probe runs on the capture
        // thread where the bridge task's local window is unreachable.
        stamp_capture_burst(&self.capture_burst_until_ms, self.session_epoch);
        if let Some(tx) = self.pool_feed_keyframe_tx.lock().await.as_ref() {
            let _ = tx.send(());
        }
    }

    /// Milliseconds since `session_epoch` — the time base the capture
    /// demand deadlines use (an `Instant` cannot live in an atomic).
    fn session_ms_now(&self) -> u64 {
        Instant::now()
            .saturating_duration_since(self.session_epoch)
            .as_millis() as u64
    }

    /// Record that an external consumer just pulled (or is about to act
    /// on) frame content, holding capture at full rate for
    /// [`EXTERNAL_FRAME_DEMAND_WINDOW`]. See the
    /// `external_frame_demand_until_ms` field docs for which callers
    /// mark and which deliberately do not.
    fn note_external_frame_demand(&self) {
        self.external_frame_demand_until_ms.store(
            self.session_ms_now()
                .saturating_add(EXTERNAL_FRAME_DEMAND_WINDOW.as_millis() as u64),
            Ordering::Relaxed,
        );
    }

    /// Build and install the capture demand probe on the backend (see
    /// [`capture::pacing`] and [`DisplayBackend::set_capture_demand_probe`]).
    /// Called from [`Self::start`] once the pool exists. The probe ORs
    /// every demand class the session knows:
    ///
    /// 1. encoder demand — [`encode::pool::EncoderPool::has_active_consumer`]
    ///    (an unpaused always-on layer or a subscribed, unpaused
    ///    on-demand encoder);
    /// 2. an open peer-join burst window (capture must be hot before
    ///    the layer policy's resume lands);
    /// 3. tile subscribers (dirty-region streaming consumes raw frames
    ///    directly, independent of the video encoders);
    /// 4. external raw-frame broadcast subscribers — receiver count
    ///    above the session-internal baseline (CU quiesce observation,
    ///    [`Self::fresh_frame`] waiters, any caller-side
    ///    [`Self::subscribe_frames`] consumer);
    /// 5. a recent external frame read or injected input
    ///    ([`Self::note_external_frame_demand`] — the recording
    ///    bridge's `latest_frame` polling and CU screenshots).
    ///
    /// The FrameRegistry's 1 Hz sampler is deliberately NOT a demand
    /// class: the keepalive floor is 1 fps precisely so the sampler
    /// (and instant-first-paint `latest_frame` reads) stay served
    /// while nothing else consumes frames.
    fn install_capture_demand_probe(&self, pool: &Arc<encode::pool::EncoderPool>) {
        let pool = Arc::clone(pool);
        let frame_tx = self.frame_tx.clone();
        let internal_subs = Arc::clone(&self.internal_frame_subscribers);
        let tile_gauge = Arc::clone(&self.tile_subscriber_gauge);
        let burst_until = Arc::clone(&self.capture_burst_until_ms);
        let external_until = Arc::clone(&self.external_frame_demand_until_ms);
        let epoch = self.session_epoch;
        let probe: capture::pacing::CaptureDemandProbe = Arc::new(move || {
            let now_ms = Instant::now().saturating_duration_since(epoch).as_millis() as u64;
            now_ms < burst_until.load(Ordering::Relaxed)
                || tile_gauge.load(Ordering::Relaxed) > 0
                || now_ms < external_until.load(Ordering::Relaxed)
                || frame_tx.receiver_count() > internal_subs.load(Ordering::Relaxed)
                || pool.has_active_consumer()
        });
        self.backend.set_capture_demand_probe(probe);
    }

    async fn spawn_tile_stream_bridge(&self, _fps: u32) {
        if self.tile_stream_handle.lock().await.is_some() {
            return;
        }

        let mut broadcast_rx = self.frame_tx.subscribe();
        // Session-internal subscription: raise the baseline the capture
        // demand probe subtracts, so this bridge's receiver never
        // counts as external frame demand.
        self.internal_frame_subscribers
            .fetch_add(1, Ordering::Relaxed);
        let peers = Arc::clone(&self.peers);
        let subscribers = Arc::clone(&self.tile_subscribers);
        let shutdown = self.shutdown.clone();
        let tile_replay = Arc::clone(&self.tile_replay);
        let tile_epoch = Arc::clone(&self.tile_epoch);
        let tile_snapshot_id = Arc::clone(&self.tile_snapshot_id);
        let display_id = self.display_id;
        let marker_flag = Arc::clone(&self.diagnostics_visual_marker);
        let counters = Arc::clone(&self.counters);
        let session_epoch = self.session_epoch;
        let (initial_w, initial_h) = self.backend.resolution();
        let backend_kind = self.backend.kind();
        let x11_damage_hint = self.backend.x11_damage_hint();
        // Tile-standby plumbing (per-peer RTP standby under tile mode):
        // the bridge owns every standby transition, mirrors the mode
        // into `tile_video_active` for the Subscribe handler, kicks the
        // layer-policy coordinator on demand edges, and reuses the
        // peer-join keyframe + burst machinery on the
        // `fallback_to_video` edge. `start()` initializes the pool and
        // the pool-feed keyframe channel before spawning this bridge,
        // so both captures are `Some` in production; the `Option`s
        // fail soft for direct-construction tests.
        let tile_video_active = Arc::clone(&self.tile_video_active);
        let layer_policy_kick = Arc::clone(&self.layer_policy_kick);
        let capture_burst_until_ms = Arc::clone(&self.capture_burst_until_ms);
        let pool_for_fallback = self.pool.get().cloned();
        let pool_feed_kf_tx = self.pool_feed_keyframe_tx.lock().await.clone();

        let task = tokio::spawn(async move {
            let mut damage =
                make_damage_backend(initial_w, initial_h, backend_kind, x11_damage_hint.as_ref());
            // `Option` so the tracker can round-trip through the
            // spawn_blocking diff below (moved in, moved back out).
            let mut frame_diff: Option<capture::frame_diff::FrameDiffDamageTracker> = Some(
                capture::frame_diff::FrameDiffDamageTracker::new(TILE_STREAM_TILE_SIZE_PX),
            );
            let mut grid: Option<tile::grid::TileGrid> = None;
            let mut synthetic_dirty = tile::synthetic_dirty::SyntheticDirtySources::new()
                .with_marker((0, 0), visual_marker::MARKER_W as u32);
            let mut last_cursor: Option<(i32, i32)> = None;
            let mut tile_policy = tile::policy::TilePolicy::new(Instant::now());
            let mut tile_mode = tile::policy::TileMode::Tiles;
            let mut next_snapshot_at = Instant::now() + tile_snapshot_period(tile_mode);
            let mut last_delta_tick_at: Option<Instant> = None;
            // Damage collected from the cheap per-frame sources
            // (in-frame dirty rects, OS damage events) on ticks the
            // delta cadence gate skipped; flushed into the next
            // allowed tick so no damage is ever dropped by the gate.
            let mut pending_rects: Vec<capture::damage::Rect> = Vec::new();
            let mut seq: u32 = 1;

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    result = broadcast_rx.recv() => {
                        let frame = match result {
                            Ok(frame) => frame,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        };

                        let Some(next_grid) = tile_grid_for_frame(&frame) else {
                            continue;
                        };

                        let peers_now = tile_subscriber_peer_handles(&peers, &subscribers).await;
                        if peers_now.is_empty() {
                            grid = Some(next_grid);
                            tile_policy = tile::policy::TilePolicy::new(Instant::now());
                            tile_mode = tile::policy::TileMode::Tiles;
                            tile_video_active.store(false, Ordering::Relaxed);
                            next_snapshot_at = Instant::now() + tile_snapshot_period(tile_mode);
                            last_delta_tick_at = None;
                            pending_rects.clear();
                            continue;
                        }

                        let visual_marker_value =
                            current_visual_marker_value(&marker_flag, session_epoch);

                        let resized = grid != Some(next_grid);
                        if resized {
                            let epoch = tile_epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                            seq = 1;
                            grid = Some(next_grid);
                            tile_policy = tile::policy::TilePolicy::new(Instant::now());
                            let was_video = tile_mode == tile::policy::TileMode::Video;
                            tile_mode = tile::policy::TileMode::Tiles;
                            tile_video_active.store(false, Ordering::Relaxed);
                            last_delta_tick_at = None;
                            pending_rects.clear();
                            synthetic_dirty.reset_cursor();
                            last_cursor = None;
                            let resize = tile::transport::TileFrame::Resize {
                                new_epoch: epoch,
                                grid_w_tiles: next_grid.width_tiles,
                                grid_h_tiles: next_grid.height_tiles,
                                tile_size_px: next_grid.tile_size_px,
                            };
                            send_tile_control_to_peers(&peers_now, resize, "resize").await;
                            if was_video {
                                // The resize reset the server to tile
                                // mode, but browsers that took the
                                // earlier FallbackToVideo are still on
                                // the video surface — historically they
                                // stayed there (deltas applied to a
                                // hidden canvas) until the next
                                // fallback round-trip. With encoders
                                // pausing under tile standby that
                                // mismatch would freeze their visible
                                // video, so converge the surface
                                // explicitly: same epoch as the Resize,
                                // snapshot follows below.
                                let fallback = tile::transport::TileFrame::FallbackToTile {
                                    new_epoch: epoch,
                                };
                                send_tile_control_to_peers(
                                    &peers_now,
                                    fallback,
                                    "resize-to-tile",
                                )
                                .await;
                            }
                            // Every subscriber is (back) on tiles after
                            // this transition: engage standby so the
                            // video encoders stop paying for hidden
                            // surfaces. Peers already in standby are
                            // untouched.
                            for peer in &peers_now {
                                peer.set_video_standby(true);
                            }
                            layer_policy_kick.notify_one();
                            let snapshot_id = tile_snapshot_id.fetch_add(1, Ordering::Relaxed);
                            // Encode the snapshot once, fan the wire
                            // frames out refcounted — a full-screen
                            // lossless encode per peer scaled with
                            // viewer count for identical output.
                            if let Some(frames) = encode_tile_snapshot_frames(
                                Arc::clone(&frame),
                                epoch,
                                snapshot_id,
                                visual_marker_value,
                                &counters,
                            )
                            .await
                            {
                                for peer in &peers_now {
                                    send_tile_snapshot_frames_to_peer(peer, &frames, snapshot_id);
                                }
                            }
                            next_snapshot_at = Instant::now() + tile_snapshot_period(tile_mode);
                            continue;
                        }

                        if Instant::now() >= next_snapshot_at {
                            let epoch = tile_epoch.load(Ordering::Relaxed);
                            let snapshot_id = tile_snapshot_id.fetch_add(1, Ordering::Relaxed);
                            if let Some(frames) = encode_tile_snapshot_frames(
                                Arc::clone(&frame),
                                epoch,
                                snapshot_id,
                                visual_marker_value,
                                &counters,
                            )
                            .await
                            {
                                for peer in &peers_now {
                                    send_tile_snapshot_frames_to_peer(peer, &frames, snapshot_id);
                                }
                            }
                            next_snapshot_at = Instant::now() + tile_snapshot_period(tile_mode);
                            continue;
                        }

                        // Collect the cheap damage sources on every
                        // captured frame so nothing is lost across
                        // delta-cadence skips: in-frame dirty rects are
                        // per-frame data, and polling the OS damage
                        // backend clears its server-side accumulation.
                        // Skipped ticks accumulate into `pending_rects`;
                        // the next allowed tick flushes the union.
                        // (Before this accumulator the cadence gate sat
                        // *after* the damage poll and discarded its
                        // rects on skipped ticks — a change landing on
                        // a skipped frame stayed stale until the 30s
                        // snapshot.)
                        let uses_frame_diff = frame.dirty_rects.is_none()
                            && matches!(
                                damage.capability(),
                                capture::damage::DamageCapability::FrameDiff
                                    | capture::damage::DamageCapability::None
                            );
                        if let Some(rects) = frame.dirty_rects.clone() {
                            pending_rects.extend(rects);
                        } else if !uses_frame_diff {
                            match damage.poll_damage() {
                                Ok(rects) => pending_rects.extend(rects),
                                Err(e) => {
                                    eprintln!(
                                        "[display/tile] display {display_id} damage poll failed: {e}"
                                    );
                                }
                            }
                        }

                        // Delta cadence gate — ahead of the frame-diff
                        // fallback and the per-tick policy work, so both
                        // run at the delta cadence (≤15fps), not at
                        // capture rate. The clock advances on every
                        // allowed tick (idle ones included): the gate
                        // bounds the whole diff+encode pipeline, and
                        // deltas can only be emitted on allowed ticks,
                        // so the wire cadence cap is unchanged.
                        let now = Instant::now();
                        if !should_emit_tile_delta(
                            now,
                            last_delta_tick_at,
                            tile_delta_min_interval(),
                        ) {
                            if tile_mode == tile::policy::TileMode::Tiles
                                && !pending_rects.is_empty()
                            {
                                counters.record_tile_delta_cadence_skip();
                            }
                            continue;
                        }
                        last_delta_tick_at = Some(now);

                        let mut rects = resolve_tile_tick_damage(
                            &frame,
                            std::mem::take(&mut pending_rects),
                            uses_frame_diff,
                            &mut frame_diff,
                            display_id,
                            "[display/tile]",
                        )
                        .await;

                        let policy_dirty = next_grid.dirty_tiles(&rects);
                        let dirty_fraction = next_grid.dirty_fraction(policy_dirty.len());
                        let next_mode = tile_policy.evaluate(dirty_fraction, Instant::now());
                        if next_mode != tile_mode {
                            let epoch = tile_epoch.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
                            seq = 1;
                            tile_mode = next_mode;
                            last_delta_tick_at = None;
                            next_snapshot_at = Instant::now() + tile_snapshot_period(tile_mode);
                            match tile_mode {
                                tile::policy::TileMode::Video => {
                                    eprintln!(
                                        "[display/tile] display {display_id} fallback_to_video \
                                         dirty_fraction={dirty_fraction:.3}"
                                    );
                                    // Re-acquire video demand BEFORE the
                                    // browsers are told to switch
                                    // surfaces: clear standby, kick the
                                    // coordinator for an immediate
                                    // resume (whose paused→active edge
                                    // forces a keyframe), and reuse the
                                    // peer-join keyframe + burst
                                    // machinery so the pool-feed bridge
                                    // clocks the encoders through the
                                    // transition — the fallback SLA is
                                    // a prompt first paint, and this is
                                    // the same recipe a joining peer
                                    // already relies on.
                                    tile_video_active.store(true, Ordering::Relaxed);
                                    for peer in &peers_now {
                                        peer.set_video_standby(false);
                                    }
                                    layer_policy_kick.notify_one();
                                    if let Some(pool) = pool_for_fallback.as_ref() {
                                        pool.request_keyframe_all();
                                    }
                                    stamp_capture_burst(
                                        &capture_burst_until_ms,
                                        session_epoch,
                                    );
                                    if let Some(tx) = pool_feed_kf_tx.as_ref() {
                                        let _ = tx.send(());
                                    }
                                    let fallback = tile::transport::TileFrame::FallbackToVideo {
                                        new_epoch: epoch,
                                    };
                                    send_tile_control_to_peers(
                                        &peers_now,
                                        fallback,
                                        "fallback-to-video",
                                    ).await;
                                }
                                tile::policy::TileMode::Tiles => {
                                    eprintln!(
                                        "[display/tile] display {display_id} fallback_to_tile \
                                         dirty_fraction={dirty_fraction:.3}"
                                    );
                                    tile_video_active.store(false, Ordering::Relaxed);
                                    let fallback = tile::transport::TileFrame::FallbackToTile {
                                        new_epoch: epoch,
                                    };
                                    send_tile_control_to_peers(
                                        &peers_now,
                                        fallback,
                                        "fallback-to-tile",
                                    ).await;
                                    let snapshot_id =
                                        tile_snapshot_id.fetch_add(1, Ordering::Relaxed);
                                    if let Some(frames) = encode_tile_snapshot_frames(
                                        Arc::clone(&frame),
                                        epoch,
                                        snapshot_id,
                                        visual_marker_value,
                                        &counters,
                                    )
                                    .await
                                    {
                                        for peer in &peers_now {
                                            send_tile_snapshot_frames_to_peer(
                                                peer,
                                                &frames,
                                                snapshot_id,
                                            );
                                        }
                                    }
                                    // Back on tiles with the baseline
                                    // snapshot queued on the reliable
                                    // channel: release the subscribers'
                                    // video demand again.
                                    for peer in &peers_now {
                                        peer.set_video_standby(true);
                                    }
                                    layer_policy_kick.notify_one();
                                }
                            }
                            continue;
                        }

                        if tile_mode == tile::policy::TileMode::Video {
                            continue;
                        }

                        // Cursor: sampled at the delta cadence. This
                        // deliberately HALVES the cursor rate relative
                        // to the pre-gate-first pipeline, where the
                        // poll and the CursorState control frame ran
                        // at capture rate (~30fps) ahead of the old
                        // gate. ≤15fps matches the cadence tile paints
                        // actually happen at, and on X11 it halves the
                        // synchronous QueryPointer round-trips this
                        // sample costs (and stops them entirely in
                        // video mode, where no CursorState is sent).
                        let cursor_pos = damage.cursor_position();
                        let cursor_changed = cursor_pos.is_some() && cursor_pos != last_cursor;
                        if cursor_changed {
                            last_cursor = cursor_pos;
                        }

                        synthetic_dirty.set_marker_enabled(visual_marker_value.is_some());
                        rects.extend(
                            synthetic_dirty.collect(cursor_pos, visual_marker_value.is_some()),
                        );

                        if cursor_changed {
                            if let Some((x_px, y_px)) = cursor_pos {
                                let cursor = tile::transport::TileFrame::CursorState {
                                    epoch: tile_epoch.load(Ordering::Relaxed),
                                    seq,
                                    x_px,
                                    y_px,
                                    visible: true,
                                };
                                match tile::transport::encode_frame(&cursor) {
                                    Ok(bytes) => {
                                        let bytes = bytes::Bytes::from(bytes);
                                        let peers_now =
                                            tile_subscriber_peer_handles(&peers, &subscribers).await;
                                        for peer in peers_now {
                                            if let Err(e) =
                                                peer.send_tile_control_frame(bytes.clone()).await
                                            {
                                                eprintln!("[display/tile] cursor send failed: {e}");
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        eprintln!("[display/tile] cursor encode failed: {e}");
                                    }
                                }
                            }
                        }

                        if rects.is_empty() {
                            continue;
                        }

                        let dirty: Vec<_> = next_grid.dirty_tiles(&rects).into_iter().collect();
                        if dirty.is_empty() {
                            continue;
                        }
                        counters.record_tile_damage_sample(
                            rects.len(),
                            dirty.len(),
                            next_grid.dirty_fraction(dirty.len()),
                        );

                        let epoch = tile_epoch.load(Ordering::Relaxed);
                        let encode_result = tokio::task::spawn_blocking({
                            let frame = Arc::clone(&frame);
                            move || encode_tile_records(&frame, dirty, visual_marker_value)
                        }).await;

                        let Ok(Ok(records)) = encode_result else {
                            eprintln!("[display/tile] update tile encode failed");
                            continue;
                        };
                        let record_count = records.len();

                        let frames = match tile::transport::pack_tile_updates(epoch, seq, records) {
                            Ok(frames) => frames,
                            Err(e) => {
                                eprintln!("[display/tile] update pack failed: {e}");
                                continue;
                            }
                        };
                        seq = seq.wrapping_add(frames.len() as u32);

                        let mut encoded = Vec::with_capacity(frames.len());
                        let frame_count = frames.len();
                        let mut byte_count = 0usize;
                        for frame in frames {
                            let frame_seq = match &frame {
                                tile::transport::TileFrame::TileUpdate { seq, .. } => *seq,
                                _ => continue,
                            };
                            match tile::transport::encode_frame(&frame) {
                                Ok(bytes) => {
                                    byte_count = byte_count.saturating_add(bytes.len());
                                    encoded.push((frame_seq, bytes::Bytes::from(bytes)));
                                }
                                Err(e) => eprintln!("[display/tile] update wire encode failed: {e}"),
                            }
                        }
                        counters.record_tile_delta_source(record_count, frame_count, byte_count);
                        {
                            let mut replay = tile_replay.write().await;
                            let now = Instant::now();
                            for (frame_seq, bytes) in &encoded {
                                replay.push(epoch, *frame_seq, bytes.clone(), now);
                            }
                        }

                        let peers_now = tile_subscriber_peer_handles(&peers, &subscribers).await;
                        for peer in peers_now {
                            for (_, bytes) in &encoded {
                                if let Err(e) = peer.send_tile_delta_frame(bytes.clone()).await {
                                    eprintln!("[display/tile] delta send failed: {e}");
                                }
                            }
                        }
                    }
                }
            }
        });

        *self.tile_stream_handle.lock().await = Some(task);
    }

    /// Spawn the pool-feed bridge — the BGRA→I420 conversion task that
    /// pumps the encoder pool. Called eagerly from [`Self::start`]
    /// after the pool is initialized so the bridge runs unconditionally
    /// for the lifetime of the session, even before any peer connects.
    ///
    /// **Why eager (3c.4d):** the bridge used to spawn lazily on the
    /// first offer (`ensure_pool_feed_bridge_started`, idempotent), but
    /// nothing about the bridge actually depends on a peer being
    /// present — it just feeds the pool. Lazy spawn coupled the bridge
    /// lifecycle to `handle_offer_pool_mode`, requiring an
    /// idempotency check, a `pool.get()` defensive read, and reaching
    /// into `Mutex<Option<_>>` storage for `fps` and `events` that
    /// `start` had set moments earlier. Eager spawn from `start`
    /// removes all of that machinery and gives the bridge the same
    /// lifetime as the capture loop.
    ///
    /// **Why the bridge exists** (unchanged from earlier rationale):
    /// pool-mode peers subscribe to the encoder broadcast directly;
    /// without something pumping I420 frames into the pool the
    /// encoders sit idle and peers see a black stream (3c.3b.3
    /// high-priority finding).
    ///
    /// **Tick + heartbeat pattern.** The bridge caches the latest I420
    /// buffer and forwards it on every tick when the buffer changed OR
    /// the idle heartbeat is due. Required because a damage-driven
    /// capture backend (Wayland especially) emits nothing while the
    /// desktop is idle — a peer joining mid-idle would see black
    /// until the next desktop damage event without it. The heartbeat
    /// re-pushes the latest frame once per second so the encoder's
    /// GOP cadence keeps producing decodable references.
    ///
    /// **Demand gate (F2, 2026-07-13 display review).** BGRA→I420
    /// conversion only runs while the pool has an **active consumer**
    /// ([`EncoderPool::has_active_consumer`](crate::encode::pool::EncoderPool::has_active_consumer):
    /// an unpaused always-on layer or a subscribed on-demand encoder)
    /// or a peer-join burst window is open. With zero viewers the
    /// presence policy pauses every layer, and the bridge then reduces
    /// to an `Arc` stash per captured frame — an agent-only session no
    /// longer pays full-resolution conversion at capture rate for a
    /// stream nobody decodes. The newest unconverted frame is retained
    /// (`pending_bgra`), so the first tick after a viewer joins
    /// converts on demand and forwards immediately; heartbeat and
    /// burst behavior above are unchanged whenever demand exists.
    ///
    /// **Peer-join burst channel.** The bridge listens on
    /// `pool_feed_keyframe_tx` and opens a 1.5s burst window when
    /// signaled. Required because `force_keyframe` on a long-running
    /// ffmpeg-pipe encoder (Linux H.264) is a no-op, so
    /// [`EncoderPool::request_keyframe_all`](crate::encode::pool::EncoderPool::request_keyframe_all)
    /// alone can't reach those encoders — the burst clocks the
    /// encoder at tick rate so its `-g 30` natural cadence lands a
    /// keyframe inside the window.
    ///
    /// **`DisplayEvent::Resize` emission.** The bridge emits the
    /// resize event when the capture backend hands over a frame at a
    /// new resolution. Required so presence / MCP / outbound
    /// listeners learn about display size changes (no other code path
    /// emits these in pool-only sessions).
    ///
    /// **Single-spawn contract.** `start` is the sole caller; this
    /// function does not check whether the bridge is already running.
    /// Calling it twice would spawn duplicate bridges — both feeding
    /// the same pool, both pushing identical I420 frames every tick.
    /// `start` runs at most once per session, so the contract holds
    /// by construction.
    async fn spawn_pool_feed_bridge(
        &self,
        pool: Arc<encode::pool::EncoderPool>,
        fps: u32,
        events: Option<DisplayEventSender>,
    ) {
        let mut broadcast_rx = self.frame_tx.subscribe();
        // Session-internal subscription: raise the baseline the capture
        // demand probe subtracts, so this bridge's receiver never
        // counts as external frame demand.
        self.internal_frame_subscribers
            .fetch_add(1, Ordering::Relaxed);
        let (initial_w, initial_h) = self.backend.resolution();
        let shutdown = self.shutdown.clone();
        let display_id = self.display_id;
        // Phase 0 visual-freshness diagnostic plumbing. Cloned out of
        // self here so the spawned async block (and its inner
        // spawn_blocking closures) can read the flag without
        // re-borrowing self after move. The flag is checked once per
        // converted frame; when off, the cost is a single Relaxed
        // atomic load. When on, the marker stamp adds ~512 byte writes
        // into the Y plane (32 tiles × 16 px wide), dominated by the
        // existing Y-plane construction cost from `bgra_to_i420`.
        let marker_flag = Arc::clone(&self.diagnostics_visual_marker);
        let session_epoch = self.session_epoch;
        let frame_interval =
            std::time::Duration::from_millis(if fps > 0 { 1000 / fps as u64 } else { 33 });
        // Snapshot the most recent BGRA the capture has already
        // produced so the bridge can seed its `latest_i420` cache
        // before entering the select loop. Without this, a pool
        // peer arriving AFTER the capture has produced one frame
        // and gone idle (typical Wayland damage-driven behavior:
        // initial rendering then no events) leaves the bridge with
        // `latest_i420 = None` and the heartbeat has nothing to
        // re-push — the encoder starves until the next desktop
        // damage. The 3c.3b.3c heartbeat test pushed BGRA AFTER
        // bridge spawn, which doesn't exercise this idle-on-arrival
        // path. Cloning the Arc<RwLock> outside the spawned task
        // so the closure owns its handle.
        let latest_frame = Arc::clone(&self.latest_frame);
        // 3c.3b.4b: peer-join keyframe burst channel. `handle_offer_pool_mode`
        // sends `()` after every successful peer attach; the bridge opens a
        // ~1.5s burst window during which every tick forwards latest_i420
        // regardless of dirty state. Required for codecs that ignore
        // `force_keyframe` on a long-running pipe (Linux ffmpeg H.264) —
        // pool.request_keyframe_all alone won't reach those encoders, and
        // the heartbeat-only path (1 push/sec) means an idle-desktop
        // peer-join can wait many seconds for a natural GOP boundary.
        let (kf_tx, mut kf_rx) = mpsc::unbounded_channel::<()>();
        *self.pool_feed_keyframe_tx.lock().await = Some(kf_tx);
        // Conversion-count telemetry for the idle gate (F2, 2026-07-13
        // display review): lets tests (and operators) observe that no
        // BGRA→I420 work happens while the pool has no active consumer.
        let counters = Arc::clone(&self.counters);
        let task = tokio::spawn(async move {
            // Heartbeat cadence. 1 second strikes the balance
            // between "encoder stays healthy on idle" and "encoder
            // doesn't burn CPU on identical-frame re-encodes."
            // Smaller would re-encode more often; larger would let
            // GOP boundaries drift past a peer-join window on
            // truly static desktops.
            const IDLE_HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(1);
            // Peer-join burst window. Sized to comfortably exceed
            // one Linux ffmpeg H.264 GOP at 30fps (`-g 30` → ~1s) so
            // the natural keyframe lands inside the window even
            // though `force_keyframe` is ignored on the rawvideo pipe.
            const PEER_JOIN_BURST: std::time::Duration = std::time::Duration::from_millis(1500);

            let mut enc_w = initial_w & !1;
            let mut enc_h = initial_h & !1;
            // `Arc` so `tick.tick()` re-pushes can clone cheaply
            // instead of the `Vec<u8>` clone the simpler
            // pre-3c.3b.3b-followup version did.
            let mut latest_i420: Option<(Arc<Vec<u8>>, Instant)> = None;
            // F2 (2026-07-13 display review): the newest BGRA that has
            // NOT been converted yet. Frames land here on arrival (a
            // cheap `Arc` stash, latest-wins) and are converted in the
            // tick arm ONLY when the pool has an active consumer (an
            // unpaused always-on layer, a subscribed on-demand encoder,
            // or an open peer-join burst window). An agent-only session
            // whose layers the presence policy paused therefore pays
            // zero conversion cost at capture rate, while the retained
            // frame still seeds the first post-join push immediately.
            let mut pending_bgra: Option<(Arc<Frame>, Instant)> = None;
            // `generation` bumps on every replacement; `last_sent_gen`
            // is what we last forwarded. Mismatch = "buffer changed
            // since last send" (i.e. real damage on a damage-driven
            // backend, or any frame on a poll backend).
            let mut generation: u64 = 0;
            let mut last_sent_gen: Option<u64> = None;
            let mut last_send_at = Instant::now();
            // Retired `latest_i420` buffers awaiting their broadcast
            // refcount to drain. The pool's I420 broadcast ring holds
            // the last I420_BROADCAST_CAPACITY (4) sent frames, so an
            // entry becomes reclaimable (`Arc::try_unwrap`) once ~4
            // newer frames have shipped; one extra slot of headroom
            // keeps the steady state allocation-free.
            const I420_RECYCLE_DEPTH: usize = 5;
            let mut i420_recycle: std::collections::VecDeque<Arc<Vec<u8>>> =
                std::collections::VecDeque::with_capacity(I420_RECYCLE_DEPTH + 1);
            // 3c.3b.4b: peer-join burst window. `None` outside a
            // burst; `Some(deadline)` while clocking the encoder
            // through to a natural keyframe regardless of dirty
            // state. Opened by `kf_rx.recv()` (signaled by
            // `handle_offer_pool_mode`'s tail), expires after
            // `PEER_JOIN_BURST` past the deadline.
            let mut burst_until: Option<Instant> = None;

            // 3c.3b.3c-followup seed: stash the most recent BGRA the
            // capture has already produced (if any) so the first
            // demand-tick has something to convert and push even if no
            // new BGRA arrives before the heartbeat. Closes the "first
            // pool peer arrives after the capture went idle"
            // black-screen path. Since the F2 idle gate, the seed does
            // NOT convert eagerly — the first tick with an active pool
            // consumer converts it (`pending` → `changed` → forwarded
            // immediately, not waiting for IDLE_HEARTBEAT).
            //
            // enc_w/enc_h are also seeded from the snapshotted
            // frame's actual dimensions. Without that, the first
            // BGRA arriving on the broadcast at a different size
            // than `backend.resolution()` would emit a spurious
            // resize event ("64x64 -> actual" when the frame was
            // never at 64x64 to begin with).
            if let Some(frame) = latest_frame.read().await.clone() {
                let frame_w = frame.width & !1;
                let frame_h = frame.height & !1;
                if frame_w > 0 && frame_h > 0 {
                    enc_w = frame_w;
                    enc_h = frame_h;
                    // 3c.3b.3e: if the snapshotted frame's dims differ
                    // from the pool's (display resized between pool
                    // construction at `backend.resolution()` and the
                    // first pool offer, or `backend.resolution()`
                    // returned pre-resize dims), reshape the pool
                    // BEFORE the first tick pushes the seeded I420 at
                    // these dims. Without this, the pool's encoders
                    // stay configured at the original dimensions while
                    // receiving new-dim I420 — silent black-screen
                    // class. Mirrors the in-loop resize branch below
                    // (on_resize + DisplayResize event in one beat),
                    // emitting via `events` so presence / MCP /
                    // outbound listeners learn about the seed-time
                    // dimension change.
                    if (frame_w, frame_h) != pool.dimensions() {
                        eprintln!(
                            "[display/pool-feed] display {} seed \
                             resolution {:?} -> {}x{}",
                            display_id,
                            pool.dimensions(),
                            frame_w,
                            frame_h,
                        );
                        pool.on_resize(frame_w, frame_h);
                        if let Some(ref events) = events {
                            let _ = events.send(DisplayEvent::Resize {
                                display_id,
                                width: frame_w,
                                height: frame_h,
                            });
                        }
                    }
                    pending_bgra = Some((frame, Instant::now()));
                }
            }

            let mut tick = tokio::time::interval(frame_interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    maybe_kf = kf_rx.recv() => {
                        // `Some(())` = peer-join signal. `None` =
                        // sender dropped (DisplaySession dropped); the
                        // shutdown.cancelled() arm will fire on the
                        // next select pass and break the loop. Either
                        // way, opening (or refreshing) the burst
                        // window is the right action only on Some.
                        if maybe_kf.is_some() {
                            burst_until =
                                Some(Instant::now() + PEER_JOIN_BURST);
                        }
                    }
                    result = broadcast_rx.recv() => {
                        let frame = match result {
                            Ok(f) => f,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        };

                        let frame_w = frame.width & !1;
                        let frame_h = frame.height & !1;
                        if frame_w == 0 || frame_h == 0 {
                            continue;
                        }

                        // Resize handling. The bridge owns BOTH
                        // `pool.on_resize` AND the
                        // `DisplayEvent::Resize` emission. Without
                        // the event emit here, presence / MCP /
                        // outbound listeners wouldn't learn about
                        // display size changes (the bridge is the
                        // sole feed since 3c.4b).
                        if frame_w != enc_w || frame_h != enc_h {
                            eprintln!(
                                "[display/pool-feed] display {} resolution \
                                 {}x{} -> {}x{}",
                                display_id, enc_w, enc_h, frame_w, frame_h,
                            );
                            pool.on_resize(frame_w, frame_h);
                            if let Some(ref events) = events {
                                let _ = events.send(DisplayEvent::Resize {
                                    display_id,
                                    width: frame_w,
                                    height: frame_h,
                                });
                            }
                            enc_w = frame_w;
                            enc_h = frame_h;
                            // Drop stale buffers: they're at the old
                            // dimensions; pool's encoders have already
                            // been respawned by `pool.on_resize` and
                            // would either reject or mis-encode an
                            // old-dim frame. (`pending_bgra` is about
                            // to be replaced by this frame anyway.)
                            latest_i420 = None;
                            last_sent_gen = None;
                            // Old-dimension buffers would be resized on
                            // reuse anyway; drop them rather than hold
                            // multi-MB stale allocations across what may
                            // be a downsize.
                            i420_recycle.clear();
                        }

                        // F2 idle gate: do NOT convert here. Stash the
                        // frame (cheap Arc clone, latest-wins) and let
                        // the tick arm convert it if — and only if —
                        // the pool has an active consumer then. This
                        // is what makes a zero-viewer session's
                        // conversion cost zero at capture rate, and it
                        // also naturally caps conversion at tick rate
                        // when a backend captures faster than the
                        // bridge forwards.
                        pending_bgra = Some((frame, Instant::now()));
                    }
                    _ = tick.tick() => {
                        // F2 demand gate: everything downstream of this
                        // point exists to feed encoders. When the pool
                        // has no active consumer — every always-on
                        // layer paused by the presence policy and no
                        // subscribed on-demand encoder — and no
                        // peer-join burst is open, skip the tick
                        // entirely: no conversion, no push. The stashed
                        // `pending_bgra` (and `latest_frame` upstream)
                        // keeps the newest content ready, so the first
                        // tick after demand returns converts on the
                        // spot and forwards immediately. The burst
                        // window counts as demand on its own because
                        // the peer-join signal can beat the layer
                        // coordinator's resume vote by up to one poll
                        // interval — the burst pushes keep the encoder
                        // clocked through that gap exactly as before.
                        let in_burst = burst_until
                            .is_some_and(|u| Instant::now() < u);
                        if !in_burst && !pool.has_active_consumer() {
                            continue;
                        }

                        // Convert the newest stashed BGRA, if any.
                        // Same normalized-dims rationale as always:
                        // pass even dims so I420 dims match what
                        // `downscale_i420` and the pool's encoders
                        // expect (odd raw dims would produce odd-dim
                        // I420 from `bgra_to_i420`'s ceil-chroma
                        // sizing; cropping the rightmost column /
                        // bottom row is invisible at display).
                        if let Some((frame, arrived)) = pending_bgra.take() {
                            let frame_w = frame.width & !1;
                            let frame_h = frame.height & !1;
                            // Reclaim the oldest retired buffer whose
                            // broadcast refcount has drained; fall back
                            // to a fresh allocation when every retiree
                            // is still referenced.
                            let mut reuse = Vec::new();
                            for _ in 0..i420_recycle.len() {
                                let candidate = i420_recycle
                                    .pop_front()
                                    .expect("iteration bounded by queue length");
                                match Arc::try_unwrap(candidate) {
                                    Ok(buf) => {
                                        reuse = buf;
                                        break;
                                    }
                                    Err(still_shared) => i420_recycle.push_back(still_shared),
                                }
                            }
                            let i420_result = tokio::task::spawn_blocking(
                                move || convert_for_pool_feed(
                                    &frame.data,
                                    frame_w,
                                    frame_h,
                                    frame.stride,
                                    reuse,
                                )
                            )
                            .await;
                            if let Ok(i420) = i420_result {
                                counters
                                    .pool_feed_conversions
                                    .fetch_add(1, Ordering::Relaxed);
                                generation = generation.wrapping_add(1);
                                if let Some((old, _)) =
                                    latest_i420.replace((Arc::new(i420), arrived))
                                {
                                    i420_recycle.push_back(old);
                                    while i420_recycle.len() > I420_RECYCLE_DEPTH {
                                        i420_recycle.pop_front();
                                    }
                                }
                            }
                        }

                        // Forward latest_i420 if anything's worth
                        // forwarding. "Worth forwarding" = a fresher
                        // buffer than last sent, OR the heartbeat is
                        // due (kicks the encoder so a peer joining a
                        // damage-idle desktop sees output within ~one
                        // GOP rather than waiting for the next desktop
                        // event), OR a peer-join burst is active (3c.3b.4b
                        // — clocks the encoder at tick rate so codecs
                        // that ignore `force_keyframe` on a long-running
                        // pipe (Linux ffmpeg H.264) hit a natural
                        // keyframe inside the burst window rather than
                        // waiting many seconds on heartbeat-only).
                        let Some((ref i420, arrived)) = latest_i420 else {
                            continue;
                        };

                        let changed = last_sent_gen != Some(generation);
                        let heartbeat_due =
                            last_send_at.elapsed() >= IDLE_HEARTBEAT;
                        let Some(push_reason) =
                            pool_feed_push_reason(changed, heartbeat_due, in_burst)
                        else {
                            continue;
                        };

                        let visual_marker_value =
                            if marker_flag.load(Ordering::Relaxed) {
                                // Lower 32 bits of millis since session start.
                                // Wrap horizon is ~49.7 days — irrelevant for
                                // any realistic smoke run; the browser sampler
                                // treats it as a monotonic per-frame token, not
                                // a wall-clock value.
                                Some(
                                    Instant::now()
                                        .saturating_duration_since(session_epoch)
                                        .as_millis()
                                        as u32,
                                )
                            } else {
                                None
                            };
                        // Marker stamping happens here, once per push,
                        // into a per-push copy: the cached buffer stays
                        // unstamped (it is Arc-shared with in-flight
                        // encoders and future re-pushes), and stamping
                        // at push time keeps the heartbeat property —
                        // every re-push of a static desktop carries a
                        // fresh marker value. One copy per *push*
                        // replaces the old one copy per *source-dim
                        // encoder per frame* (workers now only re-stamp
                        // after downscale, where they already own a
                        // buffer). Marker off (the default): no copy.
                        let push_buf = match visual_marker_value {
                            Some(value) => {
                                let mut stamped = i420.as_ref().clone();
                                let y_len = enc_w as usize * enc_h as usize;
                                if let Some(y) = stamped.get_mut(0..y_len) {
                                    visual_marker::stamp_y_plane(
                                        y,
                                        enc_w as usize,
                                        enc_h as usize,
                                        value,
                                    );
                                }
                                Arc::new(stamped)
                            }
                            None => Arc::clone(i420),
                        };
                        pool.push_i420_frame_with_visual_marker(
                            push_buf,
                            arrived,
                            visual_marker_value,
                        );
                        match push_reason {
                            PoolFeedPushReason::Changed => &counters.pool_feed_push_changed,
                            PoolFeedPushReason::Heartbeat => &counters.pool_feed_push_heartbeat,
                            PoolFeedPushReason::Burst => &counters.pool_feed_push_burst,
                        }
                        .fetch_add(1, Ordering::Relaxed);
                        last_sent_gen = Some(generation);
                        last_send_at = Instant::now();
                    }
                }
            }
        });
        *self.pool_feed_bridge_handle.lock().await = Some(task);
    }

    /// Ensure a clipboard forwarding task is running.
    ///
    /// Starts watching the system clipboard and forwards changes to all
    /// connected peers via their clipboard data channel. The monitor's
    /// polling is gated on this session's `peer_count` gauge (the same
    /// attach/reap-maintained signal the presence policy's peers map
    /// mirrors), so a session whose viewers have all left stops paying
    /// the per-500ms clipboard subprocess tax until the next peer joins
    /// (F3, 2026-07-13 display review).
    async fn ensure_clipboard_forwarding(&self) {
        let mut handle = self.clipboard_handle.lock().await;
        if handle.is_some() {
            return; // already running
        }

        let peer_gauge = Arc::clone(&self.counters);
        let mut rx = self.clipboard_monitor.start_watching(Arc::new(move || {
            peer_gauge.peer_count.load(Ordering::Relaxed) > 0
        }));
        let peers = Arc::clone(&self.peers);
        let shutdown = self.shutdown.clone();

        *handle = Some(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    content = rx.recv() => {
                        let Some(content) = content else { break };
                        let peers_guard = peers.read().await;
                        for peer in peers_guard.values() {
                            if let Err(e) = peer.send_clipboard(&content).await {
                                eprintln!("[display/clipboard] send to peer failed: {e}");
                            }
                        }
                    }
                }
            }
        }));
    }

    /// Forward a trickle ICE candidate to a connected peer.
    ///
    /// If the peer has already been removed (its `remove_peer` raced ahead
    /// of a late-arrival trickle candidate), this returns `Ok(())` instead
    /// of an error. The candidate is dropped silently because the browser's
    /// own RTCPeerConnection has already transitioned away from this peer
    /// — the candidate has nowhere to go regardless, and raising it to an
    /// error spams the federation log with "unknown peer N" during every
    /// normal disconnect. Before this change, a browser closing a display
    /// panel would reliably emit N of these errors as its last trickled
    /// ICE candidates arrived after `remove_peer` ran.
    pub async fn add_ice_candidate(
        &self,
        peer_id: PeerId,
        candidate_json: &str,
    ) -> Result<(), CallerError> {
        let peers = self.peers.read().await;
        let Some(peer) = peers.get(&peer_id) else {
            return Ok(());
        };
        peer.add_ice_candidate(candidate_json).await
    }

    /// Remove and close a peer.
    pub async fn remove_peer(&self, peer_id: PeerId) {
        self.unregister_tile_subscriber(peer_id).await;
        if let Some(peer) = self.peers.write().await.remove(&peer_id) {
            self.counters.peer_count.fetch_sub(1, Ordering::Relaxed);
            peer.close().await;
        }
    }

    /// Deregister the peer from the session maps when its driver tears down or
    /// the owning display session begins stopping.
    /// Explicit gateway-WS, dashboard-control, and federated teardown paths
    /// call `remove_peer`; this reaper is the independent backstop for a peer
    /// whose driver or ICE transport closes first. Without it, `peer_count`
    /// and the presence policy's peer map can stay stale, so the layer-pause
    /// idle policy never engages (observed live: `peers=1` forever on a cloud
    /// box after its only viewer left). Identity-guarded (`Arc::ptr_eq`) so a
    /// replaced peer's reaper cannot remove its successor under the same id,
    /// and idempotent alongside `remove_peer`.
    fn spawn_peer_reaper(&self, peer_id: PeerId, peer: &Arc<self::webrtc::WebRtcPeer>) {
        let peers = Arc::clone(&self.peers);
        let tile_subscribers = Arc::clone(&self.tile_subscribers);
        let tile_gauge = Arc::clone(&self.tile_subscriber_gauge);
        let counters = Arc::clone(&self.counters);
        let peer = Arc::clone(peer);
        let closed = peer.closed();
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = closed => {}
                _ = shutdown.cancelled() => peer.close().await,
            }
            let _ = reap_peer_registration(
                &peers,
                &tile_subscribers,
                &tile_gauge,
                &counters,
                peer_id,
                &peer,
            )
            .await;
        });
    }

    /// F-1.3b3: fetch a clone of the per-peer
    /// [`self::webrtc::WebRtcPeer`] handle for gateway-side wiring
    /// after [`Self::handle_offer`]. Returns `None` if the peer has
    /// been removed since the offer was processed (e.g., a fast
    /// `WebRtcSignal::Close` raced the post-offer registration).
    ///
    /// Used by the federated authority subscriber registration to
    /// bind the per-peer authority data-channel push target. The
    /// `Arc` clone is cheap; callers should not hold the returned
    /// handle across awaits in latency-sensitive paths because it
    /// keeps the peer alive past `remove_peer`.
    pub async fn get_peer(&self, peer_id: PeerId) -> Option<Arc<self::webrtc::WebRtcPeer>> {
        self.peers.read().await.get(&peer_id).cloned()
    }

    /// Register a minimal test peer through the same replacement and gauge
    /// semantics as a successful offer. This gives caller-bin cleanup tests a
    /// real session peer to remove without constructing an SDP transport.
    #[cfg(any(test, feature = "test-util"))]
    pub async fn register_test_peer_for_cleanup(&self, peer_id: PeerId) {
        let peer = Arc::new(self::webrtc::WebRtcPeer::new_for_test(peer_id, Vec::new()));
        let replaced = self.peers.write().await.insert(peer_id, Arc::clone(&peer));
        match replaced {
            Some(old) => old.close().await,
            None => {
                self.counters.peer_count.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.spawn_peer_reaper(peer_id, &peer);
    }

    /// Inject an input event into the display backend, awaiting its
    /// completion.
    ///
    /// This is the **synchronous-completion** path: the event is injected
    /// before the future resolves, so a caller can act on the result
    /// (computer use clicks then screenshots). Browser input lanes must
    /// use [`Self::enqueue_input`] instead — calling this concurrently
    /// from per-event tasks is exactly the ordering race the input queue
    /// exists to fix.
    pub async fn inject_input(&self, event: InputEvent) -> Result<(), CallerError> {
        // Input is a frame-demand precursor: a CU click is invariably
        // followed by an observation, so warm a demand-paced capture
        // backend now — the post-action frame is then captured at full
        // rate instead of on the keepalive cadence.
        self.note_external_frame_demand();
        self.backend.inject_input(event).await
    }

    /// Create one transport-bound producer for browser-originated input.
    /// Callers cache the returned source for the lifetime of a WebRTC peer,
    /// WebSocket, or dashboard-control worker; dropping it invalidates that
    /// producer's buffered events and releases any unmatched submitted edge.
    pub fn browser_input_source(
        &self,
        input_authorized: BrowserInputAuthorization,
    ) -> Arc<BrowserInputSource> {
        self.ensure_input_pump();
        let seal_state = Arc::clone(&self.browser_interactive_seal_state);
        let external_predicate = Arc::clone(&input_authorized.predicate);
        let input_authorized = input_authorized.with_predicate(Arc::new(move || {
            seal_state.load(Ordering::SeqCst) == 0 && external_predicate()
        }));
        BrowserInputSource::new(&self.input_queue, input_authorized)
    }

    /// Permanently seal browser-originated input and clipboard mutation for
    /// this ephemeral display, drain the ordered input pump, and wait for its
    /// safety releases before proof automation injects direct CU actions.
    /// Idempotent after a successful seal. A failed seal stops the display
    /// session before returning so no lingering browser input can overlap a
    /// later direct-input caller; recovery requires recreating the session.
    pub async fn seal_browser_interactive_for_automation(
        &self,
        reason: &str,
    ) -> Result<(), CallerError> {
        match self.browser_interactive_seal_state.compare_exchange(
            0,
            1,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {}
            Err(2) => return Ok(()),
            Err(1) => {
                return Err(CallerError::Display(
                    "browser interactive sealing is already in progress".to_string(),
                ));
            }
            Err(_) => {
                return Err(CallerError::Display(
                    "browser interactive sealing previously failed; recreate the display session"
                        .to_string(),
                ));
            }
        }

        self.input_queue.trip(reason);
        let input_pump = self
            .input_pump_handle
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        const SEAL_TIMEOUT: Duration = if cfg!(test) {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(2)
        };
        if let Some(mut input_pump) = input_pump {
            match tokio::time::timeout(SEAL_TIMEOUT, &mut input_pump).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    let error = CallerError::Display(format!(
                        "browser input pump failed while sealing proof display: {error}"
                    ));
                    return Err(self.fail_browser_interactive_seal(error).await);
                }
                Err(_) => {
                    *self
                        .input_pump_handle
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(input_pump);
                    let error = CallerError::Display(format!(
                        "browser input pump did not seal within {:?}; display session was stopped",
                        SEAL_TIMEOUT
                    ));
                    return Err(self.fail_browser_interactive_seal(error).await);
                }
            }
        }
        if let Err(error) = self.drain_browser_clipboard_mutations(SEAL_TIMEOUT).await {
            return Err(self.fail_browser_interactive_seal(error).await);
        }
        self.browser_interactive_seal_state
            .store(2, Ordering::SeqCst);
        Ok(())
    }

    async fn fail_browser_interactive_seal(&self, error: CallerError) -> CallerError {
        self.browser_interactive_seal_state
            .store(3, Ordering::SeqCst);
        // The input pump may be blocked inside a platform injector after the
        // sealing wait expires. Stop and join the whole display session while
        // the bounded proof still owns its exclusive display fence. Returning
        // first would let a later direct-input caller overlap that old pump.
        self.stop().await;
        error
    }

    async fn drain_browser_clipboard_mutations(
        &self,
        timeout: Duration,
    ) -> Result<(), CallerError> {
        let mut tasks = std::mem::take(
            &mut *self
                .browser_clipboard_tasks
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        );
        let deadline = tokio::time::Instant::now() + timeout;
        let mut errors = Vec::new();
        for index in 0..tasks.len() {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let outcome = if remaining.is_zero() {
                None
            } else {
                tokio::time::timeout(remaining, &mut tasks[index])
                    .await
                    .ok()
            };
            match outcome {
                Some(Ok(())) => {}
                Some(Err(error)) => errors.push(error.to_string()),
                None => {
                    for task in tasks.iter().skip(index) {
                        task.abort();
                    }
                    for task in tasks.iter_mut().skip(index) {
                        let _ = task.await;
                    }
                    return Err(CallerError::Display(format!(
                        "browser clipboard mutations did not drain within {}s",
                        timeout.as_secs()
                    )));
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(CallerError::Display(format!(
                "browser clipboard mutation task failed while sealing: {}",
                errors.join("; ")
            )))
        }
    }

    /// Fail browser-originated input closed for this display session and wake
    /// the pump to release any possibly-held keys/buttons. Direct agent
    /// computer-use calls do not use this queue and are unaffected.
    pub fn trip_browser_input(&self, reason: &str) {
        self.input_queue.trip(reason);
    }

    /// Overload variant that trips only if its pump has a pessimistically
    /// tracked down edge.
    pub fn trip_browser_input_if_active(&self, reason: &str) {
        self.input_queue.trip_if_active(reason);
    }

    /// Authority/transport-transition variant: release held edges and clear
    /// stale backlog, then keep the display session usable by the next
    /// authorized source. A passive viewer transition is a no-op.
    pub fn reset_browser_input_if_active(&self, reason: &str) {
        self.input_queue.reset_if_active(reason);
    }

    /// Invalidate every queued/popped browser event across an authority epoch
    /// transition, even when no native edge is held yet. This prevents a stale
    /// A event from resurrecting after an A -> B -> A holder sequence.
    pub fn reset_browser_input(&self, reason: &str) {
        self.input_queue.reset(reason);
    }

    /// Authority-observer variant that atomically advances the queue's
    /// admitted authority revision while resetting. If input from this or a
    /// newer revision already won the queue mutex, the reset is skipped so a
    /// delayed observer cannot discard the new holder's backlog.
    pub fn reset_browser_input_before_authority_revision(
        &self,
        authority_revision: u64,
        reason: &str,
    ) -> bool {
        self.input_queue
            .reset_before_authority_revision(authority_revision, reason)
    }

    /// Begin teardown synchronously. Registry lifecycle mutations call this
    /// while holding their write guard, before an old session is removed or
    /// replaced. Cancellation invalidates every WebRTC interactive predicate
    /// (input-authority and clipboard included), while closing the ordered
    /// queue rejects already-open raw/data-channel input immediately. The
    /// async [`Self::stop`] method remains responsible for joining tasks and
    /// closing peers/backend resources.
    fn begin_stop(&self) {
        self.shutdown.cancel();
        self.input_queue.close();
    }

    /// Spawn the input pump exactly once. Sync (used from the sync
    /// enqueue path); requires a tokio runtime context.
    fn ensure_input_pump(&self) {
        if self.input_pump_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let handle = input_queue::spawn_input_pump(
            Arc::clone(&self.input_queue),
            Arc::clone(&self.backend),
            self.shutdown.clone(),
        );
        *self
            .input_pump_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }

    /// Inject literal text into the display backend.
    pub async fn inject_text(&self, text: &str) -> Result<(), CallerError> {
        self.backend.inject_text(text).await
    }

    /// Paste text via the display backend's clipboard. The outcome carries
    /// the backend's honest note on what happened to the previous clipboard
    /// content.
    pub async fn paste_text(&self, text: &str) -> Result<PasteOutcome, CallerError> {
        self.backend.paste_text(text).await
    }

    /// Current display resolution.
    pub fn resolution(&self) -> (u32, u32) {
        self.backend.resolution()
    }
}

// ---------------------------------------------------------------------------
// Encoder thread helper

// ---------------------------------------------------------------------------
// SessionRegistry
// ---------------------------------------------------------------------------

/// Registry of active display sessions, keyed by display ID.
pub struct SessionRegistry {
    sessions: HashMap<u32, Arc<DisplaySession>>,
    diagnostics_visual_marker_defaults: HashMap<u32, bool>,
    /// Synchronous lifecycle boundary installed by the controller. It runs
    /// while the registry write guard is still held and before an insert or
    /// removal becomes visible, so transport-side authority tied to a reused
    /// display ID can be invalidated atomically with the registry mutation.
    lifecycle_observer: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

pub type SharedSessionRegistry = Arc<RwLock<SessionRegistry>>;

impl Default for SessionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionRegistry {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            diagnostics_visual_marker_defaults: HashMap::new(),
            lifecycle_observer: None,
        }
    }

    /// Install the controller's synchronous display-lifecycle observer.
    /// Existing sessions are announced before the observer is stored so any
    /// authority state created by a previous gateway epoch is invalidated too.
    pub fn set_lifecycle_observer(&mut self, observer: Option<Arc<dyn Fn(u32) + Send + Sync>>) {
        if let Some(observer) = observer.as_ref() {
            for display_id in self.sessions.keys().copied() {
                observer(display_id);
            }
        }
        self.lifecycle_observer = observer;
    }

    fn notify_lifecycle_change(&self, display_id: u32) {
        if let Some(observer) = self.lifecycle_observer.as_ref() {
            observer(display_id);
        }
    }

    /// Agent-facing lookup — the **fail-closed default**. Returns the
    /// session only when it is agent-visible; a private user view
    /// ("View this machine", [`DisplaySession::agent_visible`] == false)
    /// reads as absent. Every agent-reachable path (CU action execution,
    /// screenshot session lookup, default-target selection, display
    /// enumeration overlays, federated peer streaming) goes through this,
    /// so new callers are private-view-safe unless they explicitly opt
    /// into [`Self::get_any`].
    pub fn get(&self, display_id: u32) -> Option<Arc<DisplaySession>> {
        self.sessions
            .get(&display_id)
            .filter(|s| s.agent_visible())
            .cloned()
    }

    /// Unfiltered lookup for authority-checked **owner/root dashboard** paths
    /// (their WebRTC offers and input) and trusted lifecycle internals such as
    /// teardown and activation dedupe. Returns private user views too — never
    /// call this merely because a caller has generic dashboard/display access,
    /// or from a path whose output reaches an agent or ordinary artifact
    /// reader.
    pub fn get_any(&self, display_id: u32) -> Option<Arc<DisplaySession>> {
        self.sessions.get(&display_id).cloned()
    }

    pub fn insert(&mut self, display_id: u32, session: Arc<DisplaySession>) {
        // Close a replaced session before advancing authority. WebRTC input
        // sources retain their own Arc and do not consult this registry, so
        // the queue itself is the synchronous lifecycle boundary.
        if let Some(existing) = self.sessions.get(&display_id) {
            if !Arc::ptr_eq(existing, &session) {
                existing.begin_stop();
            }
        }
        // Invalidate authority before publishing the new session. This is the
        // security boundary for remove/recreate and replacement under the same
        // stable display ID; an asynchronous DisplayReady observer is too late.
        self.notify_lifecycle_change(display_id);
        if let Some(enabled) = self
            .diagnostics_visual_marker_defaults
            .get(&display_id)
            .copied()
        {
            session.set_diagnostics_visual_marker(enabled);
        }
        self.sessions.insert(display_id, session);
    }

    pub fn remove(&mut self, display_id: u32) -> Option<Arc<DisplaySession>> {
        // Stop browser input before revoking authority: an unclaimed display
        // is permissive, so a retained WebRTC source could otherwise observe
        // the new revision and enqueue between the revision bump and the
        // caller's asynchronous `DisplaySession::stop`.
        if let Some(existing) = self.sessions.get(&display_id) {
            existing.begin_stop();
        }
        // Revoke authority before the old session disappears. Notify even for
        // an absent ID so a stale holder cannot survive a duplicate teardown.
        self.notify_lifecycle_change(display_id);
        self.sessions.remove(&display_id)
    }

    /// Remove every session after synchronously invalidating its display-ID
    /// authority epoch. Used by fail-closed recovery when lifecycle events are
    /// lost; callers own stopping the returned sessions outside the lock.
    pub fn drain(&mut self) -> Vec<Arc<DisplaySession>> {
        let display_ids = self.sessions.keys().copied().collect::<Vec<_>>();
        for session in self.sessions.values() {
            session.begin_stop();
        }
        for display_id in display_ids {
            self.notify_lifecycle_change(display_id);
        }
        self.sessions.drain().map(|(_, session)| session).collect()
    }

    /// Agent-visible display IDs — the fail-closed default enumeration
    /// (see [`Self::get`]). Private user views are excluded.
    pub fn display_ids(&self) -> Vec<u32> {
        self.sessions
            .iter()
            .filter(|(_, s)| s.agent_visible())
            .map(|(id, _)| *id)
            .collect()
    }

    /// All active display IDs including private user views — for
    /// authority-checked owner/root dashboard bootstrap and input-authority
    /// snapshots, plus trusted lifecycle internals such as virtual-display id
    /// allocation. Generic dashboard/display callers use [`Self::display_ids`].
    pub fn all_display_ids(&self) -> Vec<u32> {
        self.sessions.keys().copied().collect()
    }

    /// Set the Phase 0 visual-freshness marker for an active display, or
    /// remember the desired state for the next session created for that
    /// display. The smoke harness intentionally arms the marker before
    /// opening the federated display; applying the pending default here
    /// makes that ordering reliable.
    ///
    /// Returns `true` when an active session was updated immediately.
    pub fn set_diagnostics_visual_marker(&mut self, display_id: u32, enabled: bool) -> bool {
        self.diagnostics_visual_marker_defaults
            .insert(display_id, enabled);
        if let Some(session) = self.sessions.get(&display_id) {
            session.set_diagnostics_visual_marker(enabled);
            true
        } else {
            false
        }
    }
}

/// Build the per-peer data-channel input handler used by
/// [`DisplaySession::handle_offer_pool_mode`].  The handler:
///
/// 1. consults the `input_authorized` closure (Phase 5a.1 gate) and
///    silently drops the event if it returns `false`;
/// 2. otherwise pushes the event onto the session's ordered
///    [`input_queue::InputQueue`], whose single pump task injects
///    events strictly in arrival order.
///
/// The push replaces the previous per-event `tokio::spawn`: the browser
/// sends `kd`/`ku`/`md`/`mu` over reliable **ordered** channels, and
/// one-task-per-event racing across runtime workers could invert
/// adjacent events (stuck-auto-repeat keys, scrambled clicks) — the
/// 2026-07-13 display-review F1 class. The caller is responsible for
/// having the pump running ([`DisplaySession::handle_offer_pool_mode`]
/// calls `ensure_input_pump` before building the handler).
///
/// Extracted so the gate logic is unit-testable without standing up a
/// full `DisplaySession` + `WebRtcPeer` + offer.  Keeping it free-
/// standing rather than a method on `DisplaySession` means tests can
/// build it from any queue in the test module without going through
/// the offer plumbing.
///
/// The closure is `Arc<dyn Fn(InputEvent) + Send + Sync>`, sync-callable
/// from rtc's data-channel receive context (which is sync); the queue
/// push is sync and non-blocking, so the rtc poll loop is never stalled.
pub(crate) fn gated_input_handler(
    source: Arc<BrowserInputSource>,
) -> Arc<dyn Fn(InputEvent) + Send + Sync> {
    Arc::new(move |event: InputEvent| source.enqueue(event))
}

// ---------------------------------------------------------------------------
// Capture teardown-contract stress driver (test-only, shared with the
// per-OS backend modules)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------
