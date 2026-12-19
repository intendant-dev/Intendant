//! Tile grid: maps arbitrary screen rectangles to a fixed-size tile
//! coordinate set.
//!
//! The grid is always *square tiles* of [`TileGrid::tile_size_px`]
//! pixels (default 64). The grid covers the full screen — for screens
//! whose dimensions aren't an exact multiple of the tile size, the
//! grid extends one tile past the screen edge and partial tiles at
//! the right/bottom edges are encoded with the same padded dimensions
//! (the encoder pads, the renderer crops).
//!
//! ## Over-detection by design
//!
//! A rect that crosses tile boundaries (which is almost every rect)
//! marks every tile it touches as dirty. A 1-pixel rect at coord
//! `(63, 63)` with `tile_size = 64` marks tile `(0, 0)` as dirty,
//! not tile `(0, 0)` and `(1, 1)` — but a 2-pixel rect crossing the
//! boundary marks all four neighboring tiles. This is intentional:
//! the encoder always works at tile granularity, and the resulting
//! marginal over-encoding is cheaper than per-pixel dirty tracking.
//!
//! ## Bounded by screen, not by infinity
//!
//! Rects with negative coordinates or extending past the screen
//! bounds are clamped to the on-screen area before partitioning.
//! Rects entirely off-screen produce no dirty tiles. Rects with
//! zero area (`is_empty()`) produce no dirty tiles.

use super::super::capture::damage::Rect;
use std::collections::BTreeSet;

/// Identifies one tile in the grid as `(tile_x, tile_y)` (grid coords,
/// not pixel coords). Comparable + ordered for deterministic iteration
/// in tests and trace output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TileId {
    pub x: u16,
    pub y: u16,
}

impl TileId {
    pub fn new(x: u16, y: u16) -> Self {
        Self { x, y }
    }
}

/// Fixed-size square tile grid covering a screen of given dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TileGrid {
    pub tile_size_px: u16,
    /// Number of tiles horizontally. Computed as
    /// `ceil(screen_w / tile_size_px)` so the grid always covers the
    /// full screen.
    pub width_tiles: u16,
    /// Number of tiles vertically. Computed analogously.
    pub height_tiles: u16,
    /// Screen width in pixels — kept for clamping rects to the
    /// on-screen area.
    pub screen_w_px: u32,
    /// Screen height in pixels.
    pub screen_h_px: u32,
}

impl TileGrid {
    /// Construct a grid covering the given screen with the given tile
    /// size. Tile size must be > 0; screen dimensions must be > 0.
    /// Returns `None` for invalid input.
    pub fn new(screen_w_px: u32, screen_h_px: u32, tile_size_px: u16) -> Option<Self> {
        if tile_size_px == 0 || screen_w_px == 0 || screen_h_px == 0 {
            return None;
        }
        let ts = tile_size_px as u32;
        // ceil-div without overflow risk for plausible screen sizes
        // (max 64K × 64K still fits in u32 with 1px tiles).
        let width_tiles = screen_w_px.div_ceil(ts) as u16;
        let height_tiles = screen_h_px.div_ceil(ts) as u16;
        Some(Self {
            tile_size_px,
            width_tiles,
            height_tiles,
            screen_w_px,
            screen_h_px,
        })
    }

    /// Total tile count. Useful for computing dirty fraction.
    pub fn total_tiles(&self) -> usize {
        self.width_tiles as usize * self.height_tiles as usize
    }

    /// Map an arbitrary set of dirty rects into the set of tiles they
    /// overlap. Idempotent and deterministic — same input always
    /// produces the same `BTreeSet`. Off-screen and empty rects
    /// contribute nothing.
    pub fn dirty_tiles(&self, rects: &[Rect]) -> BTreeSet<TileId> {
        let mut out = BTreeSet::new();
        for r in rects {
            self.add_rect_tiles(r, &mut out);
        }
        out
    }

    /// Compute the dirty fraction as `dirty_count / total_tiles`,
    /// in `[0.0, 1.0]`.
    pub fn dirty_fraction(&self, dirty_count: usize) -> f32 {
        let total = self.total_tiles();
        if total == 0 {
            return 0.0;
        }
        let ratio = dirty_count as f32 / total as f32;
        // Clamp because the caller might sum overlapping per-rect
        // counts before passing in (the API doesn't enforce uniqueness).
        ratio.clamp(0.0, 1.0)
    }

    /// Add the tile coordinates of one rect to the output set.
    fn add_rect_tiles(&self, r: &Rect, out: &mut BTreeSet<TileId>) {
        if r.is_empty() {
            return;
        }

        // Clamp to on-screen area. We do this in i64 to avoid
        // signed/unsigned mishaps when a rect has negative coordinates.
        let rx0 = r.x as i64;
        let ry0 = r.y as i64;
        let rx1 = rx0 + r.width as i64;
        let ry1 = ry0 + r.height as i64;
        let sw = self.screen_w_px as i64;
        let sh = self.screen_h_px as i64;

        // Intersect with screen rect [0, sw) × [0, sh).
        let x0 = rx0.max(0);
        let y0 = ry0.max(0);
        let x1 = rx1.min(sw);
        let y1 = ry1.min(sh);

        // Entirely off-screen or zero-area after clamp.
        if x0 >= x1 || y0 >= y1 {
            return;
        }

        let ts = self.tile_size_px as i64;
        let tile_x0 = (x0 / ts) as u16;
        let tile_y0 = (y0 / ts) as u16;
        // Inclusive last tile: ceil-div of x1 by ts, minus 1.
        // x1 > x0 ≥ 0 here, so (x1 - 1) / ts is safe.
        let tile_x1 = ((x1 - 1) / ts) as u16;
        let tile_y1 = ((y1 - 1) / ts) as u16;

        for ty in tile_y0..=tile_y1 {
            for tx in tile_x0..=tile_x1 {
                out.insert(TileId::new(tx, ty));
            }
        }
    }
}
