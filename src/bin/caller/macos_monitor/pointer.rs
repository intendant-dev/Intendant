//! One-use window-local pointer plans. No native calls or ambient authority here.
//! Posting is never a verified application effect. Click and scroll share one
//! transaction engine/source inventory; cancellation never retries or rolls back.
use super::placement::{self, Binding, Bounds, Observation};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

pub(crate) const TOKEN_TTL_MS: u64 = 10_000;
const SOURCE_HOLD: Duration = Duration::from_secs(4);
const MAX_SOURCES: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Point {
    pub x: f64,
    pub y: f64,
}
impl Point {
    pub(crate) fn validate(self) -> Result<(), String> {
        if !self.x.is_finite()
            || !self.y.is_finite()
            || self.x < 0.0
            || self.y < 0.0
            || self.x >= 16384.0
            || self.y >= 16384.0
        {
            return Err("invalid window-local logical point".into());
        }
        Ok(())
    }
    fn global(self, bounds: Bounds) -> Result<Self, String> {
        self.validate()?;
        bounds.validate()?;
        if self.x >= bounds.width || self.y >= bounds.height {
            return Err("point must be strictly inside the retained window".into());
        }
        Ok(Self {
            x: bounds.x + self.x,
            y: bounds.y + self.y,
        })
    }
    fn inside(self, bounds: Bounds) -> bool {
        bounds.validate().is_ok()
            && self.x.is_finite()
            && self.y.is_finite()
            && self.x >= bounds.x
            && self.y >= bounds.y
            && self.x < bounds.x + bounds.width
            && self.y < bounds.y + bounds.height
    }
}

