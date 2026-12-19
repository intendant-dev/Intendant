//! World-space pane geometry (Phase C). Slice 2: an untextured
//! billboarded quad anchored in the scene, drawn through the pane
//! pipeline — the first geometry that runs a real depth compare against
//! the wireframe's written depth, so nodes and edges occlude it (and it
//! them) correctly. Later slices grow this into textured, text-bearing
//! panel surfaces.

use crate::gpu::{GpuFrame, GpuVertex};
use crate::input::HitAction;
use crate::scene::{Vec2, Vec3};
use crate::util::Color;

/// Depth bias for the first layer of surfaces drawn ON a card (meter
/// track, pill backgrounds): proud of the card body so LessEqual can't
/// z-fight it, but behind the text bias (`text_atlas::TEXT_DEPTH_BIAS`,
/// 0.0015) so labels still draw over them.
pub(crate) const PANE_LAYER1_BIAS: f32 = 0.0006;
/// Second on-card layer (a meter's fill quad over its track quad).
pub(crate) const PANE_LAYER2_BIAS: f32 = 0.001;

/// A pane pill's projected screen rect (CSS px) with the action a click
/// dispatches. The scene computes these while laying pills onto a world
/// pane; the HUD pass adopts them into `hit_zones` when the pane
/// replaces the screen panel, so activate()-by-name, a11y hotspots, and
/// rect picking keep working with zero new dispatch vocabulary.
pub(crate) struct PaneZone {
    pub(crate) x: f32,
    pub(crate) y: f32,
    pub(crate) w: f32,
    pub(crate) h: f32,
    pub(crate) action: HitAction,
}

/// A pane's world geometry registered for raycast picking — the 3D
/// counterpart of `ProjectedNode` (which carries screen-space pick
/// anchors for nodes). The scene pushes one alongside each emitted quad;
/// `input::pick_pane` intersects pointer rays with them.
pub(crate) struct PaneTarget {
    pub(crate) id: String,
    pub(crate) anchor: Vec3,
    pub(crate) right: Vec3,
    pub(crate) up: Vec3,
    pub(crate) half_w: f32,
    pub(crate) half_h: f32,
}

/// Ray-vs-pane intersection: the distance along `dir` where the ray
/// pierces the pane's rectangle, or None on a miss, a parallel ray, or a
/// pane behind the ray. The near cutoff mirrors `Camera::project_depth`'s
/// cull, so a pane the projector refuses to draw can't be picked either.
pub(crate) fn ray_hit(target: &PaneTarget, origin: Vec3, dir: Vec3) -> Option<f32> {
    let normal = target.right.cross(target.up);
    let denom = dir.dot(normal);
    if denom.abs() < 1e-6 {
        return None;
    }
    let t = (target.anchor - origin).dot(normal) / denom;
    if t <= 0.12 {
        return None;
    }
    let local = (origin + dir * t) - target.anchor;
    (local.dot(target.right).abs() <= target.half_w && local.dot(target.up).abs() <= target.half_h)
        .then_some(t)
}

/// Append one camera-facing quad centered on `anchor`, spanned by the
/// camera basis (`right`, `up`). Corners project independently and keep
/// their own clip depth, so a pane at an angle to the view still sorts
/// per-pixel against the scene. A pane with any corner culled is skipped
/// whole — a partially projected billboard warps unpredictably near the
/// frustum edge. `depth_bias` is subtracted per corner: 0.0 for a card
/// body, a `PANE_LAYER*_BIAS` for quads layered on one (meter bars,
/// pill backgrounds), mirroring the text pass's bias so coplanar layers
/// stack deterministically. Returns whether the pane was emitted.
#[allow(clippy::too_many_arguments)]
pub(crate) fn add_world_pane(
    frame: &mut GpuFrame,
    project: &mut impl FnMut(Vec3) -> Option<(Vec2, f32, f32)>,
    right: Vec3,
    up: Vec3,
    anchor: Vec3,
    half_w: f32,
    half_h: f32,
    color: Color,
    depth_bias: f32,
) -> bool {
    let corners = [
        anchor - right * half_w - up * half_h,
        anchor + right * half_w - up * half_h,
        anchor + right * half_w + up * half_h,
        anchor - right * half_w + up * half_h,
    ];
    let mut projected = [(Vec2::new(0.0, 0.0), 0.0f32); 4];
    for (slot, corner) in projected.iter_mut().zip(corners) {
        match project(corner) {
            Some((ndc, _cue, depth)) => *slot = (ndc, depth),
            None => return false,
        }
    }
    let [bl, br, tr, tl] = projected;
    let rgba: [f32; 4] = color.into();
    for (ndc, depth) in [bl, br, tr, bl, tr, tl] {
        frame.pane_vertices.push(GpuVertex {
            pos: [ndc.x, ndc.y],
            depth: depth - depth_bias,
            color: rgba,
        });
    }
    true
}
