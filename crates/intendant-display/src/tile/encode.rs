//! Per-tile BGRA/RGBA encoding for dirty-region tile streaming.
//!
//! D-3 kept this deliberately small: fixed-size square tiles encoded
//! as either raw BGRA or a simple BGRA run-length encoding. D-4 adds
//! lossless WebP as a byte-saving option when it beats both simple
//! encodings.

use super::grid::TileId;
use super::transport::{TileEncoding, TileRecord};
use image::codecs::webp::WebPEncoder;
use image::{ExtendedColorType, ImageEncoder};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TilePixelFormat {
    Bgra,
    Rgba,
}

#[derive(Clone, Copy, Debug)]
pub struct TileSource<'a> {
    pub data: &'a [u8],
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: TilePixelFormat,
    pub tile_size_px: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TileEncodeError {
    InvalidGeometry,
    SourceTooSmall,
    WebpEncode(String),
}

impl std::fmt::Display for TileEncodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidGeometry => write!(f, "invalid tile source geometry"),
            Self::SourceTooSmall => write!(f, "tile source buffer is too small"),
            Self::WebpEncode(e) => write!(f, "lossless WebP tile encode failed: {e}"),
        }
    }
}

impl std::error::Error for TileEncodeError {}

/// Encode one tile. Partial right/bottom edge tiles are padded to a
/// full tile with opaque black pixels so the browser compositor can
/// treat every payload as `tile_size_px * tile_size_px`.
#[allow(dead_code)]
pub fn encode_tile(src: &TileSource<'_>, tile: TileId) -> Result<TileRecord, TileEncodeError> {
    validate_source(src)?;
    let raw = raw_bgra_tile(src, tile)?;
    encode_raw_bgra_payload(tile, raw, src.tile_size_px)
}

pub fn encode_raw_bgra_payload(
    tile: TileId,
    raw: Vec<u8>,
    tile_size_px: u16,
) -> Result<TileRecord, TileEncodeError> {
    let expected = tile_size_px as usize * tile_size_px as usize * 4;
    if tile_size_px == 0 || raw.len() != expected {
        return Err(TileEncodeError::InvalidGeometry);
    }
    // Bounded RLE: the moment the encoding reaches raw size it can no
    // longer win, so stop — noisy tiles (the ones that dominate real
    // content) abort after a fraction of the tile instead of building
    // an up-to-5/4-raw encoding that gets discarded.
    let rle = rle_bgra_bounded(&raw, raw.len());

    let best_len = rle.as_ref().map_or(raw.len(), Vec::len);
    let webp = if should_try_webp_lossless(best_len, raw.len()) {
        match webp_lossless_bgra(&raw, tile_size_px as u32, tile_size_px as u32) {
            Ok(webp) if webp.len() < best_len => Some(webp),
            Ok(_) => None,
            Err(e) => {
                eprintln!("[display/tile] lossless WebP encode skipped: {e}");
                None
            }
        }
    } else {
        None
    };

    // Preference order (unchanged): WebP only when strictly smaller
    // than the best simple encoding; RLE only when strictly smaller
    // than raw; otherwise raw — moved, not cloned.
    let (encoding, payload) = if let Some(webp) = webp {
        (TileEncoding::WebpLossless, webp)
    } else if let Some(rle) = rle {
        (TileEncoding::RleBgra, rle)
    } else {
        (TileEncoding::RawBgra, raw)
    };

    Ok(TileRecord::new(tile.x, tile.y, encoding, payload))
}