pub(crate) fn validate_token(token: &str) -> Result<(), String> {
    if !token.strip_prefix("macos_pointer:").is_some_and(|v| {
        v.len() == 32
            && v.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) {
        return Err("invalid opaque pointer preparation token".into());
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prepared {
    pub token: String,
    pub point: Point,
    pub global: Point,
    pub window: Observation,
    pub expires_in_ms: u64,
}
impl Prepared {
    pub(super) fn valid_reply(&self) -> bool {
        validate_token(&self.token).is_ok()
            && self.expires_in_ms == TOKEN_TTL_MS
            && self.window.ax.close(self.window.cg)
            && self
                .point
                .global(self.window.cg)
                .is_ok_and(|p| p == self.global)
            && self.global.inside(self.window.ax)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClickStatus {
    Dispatched,
    Partial,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickResult {
    pub status: ClickStatus,
    pub action_attempted: bool,
    pub posting_calls: u8,
    pub effects_unconfirmed: bool,
    pub effect_verified: bool,
    pub point: Point,
    pub global: Point,
    pub before: Observation,
    pub after: Option<Observation>,
    pub focus_interference: Option<bool>,
    pub detail: Option<String>,
}
impl ClickResult {
    pub(crate) fn successful(&self) -> bool {
        self.status == ClickStatus::Dispatched
    }
    pub(super) fn valid_reply(&self) -> bool {
        self.valid_for(2)
    }
    pub(super) fn valid_for(&self, expected_calls: u8) -> bool {
        self.posting_calls <= expected_calls
            && !self.effect_verified
            && self.action_attempted == (self.posting_calls > 0)
            && self.effects_unconfirmed == self.action_attempted
            && self.before.ax.close(self.before.cg)
            && self
                .point
                .global(self.before.cg)
                .is_ok_and(|p| p == self.global)
            && self.global.inside(self.before.ax)
            && self.detail.as_ref().is_none_or(|s| s.len() <= 2048)
            && self
                .after
                .is_none_or(|o| o.ax.validate().is_ok() && o.cg.validate().is_ok())
            && (!self.successful()
                || (self.posting_calls == expected_calls
                    && self.detail.is_none()
                    && self.focus_interference == Some(false)
                    && self.after.is_some_and(|o| same(o, self.before))))
    }
}

/// Fully constructed native events, confined to the helper thread. post() is
/// one-shot; a click must not perform a fallible operation between its halves.
/// Drop releases its native source/events, never sends corrective input.
pub(crate) trait Pair {
    fn post(&mut self) -> Posting;
}
pub(crate) struct Posting {
    pub calls: u8,
    pub detail: Option<String>,
}
#[cfg(any(target_os = "macos", test))]
impl Posting {
    pub(crate) fn from_native(calls: u8, failed: bool) -> Self {
        Self::for_expected(calls, failed, 2)
    }
    pub(crate) fn for_expected(calls: u8, failed: bool, expected: u8) -> Self {
        let detail = if calls == 0 {
            Some("native pointer preflight refused; zero posting calls".into())
        } else if failed {
            Some("native pointer posting failed; attempted calls retained; do not retry".into())
        } else if calls != expected {
            Some(
                if expected == 2 {
                    "native pointer pair partially posted; do not retry"
                } else {
                    "native scroll was not posted exactly once; do not retry"
                }
                .into(),
            )
        } else {
            None
        };
        Self { calls, detail }
    }
}

// Private plan data never rides the click wire schema. The dispatch operation
// selects only a kind; all coordinates and deltas come from this retained plan.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Click,
    Scroll,
}
#[derive(Clone, Copy)]
enum Plan {
    Click,
    Scroll { delta_y: i32 },
}
impl Plan {
    fn kind(self) -> Kind {
        match self {
            Self::Click => Kind::Click,
            Self::Scroll { .. } => Kind::Scroll,
        }
    }
    fn posting_calls(self) -> u8 {
        match self {
            Self::Click => 2,
            Self::Scroll { .. } => 1,
        }
    }
    fn validate(self) -> Result<(), String> {
        match self {
            Self::Click => Ok(()),
            Self::Scroll { delta_y } => super::scroll::validate_delta(delta_y),
        }
    }
}
struct Snapshot<F> {
    plan: Plan,
    binding: u32,
    prepared: Prepared,
    focus: F,
    created: Instant,
}
pub(super) struct Inventory<F> {
    pending: Option<Snapshot<F>>,
    // Source lifetime is bounded in count. Idle helpers retain sources until the
    // next operation/EOF; expiration is not evidence of delivery or application.
    sources: Vec<(Instant, Box<dyn Pair>)>,
}
impl<F> Default for Inventory<F> {
    fn default() -> Self {
        Self {
            pending: None,
            sources: Vec::new(),
        }
    }
}
impl<F> Inventory<F> {
    pub(super) fn hold(&mut self, pair: Box<dyn Pair>) {
        self.sources.push((Instant::now(), pair));
    }
    pub(super) fn clear(&mut self) {
        self.pending = None;
    }
    pub(super) fn invalidate(&mut self, id: u32) {
        if self.pending.as_ref().is_some_and(|p| p.binding == id) {
            self.clear();
        }
    }
    pub(super) fn capacity(&mut self) -> Result<(), String> {
        self.sources.retain(|(t, _)| t.elapsed() < SOURCE_HOLD);
        if self.sources.len() >= MAX_SOURCES {
            return Err("pointer source retention busy; no events dispatched".into());
        }
        Ok(())
    }
}
fn same(a: Observation, b: Observation) -> bool {
    a.ax == b.ax && a.cg == b.cg
}
fn check<N: placement::Native>(
    native: &mut N,
    b: &Binding<N::Window>,
    geometry: &mut impl FnMut(u32) -> Result<Bounds, String>,
    deadline: Instant,
) -> Result<Observation, String> {
    placement::time_left(deadline)?;
    if geometry(b.monitor)? != b.geometry {
        return Err("owned monitor geometry changed; rebind explicitly".into());
    }
    let observed = native.observe(&b.window, b.identity, deadline)?;
    if !observed.ax.close(observed.cg)
        || !b.geometry.contains(observed.ax)
        || !b.geometry.contains(observed.cg)
    {
        return Err("entire retained window must remain inside its unchanged owned monitor".into());
    }
    native.pointer_ready(&b.window, deadline)?;
    placement::time_left(deadline)?;
    Ok(observed)
}
impl<N: super::controls::Native> placement::Windows<N> {
    pub(super) fn prepare_click(
        &mut self,
        id: u32,
        point: Point,
        geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<Prepared, String> {
        self.prepare_pointer(id, point, Plan::Click, geometry)
    }
    pub(super) fn prepare_scroll(
        &mut self,
        id: u32,
        point: Point,
        delta_y: i32,
        geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<super::scroll::PreparedScroll, String> {
        self.prepare_pointer(id, point, Plan::Scroll { delta_y }, geometry)
            .map(|p| super::scroll::PreparedScroll::new(p, delta_y))
    }
    fn prepare_pointer(
        &mut self,
        id: u32,
        point: Point,
        plan: Plan,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<Prepared, String> {
        self.pointers.clear();
        self.elements.clear();
        self.arrows.clear();
        self.pointers.capacity()?;
        point.validate()?;
        plan.validate()?;
        let b = self.bindings.get(&id).ok_or("stale window binding")?;
        let deadline = Instant::now() + placement::BUDGET;
        let before = check(&mut self.native, b, &mut geometry, deadline)?;
        let global = point.global(before.cg)?;
        if !global.inside(before.ax) || !global.inside(b.geometry) {
            return Err("pointer not contained in exact AX/CG window and monitor".into());
        }
        let focus = self.native.focus(deadline)?;
        let after = check(&mut self.native, b, &mut geometry, deadline)?;
        if !same(before, after) || self.native.focus(deadline)? != focus {
            return Err("window or observed focus changed during pointer preparation".into());
        }
        placement::time_left(deadline)?;
        let prepared = Prepared {
            token: format!("macos_pointer:{}", uuid::Uuid::new_v4().simple()),
            point,
            global,
            window: before,
            expires_in_ms: TOKEN_TTL_MS,
        };
        self.pointers.pending = Some(Snapshot {
            plan,
            binding: id,
            prepared: prepared.clone(),
            focus,
            created: Instant::now(),
        });
        Ok(prepared)
    }
    pub(super) fn click(
        &mut self,
        id: u32,
        token: &str,
        geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<ClickResult, String> {
        self.dispatch_pointer(id, token, Kind::Click, geometry)
            .map(|(_, r)| r)
    }
    pub(super) fn scroll(
        &mut self,
        id: u32,
        token: &str,
        geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<super::scroll::ScrollResult, String> {
        self.dispatch_pointer(id, token, Kind::Scroll, geometry)
            .map(|(plan, r)| {
                let Plan::Scroll { delta_y } = plan else {
                    unreachable!()
                };
                super::scroll::ScrollResult::new(r, delta_y)
            })
    }
    fn dispatch_pointer(
        &mut self,
        id: u32,
        token: &str,
        kind: Kind,
        mut geometry: impl FnMut(u32) -> Result<Bounds, String>,
    ) -> Result<(Plan, ClickResult), String> {
        // Consume before validation: stale/foreign/expired attempts cannot leave
        // a usable token. No raw coordinates or substitute window at dispatch.
        let pending = self.pointers.pending.take();
        self.elements.clear();
        self.arrows.clear();
        validate_token(token)?;
        let s = pending.ok_or("stale or consumed pointer preparation")?;
        if s.binding != id || s.prepared.token != token {
            return Err("pointer token belongs to a different preparation/binding".into());
        }
        if s.plan.kind() != kind {
            return Err("pointer preparation kind mismatch; token consumed".into());
        }
        s.plan.validate()?;
        if s.created.elapsed() >= Duration::from_millis(TOKEN_TTL_MS) {
            return Err("pointer preparation expired; prepare again explicitly".into());
        }
        self.pointers.capacity()?;
        let b = self.bindings.get(&id).ok_or("stale window binding")?;
        let deadline = Instant::now() + placement::BUDGET;
        let before = check(&mut self.native, b, &mut geometry, deadline)?;
        if !same(before, s.prepared.window) || self.native.focus(deadline)? != s.focus {
            return Err("prepared pointer window or focus changed; no dispatch".into());
        }
        let mut pair = match s.plan {
            Plan::Click => self.native.pointer_pair(
                &b.window,
                s.prepared.point,
                s.prepared.global,
                deadline,
            )?,
            Plan::Scroll { delta_y } => self.native.pointer_scroll(
                &b.window,
                s.prepared.point,
                s.prepared.global,
                delta_y,
                deadline,
            )?,
        };
        // Construction may call native APIs; revalidate the retained identity,
        // geometry, native authority and focus again immediately before posting.
        let final_before = check(&mut self.native, b, &mut geometry, deadline)?;
        if !same(before, final_before) || self.native.focus(deadline)? != s.focus {
            return Err("pointer state changed during construction; no dispatch".into());
        }
        if s.created.elapsed() >= Duration::from_millis(TOKEN_TTL_MS) {
            return Err("pointer preparation expired before dispatch".into());
        }
        placement::time_left(deadline)?;
        let posting = pair.post();
        // Retain every native source, including failed/uncertain posting. Never
        // retry or send corrective input. Click halves remain adjacent.
        self.pointers.sources.push((Instant::now(), pair));
        let mut result = ClickResult {
            status: ClickStatus::Partial,
            action_attempted: posting.calls > 0,
            posting_calls: posting.calls,
            effects_unconfirmed: posting.calls > 0,
            effect_verified: false,
            point: s.prepared.point,
            global: s.prepared.global,
            before,
            after: None,
            focus_interference: None,
            detail: posting.detail,
        };
        // Observations are independent of dispatch readiness. A foreground
        // transition, newly held human button or revoked permission must not hide
        // already available geometry/focus after a possible native effect.
        let mut errors = Vec::new();
        match self.native.observe(&b.window, b.identity, deadline) {
            Ok(after) => {
                result.after = Some(after);
                if !after.ax.close(after.cg)
                    || !b.geometry.contains(after.ax)
                    || !b.geometry.contains(after.cg)
                    || !same(before, after)
                {
                    errors.push("window changed during pointer dispatch".to_string());
                }
            }
            Err(error) => errors.push(error),
        }
        match self.native.focus(deadline) {
            Ok(focus) => {
                let changed = focus != s.focus;
                result.focus_interference = Some(changed);
                if changed {
                    errors.push("observed focus changed during pointer dispatch".into());
                }
            }
            Err(error) => errors.push(error),
        }
        match geometry(b.monitor) {
            Ok(bounds) if bounds == b.geometry => {}
            Ok(_) => errors.push("owned monitor geometry changed during pointer dispatch".into()),
            Err(error) => errors.push(error),
        }
        if let Err(error) = self.native.pointer_ready(&b.window, deadline) {
            errors.push(error);
        }
        if let Err(error) = placement::time_left(deadline) {
            errors.push(error);
        }
        if !errors.is_empty() {
            let error = errors.join("; ");
            result.detail = Some(match result.detail.take() {
                Some(previous) => format!("{previous}; postcheck: {error}"),
                None => error,
            });
        }
        let expected_calls = s.plan.posting_calls();
        if result.posting_calls != expected_calls && result.detail.is_none() {
            result.detail = Some(
                if expected_calls == 2 {
                    "pointer pair was not fully posted; no retry attempted"
                } else {
                    "scroll was not posted exactly once; no retry attempted"
                }
                .into(),
            );
        }
        if result.posting_calls == expected_calls && result.detail.is_none() {
            result.status = ClickStatus::Dispatched;
        }
        Ok((s.plan, result))
    }
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareMacosWindowClickParams {
    /// Exact binding returned by bind_macos_window, not a PID or display ID.
    pub binding: String,
    /// Window-local logical points, top-left origin (not normalized/pixel scale).
    pub point: Point,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClickMacosWindowParams {
    pub binding: String,
    /// One-use token from prepare_macos_window_click; expires after 10 seconds.
    pub token: String,
}
