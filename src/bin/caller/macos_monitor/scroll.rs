//! Scroll-only wire vocabulary. Transactions, focus and source retention live in
//! pointer.rs; these separate strict receipts preserve the existing click schema.
use super::{
    placement::Observation,
    pointer::{ClickResult, ClickStatus, Point, Prepared},
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub(crate) fn validate_delta(delta_y: i32) -> Result<(), String> {
    // Range comparison deliberately avoids abs()/negation overflow at i32::MIN.
    if delta_y == 0 || !(-600..=600).contains(&delta_y) {
        return Err("delta_y must be a nonzero signed integer in -600..=600 logical pixel scroll request units (positive down)".into());
    }
    Ok(())
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PrepareMacosWindowScrollParams {
    /// Exact retained owned-monitor window binding, never a PID or display ID.
    pub binding: String,
    /// Window-local logical points, top-left origin.
    pub point: Point,
    /// Signed logical pixel scroll request units: positive down; nonzero, abs <= 600.
    #[schemars(range(min = -600, max = 600), extend("not" = {"const": 0}))]
    pub delta_y: i32,
}
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScrollMacosWindowParams {
    pub binding: String,
    /// One-use token from prepare_macos_window_scroll; expires after 10 seconds.
    pub token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PreparedScroll {
    pub delta_y: i32,
    pub token: String,
    pub point: Point,
    pub global: Point,
    pub window: Observation,
    pub expires_in_ms: u64,
}
impl PreparedScroll {
    pub(super) fn new(p: Prepared, delta_y: i32) -> Self {
        Self {
            delta_y,
            token: p.token,
            point: p.point,
            global: p.global,
            window: p.window,
            expires_in_ms: p.expires_in_ms,
        }
    }
    pub(super) fn valid_reply(&self) -> bool {
        validate_delta(self.delta_y).is_ok()
            && Prepared {
                token: self.token.clone(),
                point: self.point,
                global: self.global,
                window: self.window,
                expires_in_ms: self.expires_in_ms,
            }
            .valid_reply()
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScrollResult {
    pub delta_y: i32,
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
impl ScrollResult {
    pub(super) fn new(r: ClickResult, delta_y: i32) -> Self {
        Self {
            delta_y,
            status: r.status,
            action_attempted: r.action_attempted,
            posting_calls: r.posting_calls,
            effects_unconfirmed: r.effects_unconfirmed,
            effect_verified: r.effect_verified,
            point: r.point,
            global: r.global,
            before: r.before,
            after: r.after,
            focus_interference: r.focus_interference,
            detail: r.detail,
        }
    }
    pub(crate) fn successful(&self) -> bool {
        self.status == ClickStatus::Dispatched
    }
    pub(super) fn valid_reply(&self) -> bool {
        validate_delta(self.delta_y).is_ok()
            && ClickResult {
                status: self.status,
                action_attempted: self.action_attempted,
                posting_calls: self.posting_calls,
                effects_unconfirmed: self.effects_unconfirmed,
                effect_verified: self.effect_verified,
                point: self.point,
                global: self.global,
                before: self.before,
                after: self.after,
                focus_interference: self.focus_interference,
                detail: self.detail.clone(),
            }
            .valid_for(1)
    }
}