pub fn raw_bgra_tile(src: &TileSource<'_>, tile: TileId) -> Result<Vec<u8>, TileEncodeError> {
    validate_source(src)?;
    let ts = src.tile_size_px as usize;

    let start_x = tile.x as u32 * src.tile_size_px as u32;
    let start_y = tile.y as u32 * src.tile_size_px as u32;
    let copy_w = src
        .width
        .saturating_sub(start_x)
        .min(src.tile_size_px as u32) as usize;
    let copy_h = src
        .height
        .saturating_sub(start_y)
        .min(src.tile_size_px as u32) as usize;

    let mut out = vec![0u8; ts * ts * 4];
    // Opaque-black padding is only observable on partial right/bottom
    // edge tiles; interior tiles are fully overwritten below, so the
    // alpha prefill would be pure waste there.
    if copy_w < ts || copy_h < ts {
        for px in out.chunks_exact_mut(4) {
            px[3] = 255;
        }
    }

    for y in 0..copy_h {
        let src_row = (start_y as usize + y) * src.stride as usize + start_x as usize * 4;
        let dst_row = y * ts * 4;
        match src.format {
            TilePixelFormat::Bgra => {
                // One memcpy per row instead of a bounds-checked
                // 4-byte copy per pixel.
                out[dst_row..dst_row + copy_w * 4]
                    .copy_from_slice(&src.data[src_row..src_row + copy_w * 4]);
            }
            TilePixelFormat::Rgba => {
                let src_px = src.data[src_row..src_row + copy_w * 4].chunks_exact(4);
                let dst_px = out[dst_row..dst_row + copy_w * 4].chunks_exact_mut(4);
                for (dst, px) in dst_px.zip(src_px) {
                    dst[0] = px[2];
                    dst[1] = px[1];
                    dst[2] = px[0];
                    dst[3] = px[3];
                }
            }
        }
    }

    Ok(out)
}

/// Encode `[B, G, R, A, run_len]` records. `run_len` is 1..=255.
pub fn rle_bgra(raw_bgra: &[u8]) -> Vec<u8> {
    rle_bgra_bounded(raw_bgra, usize::MAX).unwrap_or_default()
}

/// [`rle_bgra`], aborting with `None` as soon as the encoding reaches
/// `max_len` bytes (at which point it cannot beat an alternative of
/// that size, so finishing it would be wasted work).
fn rle_bgra_bounded(raw_bgra: &[u8], max_len: usize) -> Option<Vec<u8>> {
    if raw_bgra.is_empty() {
        return Some(Vec::new());
    }
    // Every record is 5 bytes and the abort check runs per record, so
    // the output stays within max_len + 5; reserve the worst case the
    // bound allows (5/4 of raw for a run-free tile) so the loop never
    // reallocates.
    let cap = raw_bgra
        .len()
        .saturating_add(raw_bgra.len() / 4)
        .min(max_len.saturating_add(5));
    let mut out = Vec::with_capacity(cap);
    let mut i = 0;
    while i + 4 <= raw_bgra.len() {
        let px = &raw_bgra[i..i + 4];
        let mut run: u8 = 1;
        while run < u8::MAX {
            let next = i + (run as usize) * 4;
            if next + 4 > raw_bgra.len() || &raw_bgra[next..next + 4] != px {
                break;
            }
            run += 1;
        }
        out.extend_from_slice(px);
        out.push(run);
        if out.len() >= max_len {
            return None;
        }
        i += run as usize * 4;
    }
    Some(out)
}

pub fn webp_lossless_bgra(
    raw_bgra: &[u8],
    width: u32,
    height: u32,
) -> Result<Vec<u8>, TileEncodeError> {
    let expected = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or(TileEncodeError::InvalidGeometry)? as usize;
    if expected == 0 || raw_bgra.len() != expected {
        return Err(TileEncodeError::InvalidGeometry);
    }

    let mut rgba = vec![0u8; raw_bgra.len()];
    for (dst, px) in rgba.chunks_exact_mut(4).zip(raw_bgra.chunks_exact(4)) {
        dst[0] = px[2];
        dst[1] = px[1];
        dst[2] = px[0];
        dst[3] = px[3];
    }

    let mut out = Vec::new();
    WebPEncoder::new_lossless(&mut out)
        .write_image(&rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|e| TileEncodeError::WebpEncode(e.to_string()))?;
    Ok(out)
}

fn should_try_webp_lossless(best_len: usize, raw_len: usize) -> bool {
    // Flat UI/background tiles are already tiny after RLE; spending
    // WebP CPU on them is counterproductive. Once the best simple
    // encoding is still a material fraction of raw, lossless WebP can
    // pay for itself on terminal text, icons, and antialiased edges.
    best_len > 1024 && best_len > raw_len / 2
}

fn validate_source(src: &TileSource<'_>) -> Result<(), TileEncodeError> {
    if src.width == 0
        || src.height == 0
        || src.tile_size_px == 0
        || src.stride < src.width.saturating_mul(4)
    {
        return Err(TileEncodeError::InvalidGeometry);
    }
    let needed = (src.height as usize - 1)
        .saturating_mul(src.stride as usize)
        .saturating_add(src.width as usize * 4);
    if src.data.len() < needed {
        return Err(TileEncodeError::SourceTooSmall);
    }
    Ok(())
}
