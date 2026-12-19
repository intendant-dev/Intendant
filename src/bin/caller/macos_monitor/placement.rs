//! Shared window vocabulary and main-thread transaction engine. No native calls
//! here: the helper injects AX and retained-monitor geometry implementations.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

pub(crate) const MAX_BINDINGS: usize = 16;
pub(crate) const MAX_CANDIDATES: usize = 16;
/// Logical points per edge/size component. Containment itself has NO tolerance.
pub(crate) const TOLERANCE: f64 = 1.0;
pub(super) const BUDGET: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WindowIdentity {
    pub pid: i32,
    pub start_seconds: u64,
    pub start_micros: u32,
    pub window_id: u32,
}
impl WindowIdentity {
    pub(crate) fn validate(self) -> Result<(), String> {
        if self.pid <= 0
            || self.start_seconds == 0
            || self.start_micros >= 1_000_000
            || self.window_id == 0
        {
            return Err("invalid explicit window identity".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
impl Bounds {
    pub(crate) fn validate(self) -> Result<(), String> {
        if ![self.x, self.y, self.width, self.height]
            .iter()
            .all(|n| n.is_finite())
            || self.x.abs() > 1_000_000.0
            || self.y.abs() > 1_000_000.0
            || self.width <= 0.0
            || self.height <= 0.0
            || self.width > 16384.0
            || self.height > 16384.0
        {
            return Err("invalid or excessive window geometry".into());
        }
        Ok(())
    }
    pub(crate) fn contains(self, other: Self) -> bool {
        self.validate().is_ok()
            && other.validate().is_ok()
            && other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }
    pub(crate) fn close(self, other: Self) -> bool {
        self.validate().is_ok()
            && other.validate().is_ok()
            && [
                (self.x, other.x),
                (self.y, other.y),
                (self.width, other.width),
                (self.height, other.height),
            ]
            .iter()
            .all(|(a, b)| (a - b).abs() <= TOLERANCE)
    }
    fn target(self, local: Self) -> Result<Self, String> {
        local.validate()?;
        let target = Self {
            x: self.x + local.x,
            y: self.y + local.y,
            ..local
        };
        if !self.contains(target) {
            return Err("entire requested rectangle must fit the owned monitor".into());
        }
        Ok(target)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    pub candidate: String,
    pub identity: WindowIdentity,
    pub bounds: Bounds,
}
pub(crate) fn validate_candidate(candidate: &str) -> Result<(), String> {
    if !candidate
        .strip_prefix("macos_candidate:")
        .is_some_and(|id| {
            id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    {
        return Err("invalid opaque window candidate token".into());
    }
    Ok(())
}
/// The exact AX object acquired during enumeration, never re-resolved by ID.
pub(crate) struct ListedWindow<W> {
    pub identity: WindowIdentity,
    pub bounds: Bounds,
    pub window: W,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub ax: Bounds,
    pub cg: Bounds,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlacementStatus {
    Verified,
    Partial,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlacementResult {
    pub status: PlacementStatus,
    pub requested_global: Bounds,
    pub before: Observation,
    pub after: Option<Observation>,
    pub writes_attempted: u8,
    /// None means focus could not be observed after the attempted write.
    pub focus_interference: Option<bool>,
    pub detail: Option<String>,
}
impl PlacementResult {
    pub(crate) fn verified(&self) -> bool {
        matches!(self.status, PlacementStatus::Verified)
    }
    pub(super) fn valid_reply(&self) -> bool {
        self.requested_global.validate().is_ok()
            && self.before.ax.validate().is_ok()
            && self.before.cg.validate().is_ok()
            && self.writes_attempted <= 2
            && self.detail.as_ref().is_none_or(|s| s.len() <= 2048)
            && self
                .after
                .is_none_or(|o| o.ax.validate().is_ok() && o.cg.validate().is_ok())
            && (!self.verified()
                || ((self.writes_attempted != 0
                    || (self.before.ax.close(self.requested_global)
                        && self.before.cg.close(self.requested_global)))
                    && self.focus_interference == Some(false)
                    && self.detail.is_none()
                    && self.after.is_some_and(|o| {
                        o.ax.close(self.requested_global)
                            && o.cg.close(self.requested_global)
                            && o.ax.close(o.cg)
                    })))
    }
}

pub(crate) fn time_left(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("window operation deadline exceeded".into())
    } else {
        Ok(())
    }
}

/// AX objects deliberately have no Send/Sync requirement. All methods execute
/// in the same private helper main thread, including Drop on every error path.
pub(crate) trait Native {
    type Window;
    type Focus: PartialEq;
    /// Read-only native readiness for exact background pointer input. Never prompt.
    fn pointer_ready(&mut self, _window: &Self::Window, _deadline: Instant) -> Result<(), String> {
        Err("native bound-window pointer input unavailable".into())
    }
    /// Construct both events without posting; default platforms fail closed.
    fn pointer_pair(
        &mut self,
        _window: &Self::Window,
        _point: crate::macos_monitor::pointer::Point,
        _global: crate::macos_monitor::pointer::Point,
        _deadline: Instant,
    ) -> Result<Box<dyn crate::macos_monitor::pointer::Pair>, String> {
        Err("native bound-window pointer input unavailable".into())
    }
    /// Preallocate one addressed vertical wheel event without posting.
    fn pointer_scroll(
        &mut self,
        _window: &Self::Window,
        _point: crate::macos_monitor::pointer::Point,
        _global: crate::macos_monitor::pointer::Point,
        _delta_y: i32,
        _deadline: Instant,
    ) -> Result<Box<dyn crate::macos_monitor::pointer::Pair>, String> {
        Err("native bound-window scrolling unavailable".into())
    }
    fn arrow_ready(&mut self, _window: &Self::Window, _deadline: Instant) -> Result<(), String> {
        Err("native bound horizontal arrow unavailable".into())
    }
    fn arrow_pair(
        &mut self,
        _window: &Self::Window,
        _key: crate::macos_monitor::arrow::Key,
        _deadline: Instant,
    ) -> Result<Box<dyn crate::macos_monitor::pointer::Pair>, String> {
        Err("native bound horizontal arrow unavailable".into())
    }
    /// Readback-only settling never repeats a setter or changes focus.
    /// Fakes override this pacing hook; native work retains the operation budget.
    fn pause_readback(&mut self, deadline: Instant) -> Result<(), String> {
        time_left(deadline)?;
        std::thread::sleep(
            Duration::from_millis(10).min(deadline.saturating_duration_since(Instant::now())),
        );
        time_left(deadline)
    }
    fn candidates(
        &mut self,
        pid: i32,
        deadline: Instant,
    ) -> Result<Vec<ListedWindow<Self::Window>>, String>;
    fn observe(
        &mut self,
        window: &Self::Window,
        identity: WindowIdentity,
        deadline: Instant,
    ) -> Result<Observation, String>;
    fn focus(&mut self, deadline: Instant) -> Result<Self::Focus, String>;
    fn position(
        &mut self,
        window: &Self::Window,
        target: Bounds,
        deadline: Instant,
    ) -> Result<(), String>;
    fn size(
        &mut self,
        window: &Self::Window,
        target: Bounds,
        deadline: Instant,
    ) -> Result<(), String>;
}
pub(super) struct Binding<W> {
    pub(super) monitor: u32,
    pub(super) identity: WindowIdentity,
    pub(super) geometry: Bounds,
    pub(super) window: W,
}
pub(super) struct Windows<N: super::controls::Native> {
    pub(super) native: N,
    pub(super) elements: super::controls::Inventory<N::Element, N::Focus>,
    pub(super) pointers: super::pointer::Inventory<N::Focus>,
    pub(super) arrows: super::arrow::Inventory<N::Element, N::Focus>,
    next: u32,
    pub(super) bindings: BTreeMap<u32, Binding<N::Window>>,
    candidates: BTreeMap<String, ListedWindow<N::Window>>,
}
impl<N: super::controls::Native> Windows<N> {
    pub(super) fn new(native: N) -> Self {
        Self {
            native,
            elements: Default::default(),
            pointers: Default::default(),
            arrows: Default::default(),
            next: 1,
            bindings: BTreeMap::new(),
            candidates: BTreeMap::new(),
        }
    }
    pub(super) fn candidates(&mut self, pid: i32) -> Result<Vec<Candidate>, String> {
        // One replaceable inventory across all PIDs/callers. A failed refresh
        // also invalidates the previous inventory; bindings remain independent.
        self.candidates.clear();
        if pid <= 0 {
            return Err("candidate listing requires a positive explicit PID".into());
        }
        let candidates = self.native.candidates(pid, Instant::now() + BUDGET)?;
        if candidates.len() > MAX_CANDIDATES {
            return Err("candidate capacity exceeded".into());
        }
        let mut result = Vec::new();
        for listed in candidates {
            let candidate = format!("macos_candidate:{}", uuid::Uuid::new_v4().simple());
            result.push(Candidate {
                candidate: candidate.clone(),
                identity: listed.identity,
                bounds: listed.bounds,
            });
            self.candidates.insert(candidate, listed);
        }
        Ok(result)
    }
    pub(super) fn bind(
        &mut self,
        monitor: u32,
        identity: WindowIdentity,
        candidate: &str,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<u32, String> {
        identity.validate()?;
        validate_candidate(candidate)?;
        let listed = self
            .candidates
            .get(candidate)
            .ok_or("stale or foreign window candidate; list again")?;
        if listed.identity != identity {
            return Err("window candidate identity mismatch".into());
        }
        if self.bindings.len() >= MAX_BINDINGS {
            return Err("window binding capacity reached; explicitly unbind".into());
        }
        if self.bindings.values().any(|b| b.identity == identity) {
            return Err("window is already bound; explicitly unbind first".into());
        }
        let deadline = Instant::now() + BUDGET;
        let bounds = geometry(monitor)?;
        bounds.validate()?;
        // Once selected, consume the token even if validation later fails.
        // Transfer the listed object; never retain a replacement found by ID.
        let window = self
            .candidates
            .remove(candidate)
            .expect("candidate checked")
            .window;
        let observation = self.native.observe(&window, identity, deadline)?;
        if !observation.ax.close(observation.cg) || geometry(monitor)? != bounds {
            return Err("window or monitor geometry mismatch during binding".into());
        }
        time_left(deadline)?;
        let id = self.next;
        self.next = id.checked_add(1).ok_or("binding generations exhausted")?;
        self.bindings.insert(
            id,
            Binding {
                monitor,
                identity,
                geometry: bounds,
                window,
            },
        );
        Ok(id)
    }
    pub(super) fn unbind(&mut self, id: u32) -> Result<(), String> {
        self.elements.invalidate(id);
        self.pointers.invalidate(id);
        self.arrows.invalidate(id);
        self.bindings
            .remove(&id)
            .map(|_| ())
            .ok_or_else(|| "stale window binding".into())
    }
    pub(super) fn destroy_monitor(&mut self, monitor: u32) {
        for (&id, b) in &self.bindings {
            if b.monitor == monitor {
                self.elements.invalidate(id);
                self.pointers.invalidate(id);
                self.arrows.invalidate(id);
            }
        }
        self.bindings.retain(|_, b| b.monitor != monitor);
    }
    pub(super) fn place(
        &mut self,
        id: u32,
        local: Bounds,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<PlacementResult, String> {
        self.elements.invalidate(id);
        self.pointers.invalidate(id);
        self.arrows.invalidate(id);
        let b = self.bindings.get(&id).ok_or("stale window binding")?;
        let deadline = Instant::now() + BUDGET;
        let target = b.geometry.target(local)?;
        let check_geometry =
            |geometry: &mut dyn FnMut(u32) -> Result<Bounds, String>| -> Result<(), String> {
                time_left(deadline)?;
                if geometry(b.monitor)? != b.geometry {
                    return Err(
                        "owned monitor moved, resized or disappeared; rebind explicitly".into(),
                    );
                }
                Ok(())
            };
        check_geometry(&mut geometry)?;
        let focus = self.native.focus(deadline)?;
        let before = self.native.observe(&b.window, b.identity, deadline)?;
        if !before.ax.close(before.cg) {
            return Err("AX/CG geometry mismatch before placement".into());
        }
        let mut result = PlacementResult {
            status: PlacementStatus::Partial,
            requested_global: target,
            before,
            after: None,
            writes_attempted: 0,
            focus_interference: None,
            detail: None,
        };
        // Position then size, at most once each. No retries, rollback, activation or focus
        // restoration. Revalidate exact identity and monitor on BOTH sides of
        // EACH write, even when an AX setter returns an error (it may have acted).
        for size in [false, true] {
            result.focus_interference = None;
            let preflight = (|| {
                let current = self.native.observe(&b.window, b.identity, deadline)?;
                let previous = result.after.unwrap_or(before);
                result.after = Some(current);
                if !current.ax.close(current.cg) {
                    return Err("AX/CG geometry mismatch before write".into());
                }
                if !current.ax.close(previous.ax) || !current.cg.close(previous.cg) {
                    return Err(
                        "window geometry changed between placement checks; stopped without retry"
                            .into(),
                    );
                }
                if self.native.focus(deadline)? != focus {
                    result.focus_interference = Some(true);
                    return Err("focus changed; placement stopped without restoring focus".into());
                }
                check_geometry(&mut geometry)
            })();
            if let Err(error) = preflight {
                if result.writes_attempted == 0 {
                    return Err(error);
                }
                result.detail = Some(error);
                return Ok(result);
            }
            // Skip only when BOTH observations match the component exactly.
            // No-op stages retain the same identity/geometry/focus postchecks.
            let current = result.after.expect("preflight observed");
            let matches = [current.ax, current.cg].iter().all(|bounds| {
                if size {
                    bounds.width == target.width && bounds.height == target.height
                } else {
                    bounds.x == target.x && bounds.y == target.y
                }
            });
            result.focus_interference = None;
            let write = if matches {
                Ok(())
            } else {
                result.writes_attempted += 1;
                if size {
                    self.native.size(&b.window, target, deadline)
                } else {
                    self.native.position(&b.window, target, deadline)
                }
            };
            let post = (|| {
                check_geometry(&mut geometry)?;
                result.after = Some(self.native.observe(&b.window, b.identity, deadline)?);
                if self.native.focus(deadline)? != focus {
                    result.focus_interference = Some(true);
                    return Err("focus changed during placement; no restoration attempted".into());
                }
                result.focus_interference = Some(false);
                check_geometry(&mut geometry)
            })();
            if let Err(error) = write.and(post) {
                result.detail = Some(error);
                return Ok(result);
            }
        }
        // AX may acknowledge a resize before WindowServer publishes its CG
        // geometry. Observe for <=250 ms / 20 polls within the original budget,
        // never repeat either write and never restore focus or old geometry.
        let settle_deadline = deadline.min(Instant::now() + Duration::from_millis(250));
        for attempt in 0..=20 {
            let after = result.after.expect("both placement stages observed");
            if after.ax.close(target)
                && after.cg.close(target)
                && after.ax.close(after.cg)
                && b.geometry.contains(after.ax)
                && b.geometry.contains(after.cg)
            {
                result.status = PlacementStatus::Verified;
                return Ok(result);
            }
            if attempt == 20 {
                break;
            }
            result.focus_interference = None;
            let observed = (|| {
                self.native.pause_readback(settle_deadline)?;
                check_geometry(&mut geometry)?;
                result.after = Some(
                    self.native
                        .observe(&b.window, b.identity, settle_deadline)?,
                );
                if self.native.focus(settle_deadline)? != focus {
                    result.focus_interference = Some(true);
                    return Err("focus changed during readback; no restoration attempted".into());
                }
                result.focus_interference = Some(false);
                check_geometry(&mut geometry)
            })();
            if let Err(error) = observed {
                result.detail = Some(error);
                return Ok(result);
            }
        }
        result.detail = Some(
            "AX/CG readback did not verify the entire requested rectangle inside the owned monitor"
                .into(),
        );
        Ok(result)
    }
}

#[cfg(not(target_os = "macos"))]
pub(super) struct UnsupportedNative;
#[cfg(not(target_os = "macos"))]
impl Native for UnsupportedNative {
    type Window = ();
    type Focus = ();
    fn candidates(&mut self, _: i32, _: Instant) -> Result<Vec<ListedWindow<()>>, String> {
        Err("macOS window placement requires macOS".into())
    }
    fn observe(&mut self, _: &(), _: WindowIdentity, _: Instant) -> Result<Observation, String> {
        Err("macOS window placement requires macOS".into())
    }
    fn focus(&mut self, _: Instant) -> Result<(), String> {
        Err("macOS window placement requires macOS".into())
    }
    fn position(&mut self, _: &(), _: Bounds, _: Instant) -> Result<(), String> {
        Err("macOS window placement requires macOS".into())
    }
    fn size(&mut self, _: &(), _: Bounds, _: Instant) -> Result<(), String> {
        Err("macOS window placement requires macOS".into())
    }
}

#[cfg(not(target_os = "macos"))]
impl super::controls::Native for UnsupportedNative {
    type Element = ();
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListMacosWindowsParams {
    /// Explicit application PID. At most 16 candidate windows, no title heuristics.
    pub pid: i32,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindMacosWindowParams {
    /// Exact opaque macos_virtual selector of an existing daemon-owned monitor.
    pub display_target: String,
    /// Full candidate identity, including process start generation, supplied explicitly.
    pub identity: WindowIdentity,
    /// Opaque token from the latest list. Refresh (even failed) invalidates all
    /// unbound candidates across PIDs/callers; a selected bind consumes its token.
    pub candidate: String,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PlaceMacosWindowParams {
    /// Exact opaque binding returned by bind_macos_window.
    pub binding: String,
    /// Monitor-local logical points, top-left origin. Entire rectangle must fit.
    pub bounds: Bounds,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnbindMacosWindowParams {
    pub binding: String,
}
