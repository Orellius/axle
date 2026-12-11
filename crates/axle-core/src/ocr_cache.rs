//! Incremental Vision OCR cache, dirty-rect geometry, RGBA/BGRA tile-diff fallback, and
//! Ghost Display placement geometry. Pure Rust — no macOS calls — so everything here is
//! unit-tested deterministically without grants, displays, or GUI windows.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::custom;
use crate::node::Rect;

/// Default glyph-safe padding added around every dirty rect (window points).
pub const DEFAULT_GLYPH_PAD_PT: f64 = 8.0;
/// Default gap threshold below which nearby dirty rects merge into one crop (window points).
pub const DEFAULT_MERGE_GAP_PT: f64 = 12.0;
/// Default dirty coverage threshold strictly above which full-frame OCR replaces incremental crops.
pub const DEFAULT_FULL_OCR_THRESHOLD: f64 = 0.50;
/// Default maximum number of dirty crops emitted for one incremental pass.
pub const DEFAULT_MAX_CROPS: usize = 8;
/// Default pixel tile size for the RGBA/BGRA pixel-diff fallback.
pub const DEFAULT_DIFF_TILE_PX: u32 = 16;

/// Tuning parameters for dirty-rect normalization and full-vs-incremental selection.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DirtyConfig {
    /// Padding around each dirty rect in window points so glyphs near boundaries are never clipped.
    pub glyph_pad_pt: f64,
    /// Two dirty rects within this distance (horizontal AND vertical) merge into one bounding crop.
    pub merge_gap_pt: f64,
    /// Coverage ratio (`dirty_area / bounds_area`) strictly above this triggers full-frame OCR.
    pub full_ocr_coverage_threshold: f64,
    /// Hard cap on the number of crops returned by [`normalize_dirty_rects`].
    pub max_crops: usize,
}

impl Default for DirtyConfig {
    fn default() -> Self {
        DirtyConfig {
            glyph_pad_pt: DEFAULT_GLYPH_PAD_PT,
            merge_gap_pt: DEFAULT_MERGE_GAP_PT,
            full_ocr_coverage_threshold: DEFAULT_FULL_OCR_THRESHOLD,
            max_crops: DEFAULT_MAX_CROPS,
        }
    }
}

fn finite_non_empty(r: &Rect) -> bool {
    r.x.is_finite() && r.y.is_finite() && r.w.is_finite() && r.h.is_finite() && r.w > 0.0 && r.h > 0.0
}

/// Intersection of `a` and `b`, or `None` if disjoint/empty.
pub fn intersect_rect(a: &Rect, b: &Rect) -> Option<Rect> {
    if !finite_non_empty(a) || !finite_non_empty(b) {
        return None;
    }
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    if x1 > x0 && y1 > y0 {
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

/// Whether `a` and `b` have strictly positive overlap area.
pub fn rects_intersect(a: &Rect, b: &Rect) -> bool {
    intersect_rect(a, b).is_some()
}

/// Bounding union of `a` and `b`.
pub fn union_rect(a: &Rect, b: &Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = (a.x + a.w).max(b.x + b.w);
    let y1 = (a.y + a.h).max(b.y + b.h);
    Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0))
}

fn close_or_overlapping(a: &Rect, b: &Rect, gap: f64) -> bool {
    a.x - gap <= b.x + b.w && b.x - gap <= a.x + a.w && a.y - gap <= b.y + b.h && b.y - gap <= a.y + a.h
}

fn merge_and_cap_rects(mut rects: Vec<Rect>, gap: f64, max_crops: usize) -> Vec<Rect> {
    if rects.is_empty() {
        return vec![];
    }
    let gap = gap.max(0.0);
    let max_crops = max_crops.max(1);

    // Fixed-point merge of overlapping / within-gap rectangles.
    let mut changed = true;
    while changed {
        changed = false;
        let mut i = 0;
        while i < rects.len() {
            let mut j = i + 1;
            while j < rects.len() {
                if close_or_overlapping(&rects[i], &rects[j], gap) {
                    rects[i] = union_rect(&rects[i], &rects[j]);
                    rects.swap_remove(j);
                    changed = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }

    // Cap crop count by merging the pair that increases total bounding area the least.
    while rects.len() > max_crops {
        let mut best: Option<(usize, usize, f64)> = None;
        for i in 0..rects.len() {
            let ai = rects[i].w * rects[i].h;
            for j in (i + 1)..rects.len() {
                let aj = rects[j].w * rects[j].h;
                let u = union_rect(&rects[i], &rects[j]);
                let extra = u.w * u.h - ai - aj;
                if best.is_none_or(|(_, _, be)| extra < be) {
                    best = Some((i, j, extra));
                }
            }
        }
        let Some((i, j, _)) = best else { break };
        rects[i] = union_rect(&rects[i], &rects[j]);
        rects.swap_remove(j);
    }

    rects.sort_by_key(|a| (a.y as i64, a.x as i64, a.w as i64, a.h as i64));
    rects
}

/// Normalize raw dirty rectangles (window points) against `bounds`:
/// 1. Discard non-finite, empty, or out-of-bounds rectangles.
/// 2. Clip to `bounds`, pad outward by `cfg.glyph_pad_pt` (snapped to integer point bounds),
///    and re-clip to `bounds`.
/// 3. Iteratively merge overlapping or adjacent rectangles within `cfg.merge_gap_pt`.
/// 4. If more than `cfg.max_crops` remain, greedily merge the pair adding the smallest area.
/// 5. Sort deterministically in reading order `(y, x)`.
pub fn normalize_dirty_rects(raw: &[Rect], bounds: Rect, cfg: &DirtyConfig) -> Vec<Rect> {
    if !finite_non_empty(&bounds) || raw.is_empty() {
        return vec![];
    }
    let pad = cfg.glyph_pad_pt.max(0.0);
    let bx0 = bounds.x;
    let by0 = bounds.y;
    let bx1 = bounds.x + bounds.w;
    let by1 = bounds.y + bounds.h;

    let mut rects: Vec<Rect> = Vec::with_capacity(raw.len());
    for r in raw {
        let Some(clipped) = intersect_rect(r, &bounds) else {
            continue;
        };
        let x0 = (clipped.x - pad).floor().max(bx0);
        let y0 = (clipped.y - pad).floor().max(by0);
        let x1 = (clipped.x + clipped.w + pad).ceil().min(bx1);
        let y1 = (clipped.y + clipped.h + pad).ceil().min(by1);
        if x1 > x0 && y1 > y0 {
            rects.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
        }
    }
    merge_and_cap_rects(rects, cfg.merge_gap_pt, cfg.max_crops)
}

/// Bounding envelope of a cached text box covering both its line `frame` and all `words`.
fn box_envelope(b: &CachedTextBox) -> Option<Rect> {
    let mut env = finite_non_empty(&b.frame).then_some(b.frame);
    for w in &b.words {
        if finite_non_empty(w) {
            env = Some(match env {
                Some(cur) => union_rect(&cur, w),
                None => *w,
            });
        }
    }
    env
}

fn snap_pad_clipped(r: Rect, pad: f64, bounds: Rect) -> Option<Rect> {
    let bx0 = bounds.x;
    let by0 = bounds.y;
    let bx1 = bounds.x + bounds.w;
    let by1 = bounds.y + bounds.h;
    let x0 = (r.x - pad).floor().max(bx0);
    let y0 = (r.y - pad).floor().max(by0);
    let x1 = (r.x + r.w + pad).ceil().min(bx1);
    let y1 = (r.y + r.h + pad).ceil().min(by1);
    (x1 > x0 && y1 > y0).then_some(Rect::new(x0, y0, x1 - x0, y1 - y0))
}

/// Expand each rectangle in `rects` to the bounding union of every cached text box envelope
/// (`frame` + `words`) intersecting it, iterating to a bounded fixed point so adjacent or
/// overlapping boxes on the same line are never sliced mid-word.
fn expand_rects_to_envelopes(
    rects: &[Rect],
    envelopes: &[Rect],
    bounds: Rect,
    extra_pad: f64,
) -> Vec<Rect> {
    const MAX_ITERS: usize = 8;
    let mut out: Vec<Rect> = rects.iter().filter_map(|r| intersect_rect(r, &bounds)).collect();
    if envelopes.is_empty() || out.is_empty() {
        return out;
    }
    for r in &mut out {
        for _ in 0..MAX_ITERS {
            let mut grown = *r;
            let mut grew = false;
            for env in envelopes {
                if rects_intersect(&grown, env) {
                    let target = if extra_pad > 0.0 {
                        snap_pad_clipped(*env, extra_pad, bounds).unwrap_or(*env)
                    } else {
                        *env
                    };
                    let u = union_rect(&grown, &target);
                    if u != grown {
                        grown = u;
                        grew = true;
                    }
                }
            }
            *r = grown;
            if !grew {
                break;
            }
        }
    }
    out
}

/// Plan box-aware incremental OCR crops for `raw` dirty rectangles against `cached_boxes`:
/// 1. Expand each valid dirty rect to the fixed-point bounding union of every cached text box
///    (`frame` and `words`) intersecting it — preventing mid-line / mid-word slicing when only
///    part of a line changed pixels (e.g. `"Device: Desktop"` -> `"Device: Tablet"`).
/// 2. Apply standard glyph padding, clipping, gap merging, and `max_crops` capping via
///    [`normalize_dirty_rects`].
/// 3. Perform a bounded post-pad enclosure pass so any neighboring cached box touched by padding
///    or merging is enclosed whole (never partially clipped or orphaned on eviction), re-merging
///    any crops that meet after enclosure.
pub fn plan_dirty_crops(
    raw: &[Rect],
    cached_boxes: &[CachedTextBox],
    bounds: Rect,
    cfg: &DirtyConfig,
) -> Vec<Rect> {
    if !finite_non_empty(&bounds) || raw.is_empty() {
        return vec![];
    }
    let envelopes: Vec<Rect> = cached_boxes
        .iter()
        .filter_map(box_envelope)
        .filter_map(|r| intersect_rect(&r, &bounds))
        .collect();

    // Phase 1: pre-pad expansion around every cached line/word box intersecting raw dirty rects.
    let pre_expanded = expand_rects_to_envelopes(raw, &envelopes, bounds, 0.0);
    if pre_expanded.is_empty() {
        return vec![];
    }

    // Phase 2: glyph padding, clipping, merging, and crop-count capping.
    let mut crops = normalize_dirty_rects(&pre_expanded, bounds, cfg);
    if crops.is_empty() || envelopes.is_empty() {
        return crops;
    }

    // Phase 3: ensure padded/merged crops fully enclose every intersecting cached box without
    // cascading full glyph padding across distant rows (use at most 2 pt antialias clearance).
    const MAX_POST_ITERS: usize = 8;
    let post_pad = cfg.glyph_pad_pt.clamp(0.0, 2.0);
    for _ in 0..MAX_POST_ITERS {
        let enclosed = expand_rects_to_envelopes(&crops, &envelopes, bounds, post_pad);
        let merged = merge_and_cap_rects(enclosed, cfg.merge_gap_pt, cfg.max_crops);
        if merged == crops {
            break;
        }
        crops = merged;
    }
    crops
}

/// Exact geometric union area of `rects` clipped to `bounds`, via x-coordinate sweep-line.
/// Handles overlapping rectangles without double-counting.
pub fn union_area(rects: &[Rect], bounds: Rect) -> f64 {
    if !finite_non_empty(&bounds) || rects.is_empty() {
        return 0.0;
    }
    let clipped: Vec<Rect> = rects.iter().filter_map(|r| intersect_rect(r, &bounds)).collect();
    if clipped.is_empty() {
        return 0.0;
    }
    let mut xs: Vec<f64> = Vec::with_capacity(clipped.len() * 2);
    for r in &clipped {
        xs.push(r.x);
        xs.push(r.x + r.w);
    }
    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup_by(|a, b| (*a - *b).abs() <= 1e-9);

    let mut total = 0.0;
    let mut ys: Vec<(f64, f64)> = Vec::new();
    for pair in xs.windows(2) {
        let (x0, x1) = (pair[0], pair[1]);
        let dx = x1 - x0;
        if dx <= 0.0 {
            continue;
        }
        let mid = 0.5 * (x0 + x1);
        ys.clear();
        for r in &clipped {
            if r.x <= mid && mid < r.x + r.w {
                ys.push((r.y, r.y + r.h));
            }
        }
        if ys.is_empty() {
            continue;
        }
        ys.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
        let mut covered_y = 0.0;
        let (mut cur0, mut cur1) = ys[0];
        for &(y0, y1) in &ys[1..] {
            if y0 <= cur1 {
                cur1 = cur1.max(y1);
            } else {
                covered_y += cur1 - cur0;
                cur0 = y0;
                cur1 = y1;
            }
        }
        covered_y += cur1 - cur0;
        total += dx * covered_y;
    }
    total
}

/// Fraction of `bounds` covered by the union of `rects`, in `0.0..=1.0`.
pub fn coverage_ratio(rects: &[Rect], bounds: Rect) -> f64 {
    if !finite_non_empty(&bounds) || rects.is_empty() {
        return 0.0;
    }
    let area = bounds.w * bounds.h;
    (union_area(rects, bounds) / area).clamp(0.0, 1.0)
}

/// Whether `dirty` covers strictly more than `cfg.full_ocr_coverage_threshold` of `bounds`.
pub fn should_full_ocr(dirty: &[Rect], bounds: Rect, cfg: &DirtyConfig) -> bool {
    coverage_ratio(dirty, bounds) > cfg.full_ocr_coverage_threshold
}

// ---------- Tile-based pixel-diff fallback (for Metal / Qt windows) ----------

/// FNV-1a 64-bit hash of every `tile_px × tile_px` tile in a 4-bpp RGBA or BGRA buffer.
/// Compares only the active `width_px * 4` bytes per row, ignoring CoreVideo `bytes_per_row`
/// stride padding so uninitialized IOSurface padding bytes never cause false dirty rects.
/// Returns `(tile_hashes, tile_cols)`.
pub fn hash_rgba_tiles(
    buf: &[u8],
    width_px: u32,
    height_px: u32,
    bytes_per_row: usize,
    tile_px: u32,
) -> (Vec<u64>, usize) {
    let w = width_px as usize;
    let h = height_px as usize;
    let tile = tile_px.max(1) as usize;
    if w == 0 || h == 0 || bytes_per_row < w * 4 {
        return (vec![], 0);
    }
    let needed = (h - 1) * bytes_per_row + w * 4;
    if buf.len() < needed {
        return (vec![], 0);
    }
    let cols = w.div_ceil(tile);
    let rows = h.div_ceil(tile);
    let mut out = Vec::with_capacity(cols * rows);
    for ty in (0..h).step_by(tile) {
        let y_end = (ty + tile).min(h);
        for tx in (0..w).step_by(tile) {
            let x_end = (tx + tile).min(w);
            let mut hsh: u64 = 0xcbf2_9ce4_8422_2325;
            for y in ty..y_end {
                let row_start = y * bytes_per_row;
                let slice = &buf[row_start + tx * 4..row_start + x_end * 4];
                for &b in slice {
                    hsh ^= b as u64;
                    hsh = hsh.wrapping_mul(0x0100_0000_01b3);
                }
            }
            out.push(hsh);
        }
    }
    (out, cols)
}

/// Convert changed tile hashes into 8-connected dirty rectangles in window points.
pub fn dirty_rects_from_tile_hashes(
    prev_hashes: &[u64],
    curr_hashes: &[u64],
    cols: usize,
    width_px: u32,
    height_px: u32,
    scale: f64,
    tile_px: u32,
) -> Vec<Rect> {
    if width_px == 0 || height_px == 0 || cols == 0 {
        return vec![];
    }
    let s = if scale.is_finite() && scale > 0.05 {
        scale
    } else {
        1.0
    };
    let bounds = Rect::new(0.0, 0.0, width_px as f64 / s, height_px as f64 / s);
    if prev_hashes.len() != curr_hashes.len() {
        return vec![bounds];
    }
    let changed = custom::changed_tiles(prev_hashes, curr_hashes);
    if changed.is_empty() {
        return vec![];
    }
    let tile_pt = tile_px.max(1) as f64 / s;
    custom::tile_groups(&changed, cols, tile_pt, (0.0, 0.0), bounds)
}

/// Tile-based pixel-diff fallback for windows where ScreenCaptureKit does not emit
/// `SCStreamFrameInfoDirtyRects` (common on Metal/Qt surfaces such as Roblox Studio).
/// Works on both RGBA8 and BGRA8 4-byte-per-pixel buffers; compares only active pixels
/// (`width_px * 4` per row) so `bytes_per_row` padding is ignored.
/// Returns dirty rectangles in window points (`pixel / scale`).
pub fn compute_dirty_rects_from_rgba(
    prev: &[u8],
    curr: &[u8],
    width_px: u32,
    height_px: u32,
    bytes_per_row: usize,
    scale: f64,
    tile_px: u32,
) -> Vec<Rect> {
    let w = width_px as usize;
    let h = height_px as usize;
    let tile = tile_px.max(1) as usize;
    if w == 0 || h == 0 || bytes_per_row < w * 4 {
        return vec![];
    }
    let s = if scale.is_finite() && scale > 0.05 {
        scale
    } else {
        1.0
    };
    let bounds = Rect::new(0.0, 0.0, w as f64 / s, h as f64 / s);
    let needed = (h - 1) * bytes_per_row + w * 4;
    if curr.len() < needed {
        return vec![];
    }
    if prev.len() < needed || prev.len() != curr.len() {
        return vec![bounds];
    }
    let cols = w.div_ceil(tile);
    let mut changed = Vec::new();
    for (tr, ty) in (0..h).step_by(tile).enumerate() {
        let y_end = (ty + tile).min(h);
        for (tc, tx) in (0..w).step_by(tile).enumerate() {
            let x_end = (tx + tile).min(w);
            let mut differs = false;
            for y in ty..y_end {
                let row_start = y * bytes_per_row;
                let a = &prev[row_start + tx * 4..row_start + x_end * 4];
                let b = &curr[row_start + tx * 4..row_start + x_end * 4];
                if a != b {
                    differs = true;
                    break;
                }
            }
            if differs {
                changed.push(tr * cols + tc);
            }
        }
    }
    if changed.is_empty() {
        return vec![];
    }
    let tile_pt = tile as f64 / s;
    custom::tile_groups(&changed, cols, tile_pt, (0.0, 0.0), bounds)
}

// ---------- Incremental OCR Cache ----------

/// Cache key: `(window_id, width_pt, height_pt, scale)`, quantized to 0.1 pt and 0.01× scale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OcrCacheKey {
    pub window_id: u32,
    pub width_tenths: u32,
    pub height_tenths: u32,
    pub scale_hundredths: u32,
}

impl OcrCacheKey {
    pub fn new(window_id: u32, width_pt: f64, height_pt: f64, scale: f64) -> Self {
        let q = |v: f64, factor: f64| -> u32 {
            if v.is_finite() && v > 0.0 {
                (v * factor).round().clamp(1.0, u32::MAX as f64) as u32
            } else {
                0
            }
        };
        OcrCacheKey {
            window_id,
            width_tenths: q(width_pt, 10.0),
            height_tenths: q(height_pt, 10.0),
            scale_hundredths: q(scale, 100.0),
        }
    }

    pub fn width_pt(&self) -> f64 {
        self.width_tenths as f64 / 10.0
    }

    pub fn height_pt(&self) -> f64 {
        self.height_tenths as f64 / 10.0
    }

    pub fn scale(&self) -> f64 {
        self.scale_hundredths as f64 / 100.0
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0.0, 0.0, self.width_pt(), self.height_pt())
    }
}

/// A single OCR text box stored in full-window coordinates (window points, top-left origin).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CachedTextBox {
    pub text: String,
    pub confidence: f32,
    pub frame: Rect,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<Rect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub popup: Option<u32>,
}

/// Remap a rectangle in crop-local top-left points into full-window top-left points.
pub fn remap_crop_box(crop_rect: Rect, local_box: Rect) -> Rect {
    Rect::new(
        (crop_rect.x + local_box.x).round(),
        (crop_rect.y + local_box.y).round(),
        local_box.w.round(),
        local_box.h.round(),
    )
}

/// Remap a Vision normalized bounding box (bottom-left origin, `[0, 1]`) detected inside
/// `crop_rect` (full-window top-left points) into full-window top-left points.
pub fn remap_vision_normalized(
    crop_rect: Rect,
    norm_x: f64,
    norm_y: f64,
    norm_w: f64,
    norm_h: f64,
) -> Rect {
    let x = crop_rect.x + norm_x * crop_rect.w;
    let y = crop_rect.y + (1.0 - norm_y - norm_h) * crop_rect.h;
    Rect::new(
        x.round(),
        y.round(),
        (norm_w * crop_rect.w).round(),
        (norm_h * crop_rect.h).round(),
    )
}

/// Remap a batch of crop-local [`CachedTextBox`] items back into full-window coordinates.
pub fn remap_crop_boxes(crop_rect: Rect, local_boxes: Vec<CachedTextBox>) -> Vec<CachedTextBox> {
    local_boxes
        .into_iter()
        .map(|mut b| {
            b.frame = remap_crop_box(crop_rect, b.frame);
            b.words = b
                .words
                .into_iter()
                .map(|w| remap_crop_box(crop_rect, w))
                .collect();
            b
        })
        .collect()
}

fn norm_tokens(s: &str) -> Vec<String> {
    s.split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase())
        .filter(|w| !w.is_empty())
        .collect()
}

fn overlap_area(a: &Rect, b: &Rect) -> f64 {
    intersect_rect(a, b).map_or(0.0, |r| r.w * r.h)
}

/// Sort boxes in reading order (rows grouped in 6-pt bands top-to-bottom, then left-to-right).
pub fn sort_reading_order(boxes: &mut [CachedTextBox]) {
    boxes.sort_by(|a, b| {
        (
            (a.frame.y / 6.0).round() as i64,
            a.frame.x as i64,
            a.text.as_str(),
        )
            .cmp(&(
                (b.frame.y / 6.0).round() as i64,
                b.frame.x as i64,
                b.text.as_str(),
            ))
    });
}

/// Deduplicate text boxes across overlapping crops or dirty-rect boundaries.
/// Earlier boxes in `boxes` win on tie (pass fresh boxes before retained cached boxes so
/// new detections supersede stale boundary remnants).
pub fn dedupe_boxes(boxes: Vec<CachedTextBox>) -> Vec<CachedTextBox> {
    let mut out: Vec<CachedTextBox> = Vec::with_capacity(boxes.len());
    let mut out_tokens: Vec<Vec<String>> = Vec::with_capacity(boxes.len());
    for b in boxes {
        let tok = norm_tokens(&b.text);
        let b_area = (b.frame.w * b.frame.h).max(1.0);
        let (bcx, bcy) = b.frame.center();
        let is_dup = out.iter().zip(&out_tokens).any(|(o, ot)| {
            if o.popup != b.popup {
                return false;
            }
            let same_text = if !tok.is_empty() && !ot.is_empty() {
                *ot == tok
            } else {
                o.text.trim().eq_ignore_ascii_case(b.text.trim())
            };
            if !same_text {
                return false;
            }
            let min_area = b_area.min((o.frame.w * o.frame.h).max(1.0));
            let ov = overlap_area(&o.frame, &b.frame);
            if ov >= 0.40 * min_area {
                return true;
            }
            let (ocx, ocy) = o.frame.center();
            (ocx - bcx).abs() <= 6.0 && (ocy - bcy).abs() <= 6.0
        });
        if !is_dup {
            out.push(b);
            out_tokens.push(tok);
        }
    }
    sort_reading_order(&mut out);
    out
}

/// Cumulative cache hit and dirty-area savings metrics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct OcrCacheStats {
    pub total_queries: u64,
    /// Queries served directly from cache with 0 Vision OCR calls.
    pub full_hits: u64,
    /// Queries served by OCRing only dirty crops and merging with cached boxes.
    pub incremental_hits: u64,
    /// Queries that fell back to full-frame OCR (cold cache, resize/scale change, or high coverage).
    pub full_misses: u64,
    /// Total number of dirty crops sent to Vision OCR during incremental passes.
    pub dirty_crops_run: u64,
    /// Cumulative window area (pt^2) across all completed queries.
    pub total_window_area_pt2: f64,
    /// Cumulative area (pt^2) actually sent to Vision OCR.
    pub ocr_area_pt2: f64,
}

impl OcrCacheStats {
    /// Fraction of total window area skipped via caching & incremental crops (`0.0..=1.0`).
    pub fn area_savings_ratio(&self) -> f64 {
        if self.total_window_area_pt2 <= 0.0 {
            return 0.0;
        }
        (1.0 - self.ocr_area_pt2 / self.total_window_area_pt2).clamp(0.0, 1.0)
    }

    /// Fraction of queries that avoided full-frame OCR (`(full_hits + incremental_hits) / total_queries`).
    pub fn hit_ratio(&self) -> f64 {
        if self.total_queries == 0 {
            return 0.0;
        }
        (self.full_hits + self.incremental_hits) as f64 / self.total_queries as f64
    }
}

/// Why [`OcrCache::plan`] requested a full-frame OCR instead of a cache hit or incremental crop.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FullOcrReason {
    ColdCache,
    GeometryChanged,
    WordsRequired,
    AccuracyRequired,
    CoverageExceeded { coverage: f64 },
    Forced,
}

impl FullOcrReason {
    pub fn label(&self) -> &'static str {
        match self {
            FullOcrReason::ColdCache => "cold_cache",
            FullOcrReason::GeometryChanged => "geometry_changed",
            FullOcrReason::WordsRequired => "words_required",
            FullOcrReason::AccuracyRequired => "accuracy_required",
            FullOcrReason::CoverageExceeded { .. } => "coverage_exceeded",
            FullOcrReason::Forced => "forced",
        }
    }
}

/// Execution plan returned by [`OcrCache::plan`].
#[derive(Clone, Debug, PartialEq)]
pub enum OcrPlan {
    /// No dirty regions since the cached generation; caller needs 0 Vision OCR calls.
    CacheHit {
        generation: u64,
        boxes: Vec<CachedTextBox>,
    },
    /// Only `dirty_crops` need Vision OCR; caller should then invoke [`OcrCache::apply_incremental`].
    Incremental { dirty_crops: Vec<Rect>, coverage: f64 },
    /// Caller should perform full-frame OCR and invoke [`OcrCache::put_full`].
    FullFrame { reason: FullOcrReason },
}

#[derive(Clone, Debug)]
struct CacheEntry {
    key: OcrCacheKey,
    generation: u64,
    has_words: bool,
    /// True when the cached lines were recognized with accurate (non-fast) Vision mode.
    accurate: bool,
    boxes: Vec<CachedTextBox>,
    last_touch: u64,
}

/// Bounded LRU incremental OCR cache keyed by `(window_id, width_pt, height_pt, scale)`.
#[derive(Clone, Debug)]
pub struct OcrCache {
    max_windows: usize,
    config: DirtyConfig,
    entries: HashMap<u32, CacheEntry>,
    touch_seq: u64,
    stats: OcrCacheStats,
}

impl Default for OcrCache {
    fn default() -> Self {
        Self::new(16, DirtyConfig::default())
    }
}

impl OcrCache {
    pub fn new(max_windows: usize, config: DirtyConfig) -> Self {
        OcrCache {
            max_windows: max_windows.max(1),
            config,
            entries: HashMap::new(),
            touch_seq: 0,
            stats: OcrCacheStats::default(),
        }
    }

    pub fn config(&self) -> DirtyConfig {
        self.config
    }

    pub fn stats(&self) -> OcrCacheStats {
        self.stats
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Last cached frame generation for `window_id`, if present.
    pub fn cached_generation(&self, window_id: u32) -> Option<u64> {
        self.entries.get(&window_id).map(|e| e.generation)
    }

    /// Cached key for `window_id`, if present.
    pub fn cached_key(&self, window_id: u32) -> Option<OcrCacheKey> {
        self.entries.get(&window_id).map(|e| e.key)
    }

    /// Drop any cached OCR data for `window_id` (e.g. when a window moves across displays or closes).
    pub fn invalidate_window(&mut self, window_id: u32) -> bool {
        self.entries.remove(&window_id).is_some()
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    fn next_touch(&mut self) -> u64 {
        self.touch_seq = self.touch_seq.wrapping_add(1);
        self.touch_seq
    }

    fn evict_if_needed(&mut self, incoming_window_id: u32) {
        if self.entries.contains_key(&incoming_window_id) {
            return;
        }
        while self.entries.len() >= self.max_windows {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_touch)
                .map(|(&k, _)| k);
            if let Some(k) = oldest {
                self.entries.remove(&k);
            } else {
                break;
            }
        }
    }

    /// Decide whether a query at `(key, frame_gen, raw_dirty_rects)` is a zero-cost cache hit,
    /// an incremental dirty-crop OCR pass, or a full-frame OCR refresh.
    ///
    /// - Pass `raw_dirty_rects = None` when dirty rects are unknown (e.g. ring overflow or forced refresh).
    /// - Pass `need_words = true` when the caller needs per-word bounding boxes (`words`).
    /// - Pass `need_accurate = true` when the caller needs accurate (`fast = false`) recognition.
    pub fn plan(
        &mut self,
        key: OcrCacheKey,
        frame_gen: u64,
        raw_dirty_rects: Option<&[Rect]>,
        need_words: bool,
        need_accurate: bool,
    ) -> OcrPlan {
        let bounds = key.bounds();
        let win_area = (bounds.w * bounds.h).max(0.0);

        let touch = self.next_touch();
        let Some(entry) = self.entries.get_mut(&key.window_id) else {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::ColdCache,
            };
        };
        if entry.key != key {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::GeometryChanged,
            };
        }
        if need_words && !entry.has_words {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::WordsRequired,
            };
        }
        if need_accurate && !entry.accurate {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::AccuracyRequired,
            };
        }
        let Some(raw) = raw_dirty_rects else {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::Forced,
            };
        };

        if raw.is_empty() {
            entry.generation = entry.generation.max(frame_gen);
            entry.last_touch = touch;
            let boxes = entry.boxes.clone();
            self.stats.total_queries += 1;
            self.stats.full_hits += 1;
            self.stats.total_window_area_pt2 += win_area;
            return OcrPlan::CacheHit {
                generation: entry.generation,
                boxes,
            };
        }

        let crops = plan_dirty_crops(raw, &entry.boxes, bounds, &self.config);
        if crops.is_empty() {
            entry.generation = entry.generation.max(frame_gen);
            entry.last_touch = touch;
            let boxes = entry.boxes.clone();
            self.stats.total_queries += 1;
            self.stats.full_hits += 1;
            self.stats.total_window_area_pt2 += win_area;
            return OcrPlan::CacheHit {
                generation: entry.generation,
                boxes,
            };
        }

        let coverage = coverage_ratio(&crops, bounds);
        if coverage > self.config.full_ocr_coverage_threshold {
            return OcrPlan::FullFrame {
                reason: FullOcrReason::CoverageExceeded { coverage },
            };
        }

        entry.last_touch = touch;
        OcrPlan::Incremental {
            dirty_crops: crops,
            coverage,
        }
    }

    /// Store a full-frame OCR result for `(key, generation)`, replacing any prior entry.
    pub fn put_full(
        &mut self,
        key: OcrCacheKey,
        generation: u64,
        has_words: bool,
        accurate: bool,
        boxes: Vec<CachedTextBox>,
    ) -> &[CachedTextBox] {
        self.evict_if_needed(key.window_id);
        let touch = self.next_touch();
        let deduped = dedupe_boxes(boxes);
        let bounds = key.bounds();
        let win_area = (bounds.w * bounds.h).max(0.0);
        self.stats.total_queries += 1;
        self.stats.full_misses += 1;
        self.stats.total_window_area_pt2 += win_area;
        self.stats.ocr_area_pt2 += win_area;

        self.entries.insert(
            key.window_id,
            CacheEntry {
                key,
                generation,
                has_words,
                accurate,
                boxes: deduped,
                last_touch: touch,
            },
        );
        &self.entries[&key.window_id].boxes
    }

    /// Apply an incremental OCR pass: evict cached boxes intersecting `dirty_crops`, merge
    /// `fresh_boxes` (already in full-window coordinates), deduplicate boundary boxes, and
    /// update hit/area-savings metrics.
    pub fn apply_incremental(
        &mut self,
        key: OcrCacheKey,
        generation: u64,
        has_words: bool,
        accurate: bool,
        dirty_crops: &[Rect],
        fresh_boxes: Vec<CachedTextBox>,
    ) -> Vec<CachedTextBox> {
        let touch = self.next_touch();
        let bounds = key.bounds();
        let win_area = (bounds.w * bounds.h).max(0.0);
        let ocr_area = union_area(dirty_crops, bounds);

        let retained: Vec<CachedTextBox> = match self.entries.get(&key.window_id) {
            Some(prev) if prev.key == key => prev
                .boxes
                .iter()
                .filter(|b| {
                    let env = box_envelope(b);
                    !dirty_crops.iter().any(|d| {
                        rects_intersect(&b.frame, d) || env.is_some_and(|e| rects_intersect(&e, d))
                    })
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        };

        // Fresh detections go first so dedupe prefers updated text/confidence on boundaries.
        let mut combined = Vec::with_capacity(fresh_boxes.len() + retained.len());
        combined.extend(fresh_boxes);
        combined.extend(retained);
        let merged = dedupe_boxes(combined);

        let (kept_words, kept_accurate) = self
            .entries
            .get(&key.window_id)
            .filter(|e| e.key == key)
            .map_or((has_words, accurate), |e| {
                (e.has_words && has_words, e.accurate && accurate)
            });

        self.evict_if_needed(key.window_id);
        self.entries.insert(
            key.window_id,
            CacheEntry {
                key,
                generation,
                has_words: kept_words,
                accurate: kept_accurate,
                boxes: merged.clone(),
                last_touch: touch,
            },
        );

        self.stats.total_queries += 1;
        self.stats.incremental_hits += 1;
        self.stats.dirty_crops_run += dirty_crops.len() as u64;
        self.stats.total_window_area_pt2 += win_area;
        self.stats.ocr_area_pt2 += ocr_area;
        merged
    }
}

// ---------- Ghost Display Geometry Helpers ----------

/// Bounds and identity of an active display in global screen points (top-left origin).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisplayBounds {
    pub display_id: u32,
    pub frame: Rect,
    pub scale: f64,
    pub is_main: bool,
}

/// Recorded pre-attachment placement of a window moved onto a Ghost Display.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowPlacement {
    pub window_id: u32,
    pub pid: i32,
    pub original_display_id: u32,
    pub original_frame: Rect,
    pub ghost_display_id: u32,
    pub ghost_frame: Rect,
}

/// Compute an isolated virtual-display origin `(x, y)` outside all existing physical displays,
/// right-adjacent to the rightmost display so CoreGraphics accepts it without shifting any
/// physical display and without overlapping any user monitor.
pub fn compute_ghost_display_origin(
    physical_displays: &[DisplayBounds],
    _ghost_width_pt: f64,
    _ghost_height_pt: f64,
) -> (i32, i32) {
    if physical_displays.is_empty() {
        return (1920, 0);
    }
    let max_x = physical_displays
        .iter()
        .map(|d| d.frame.x + d.frame.w)
        .fold(f64::NEG_INFINITY, f64::max);
    // Align vertically with the rightmost display so the edge is cleanly adjacent (CoreGraphics
    // snaps non-adjacent displays together; sharing a vertical edge keeps existing origins fixed).
    let rightmost_y = physical_displays
        .iter()
        .max_by(|a, b| (a.frame.x + a.frame.w).total_cmp(&(b.frame.x + b.frame.w)))
        .map(|d| d.frame.y)
        .unwrap_or(0.0);
    (max_x.ceil() as i32, rightmost_y.floor() as i32)
}

/// Find the display ID holding `frame`: prefers the display containing `frame`'s center,
/// else the display with maximum intersection area, else the main display, else the first.
pub fn find_display_for_rect(displays: &[DisplayBounds], frame: Rect) -> Option<u32> {
    if displays.is_empty() {
        return None;
    }
    let (cx, cy) = frame.center();
    if let Some(d) = displays.iter().find(|d| {
        cx >= d.frame.x && cx < d.frame.x + d.frame.w && cy >= d.frame.y && cy < d.frame.y + d.frame.h
    }) {
        return Some(d.display_id);
    }
    let best_overlap = displays
        .iter()
        .map(|d| (d.display_id, overlap_area(&d.frame, &frame)))
        .filter(|(_, a)| *a > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(id, _)| id);
    best_overlap
        .or_else(|| displays.iter().find(|d| d.is_main).map(|d| d.display_id))
        .or_else(|| displays.first().map(|d| d.display_id))
}

/// Compute the target global frame for attaching `original_frame` onto `ghost_bounds`.
/// Preserves the window's size if it fits within `ghost_bounds` (leaving `top_margin_pt` for
/// menu-bar clearance), clamping safely inside `ghost_bounds` if the window is oversized.
pub fn compute_attached_window_frame(
    original_frame: Rect,
    ghost_bounds: Rect,
    top_margin_pt: f64,
) -> Rect {
    let margin = top_margin_pt.clamp(0.0, (ghost_bounds.h * 0.25).max(0.0));
    let avail_w = ghost_bounds.w.max(1.0);
    let avail_h = (ghost_bounds.h - margin).max(1.0);
    let w = if original_frame.w > 0.0 {
        original_frame.w.min(avail_w)
    } else {
        avail_w
    };
    let h = if original_frame.h > 0.0 {
        original_frame.h.min(avail_h)
    } else {
        avail_h
    };
    let x = ghost_bounds.x + ((avail_w - w) * 0.5).floor().max(0.0);
    let y = ghost_bounds.y + margin + ((avail_h - h) * 0.5).floor().max(0.0);
    Rect::new(x, y, w, h)
}

/// Compute a safe restoration frame when detaching a window from a Ghost Display.
/// Returns `saved.original_frame` verbatim whenever the original display is still active (or
/// the original frame still intersects any active physical display); otherwise safely clamps
/// the window onto the main (or first available) physical display so it is never lost off-screen.
pub fn compute_restored_window_frame(
    saved: &SavedWindowPlacement,
    physical_displays: &[DisplayBounds],
) -> Rect {
    let orig = saved.original_frame;
    if physical_displays.is_empty() {
        return orig;
    }
    let orig_display_present = physical_displays
        .iter()
        .any(|d| d.display_id == saved.original_display_id);
    if orig_display_present {
        return orig;
    }
    // Check if the original frame still meaningfully overlaps any active physical display.
    let min_visible = (orig.w * orig.h * 0.25).min(100.0 * 100.0);
    if physical_displays
        .iter()
        .any(|d| overlap_area(&d.frame, &orig) >= min_visible)
    {
        return orig;
    }
    // Original monitor was disconnected: clamp cleanly onto the main (or first) display.
    let fallback = physical_displays
        .iter()
        .find(|d| d.is_main)
        .or_else(|| physical_displays.first())
        .unwrap();
    compute_attached_window_frame(orig, fallback.frame, 28.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_box(text: &str, x: f64, y: f64, w: f64, h: f64) -> CachedTextBox {
        CachedTextBox {
            text: text.into(),
            confidence: 0.99,
            frame: Rect::new(x, y, w, h),
            words: vec![],
            popup: None,
        }
    }

    #[test]
    fn dirty_rect_padding_clipping_and_merging() {
        let bounds = Rect::new(0.0, 0.0, 1000.0, 800.0);
        let cfg = DirtyConfig {
            glyph_pad_pt: 8.0,
            merge_gap_pt: 12.0,
            full_ocr_coverage_threshold: 0.50,
            max_crops: 8,
        };
        let raw = vec![
            // Adjacent rects 10 pt apart after padding -> merge!
            Rect::new(100.0, 100.0, 40.0, 20.0),
            Rect::new(150.0, 105.0, 30.0, 15.0),
            // Edge rect clipped to bounds (0, 0).
            Rect::new(2.0, 3.0, 20.0, 10.0),
            // Invalid / out of bounds -> discarded.
            Rect::new(-50.0, -50.0, 10.0, 10.0),
            Rect::new(200.0, 200.0, 0.0, 10.0),
            Rect::new(f64::NAN, 10.0, 10.0, 10.0),
        ];
        let norm = normalize_dirty_rects(&raw, bounds, &cfg);
        assert_eq!(norm.len(), 2, "{norm:?}");
        // First in reading order: clipped top-left rect.
        assert_eq!(norm[0], Rect::new(0.0, 0.0, 30.0, 21.0));
        // Second: merged pair with 8-pt pad -> [92, 92] to [188, 128].
        assert_eq!(norm[1], Rect::new(92.0, 92.0, 96.0, 36.0));
    }

    #[test]
    fn dirty_rect_max_crops_cap_merges_closest() {
        let bounds = Rect::new(0.0, 0.0, 2000.0, 2000.0);
        let cfg = DirtyConfig {
            glyph_pad_pt: 0.0,
            merge_gap_pt: 0.0,
            full_ocr_coverage_threshold: 0.9,
            max_crops: 2,
        };
        let raw = vec![
            Rect::new(10.0, 10.0, 20.0, 20.0),
            Rect::new(40.0, 10.0, 20.0, 20.0),     // close to first
            Rect::new(1500.0, 1500.0, 20.0, 20.0), // far away
        ];
        let norm = normalize_dirty_rects(&raw, bounds, &cfg);
        assert_eq!(norm.len(), 2, "{norm:?}");
        assert_eq!(norm[0], Rect::new(10.0, 10.0, 50.0, 20.0));
        assert_eq!(norm[1], Rect::new(1500.0, 1500.0, 20.0, 20.0));
    }

    #[test]
    fn coverage_ratio_uses_exact_union_without_double_counting() {
        let bounds = Rect::new(0.0, 0.0, 100.0, 100.0);
        // Two overlapping 60×100 rects covering x=[0..60] and x=[40..100] -> exact union = 100%.
        let rects = vec![
            Rect::new(0.0, 0.0, 60.0, 100.0),
            Rect::new(40.0, 0.0, 60.0, 100.0),
        ];
        assert!((coverage_ratio(&rects, bounds) - 1.0).abs() < 1e-9);

        // Two overlapping 40×50 rects covering [0..40,0..50] and [20..60,0..50] -> union 60×50 = 30%.
        let rects2 = vec![Rect::new(0.0, 0.0, 40.0, 50.0), Rect::new(20.0, 0.0, 40.0, 50.0)];
        assert!((coverage_ratio(&rects2, bounds) - 0.30).abs() < 1e-9);
        assert!(!should_full_ocr(&rects2, bounds, &DirtyConfig::default()));

        // 51% triggers full OCR.
        let big = vec![Rect::new(0.0, 0.0, 51.0, 100.0)];
        assert!(should_full_ocr(&big, bounds, &DirtyConfig::default()));
        // Exact 50% does NOT exceed >50%.
        let half = vec![Rect::new(0.0, 0.0, 50.0, 100.0)];
        assert!(!should_full_ocr(&half, bounds, &DirtyConfig::default()));
    }

    #[test]
    fn incremental_cache_hit_evict_remap_dedupe_and_resize() {
        let mut cache = OcrCache::new(4, DirtyConfig::default());
        let key = OcrCacheKey::new(42, 1000.0, 800.0, 2.0);

        // Cold miss -> FullFrame.
        assert_eq!(
            cache.plan(key, 1, Some(&[]), false, true),
            OcrPlan::FullFrame {
                reason: FullOcrReason::ColdCache
            }
        );
        cache.put_full(
            key,
            1,
            true,
            true,
            vec![
                mk_box("Workspace", 20.0, 50.0, 100.0, 16.0),
                mk_box("Transparency 0", 700.0, 400.0, 120.0, 16.0),
                mk_box("Bottom Status", 20.0, 750.0, 120.0, 16.0),
            ],
        );

        // Clean cache hit (no dirty rects).
        match cache.plan(key, 2, Some(&[]), true, true) {
            OcrPlan::CacheHit { generation, boxes } => {
                assert_eq!(generation, 2);
                assert_eq!(boxes.len(), 3);
            }
            other => panic!("expected CacheHit, got {other:?}"),
        }

        // Dirty rect over "Transparency 0" only.
        let dirty_raw = vec![Rect::new(695.0, 398.0, 130.0, 20.0)];
        let crops = match cache.plan(key, 3, Some(&dirty_raw), true, true) {
            OcrPlan::Incremental {
                dirty_crops,
                coverage,
            } => {
                assert_eq!(dirty_crops.len(), 1);
                assert!(coverage < 0.05, "coverage={coverage}");
                dirty_crops
            }
            other => panic!("expected Incremental, got {other:?}"),
        };

        // Remap crop-local box into full-window coords and apply incremental update.
        let crop = crops[0];
        let local_fresh = vec![mk_box("Transparency 0.5", 13.0, 10.0, 130.0, 16.0)];
        let fresh = remap_crop_boxes(crop, local_fresh);
        let merged = cache.apply_incremental(key, 3, true, true, &crops, fresh);
        let texts: Vec<&str> = merged.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(texts, vec!["Workspace", "Transparency 0.5", "Bottom Status"]);

        // Stats track area savings cleanly (> 50% saved across full + hit + small incremental).
        let st = cache.stats();
        assert_eq!(st.full_misses, 1);
        assert_eq!(st.full_hits, 1);
        assert_eq!(st.incremental_hits, 1);
        assert_eq!(st.dirty_crops_run, 1);
        assert!(
            st.area_savings_ratio() > 0.60,
            "savings={}",
            st.area_savings_ratio()
        );

        // Window resize invalidates geometry -> FullFrame(GeometryChanged).
        let resized = OcrCacheKey::new(42, 1200.0, 800.0, 2.0);
        assert_eq!(
            cache.plan(resized, 4, Some(&[]), false, true),
            OcrPlan::FullFrame {
                reason: FullOcrReason::GeometryChanged
            }
        );

        // Scale change invalidates geometry -> FullFrame(GeometryChanged).
        let rescaled = OcrCacheKey::new(42, 1000.0, 800.0, 1.0);
        assert_eq!(
            cache.plan(rescaled, 4, Some(&[]), false, true),
            OcrPlan::FullFrame {
                reason: FullOcrReason::GeometryChanged
            }
        );
    }

    #[test]
    fn high_dirty_coverage_falls_back_to_full_ocr() {
        let mut cache = OcrCache::new(4, DirtyConfig::default());
        let key = OcrCacheKey::new(7, 1000.0, 1000.0, 1.0);
        cache.put_full(key, 1, false, true, vec![mk_box("Hello", 10.0, 10.0, 50.0, 14.0)]);

        let huge = vec![Rect::new(0.0, 0.0, 800.0, 800.0)]; // 64% > 50%
        match cache.plan(key, 2, Some(&huge), false, true) {
            OcrPlan::FullFrame {
                reason: FullOcrReason::CoverageExceeded { coverage },
            } => {
                assert!(coverage > 0.60);
            }
            other => panic!("expected CoverageExceeded, got {other:?}"),
        }
    }

    #[test]
    fn words_and_accuracy_upgrade_lower_fidelity_cache_entries() {
        let mut cache = OcrCache::new(4, DirtyConfig::default());
        let key = OcrCacheKey::new(9, 800.0, 600.0, 2.0);
        // Seed with fast (accurate=false), wordless entry.
        cache.put_full(
            key,
            1,
            false,
            false,
            vec![mk_box("Explorer Properties", 10.0, 10.0, 150.0, 14.0)],
        );
        // Another fast, wordless query hits cache.
        assert!(matches!(
            cache.plan(key, 1, Some(&[]), false, false),
            OcrPlan::CacheHit { .. }
        ));
        // Requiring words forces upgrade.
        assert_eq!(
            cache.plan(key, 1, Some(&[]), true, false),
            OcrPlan::FullFrame {
                reason: FullOcrReason::WordsRequired
            }
        );
        // Requiring accurate (`fast = false`) forces upgrade.
        assert_eq!(
            cache.plan(key, 1, Some(&[]), false, true),
            OcrPlan::FullFrame {
                reason: FullOcrReason::AccuracyRequired
            }
        );
        // Once upgraded to accurate=true, both accurate and fast queries hit cache.
        cache.put_full(
            key,
            2,
            true,
            true,
            vec![mk_box("Explorer Properties", 10.0, 10.0, 150.0, 14.0)],
        );
        assert!(matches!(
            cache.plan(key, 2, Some(&[]), true, true),
            OcrPlan::CacheHit { .. }
        ));
        assert!(matches!(
            cache.plan(key, 2, Some(&[]), false, false),
            OcrPlan::CacheHit { .. }
        ));
    }

    #[test]
    fn boundary_deduplication_prefers_fresh_and_drops_overlap_duplicates() {
        let fresh = CachedTextBox {
            text: "SpikePart".into(),
            confidence: 0.99,
            frame: Rect::new(100.0, 100.0, 80.0, 14.0),
            words: vec![],
            popup: None,
        };
        let dup_old = CachedTextBox {
            text: "• SpikePart".into(),
            confidence: 0.80,
            frame: Rect::new(102.0, 101.0, 78.0, 14.0),
            words: vec![],
            popup: None,
        };
        let distinct = CachedTextBox {
            text: "SpikePart".into(),
            confidence: 0.95,
            frame: Rect::new(100.0, 300.0, 80.0, 14.0),
            words: vec![],
            popup: None,
        };
        let out = dedupe_boxes(vec![fresh.clone(), dup_old, distinct]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].confidence, 0.99);
        assert_eq!(out[1].frame.y, 300.0);
    }

    #[test]
    fn vision_normalized_remap_converts_bottom_left_to_top_left_window_points() {
        let crop = Rect::new(200.0, 100.0, 400.0, 200.0);
        // Bottom-left normalized (0.25, 0.75, 0.50, 0.10): top-left y inside crop = (1 - 0.75 - 0.10)*200 = 30.
        let r = remap_vision_normalized(crop, 0.25, 0.75, 0.50, 0.10);
        assert_eq!(r, Rect::new(300.0, 130.0, 200.0, 20.0));
    }

    #[test]
    fn rgba_tile_diff_detects_local_change_and_ignores_stride_padding() {
        let w = 64u32;
        let h = 64u32;
        // Stride padded by 32 extra bytes per row (like CoreVideo 64-byte alignment).
        let bpr = (w as usize) * 4 + 32;
        let mut prev = vec![0u8; h as usize * bpr];
        let mut curr = prev.clone();

        // Fill padding bytes with different garbage in curr -> must report ZERO dirty rects!
        for y in 0..h as usize {
            for p in (w as usize * 4)..bpr {
                curr[y * bpr + p] = ((y + p) & 0xff) as u8;
            }
        }
        let none = compute_dirty_rects_from_rgba(&prev, &curr, w, h, bpr, 2.0, 16);
        assert!(
            none.is_empty(),
            "stride padding must not cause dirty rects: {none:?}"
        );

        // Also test hash-based path ignores padding.
        let (h0, c0) = hash_rgba_tiles(&prev, w, h, bpr, 16);
        let (h1, c1) = hash_rgba_tiles(&curr, w, h, bpr, 16);
        assert_eq!(c0, c1);
        assert!(dirty_rects_from_tile_hashes(&h0, &h1, c0, w, h, 2.0, 16).is_empty());

        // Mutate one pixel in tile (2, 1) -> pixel (35, 20), which at scale 2.0 is pt (16..24, 8..16).
        curr[20 * bpr + 35 * 4] = 255;
        let dirty = compute_dirty_rects_from_rgba(&prev, &curr, w, h, bpr, 2.0, 16);
        assert_eq!(dirty, vec![Rect::new(16.0, 8.0, 8.0, 8.0)]);

        let (h2, _) = hash_rgba_tiles(&curr, w, h, bpr, 16);
        let dirty_h = dirty_rects_from_tile_hashes(&h0, &h2, c0, w, h, 2.0, 16);
        assert_eq!(dirty_h, vec![Rect::new(16.0, 8.0, 8.0, 8.0)]);

        // Size mismatch falls back cleanly to full window rect.
        prev.truncate(100);
        let full = compute_dirty_rects_from_rgba(&prev, &curr, w, h, bpr, 2.0, 16);
        assert_eq!(full, vec![Rect::new(0.0, 0.0, 32.0, 32.0)]);
    }

    #[test]
    fn ghost_display_geometry_isolates_attaches_and_restores_safely() {
        let physical = vec![
            DisplayBounds {
                display_id: 1,
                frame: Rect::new(0.0, 0.0, 1728.0, 1117.0),
                scale: 2.0,
                is_main: true,
            },
            DisplayBounds {
                display_id: 2,
                frame: Rect::new(1728.0, -200.0, 2560.0, 1440.0),
                scale: 2.0,
                is_main: false,
            },
        ];
        let (gx, gy) = compute_ghost_display_origin(&physical, 1920.0, 1080.0);
        assert_eq!((gx, gy), (4288, -200));
        let ghost_bounds = Rect::new(gx as f64, gy as f64, 1920.0, 1080.0);
        assert!(
            physical.iter().all(|d| !rects_intersect(&d.frame, &ghost_bounds)),
            "ghost must not overlap any physical display"
        );

        // Window on external display #2.
        let orig = Rect::new(2000.0, 100.0, 1400.0, 900.0);
        assert_eq!(find_display_for_rect(&physical, orig), Some(2));

        let attached = compute_attached_window_frame(orig, ghost_bounds, 24.0);
        assert_eq!(attached.w, 1400.0);
        assert_eq!(attached.h, 900.0);
        assert!(
            attached.x >= ghost_bounds.x && attached.x + attached.w <= ghost_bounds.x + ghost_bounds.w
        );
        assert!(
            attached.y >= ghost_bounds.y + 24.0
                && attached.y + attached.h <= ghost_bounds.y + ghost_bounds.h
        );

        let saved = SavedWindowPlacement {
            window_id: 99,
            pid: 1234,
            original_display_id: 2,
            original_frame: orig,
            ghost_display_id: 77,
            ghost_frame: attached,
        };

        // When display #2 is still connected, exact original frame is restored.
        assert_eq!(compute_restored_window_frame(&saved, &physical), orig);

        // If display #2 was unplugged, restored frame is clamped safely onto main display #1!
        let only_main = &physical[..1];
        let safe_restore = compute_restored_window_frame(&saved, only_main);
        assert!(safe_restore.x >= 0.0 && safe_restore.x + safe_restore.w <= 1728.0);
        assert!(safe_restore.y >= 28.0 && safe_restore.y + safe_restore.h <= 1117.0);
    }

    #[test]
    fn cache_evicts_lru_window_when_full() {
        let mut cache = OcrCache::new(2, DirtyConfig::default());
        let k1 = OcrCacheKey::new(1, 500.0, 400.0, 1.0);
        let k2 = OcrCacheKey::new(2, 500.0, 400.0, 1.0);
        let k3 = OcrCacheKey::new(3, 500.0, 400.0, 1.0);
        cache.put_full(k1, 1, false, true, vec![mk_box("A", 10.0, 10.0, 20.0, 10.0)]);
        cache.put_full(k2, 1, false, true, vec![mk_box("B", 10.0, 10.0, 20.0, 10.0)]);
        // Touch window 1 so window 2 becomes LRU.
        assert!(matches!(
            cache.plan(k1, 1, Some(&[]), false, true),
            OcrPlan::CacheHit { .. }
        ));
        cache.put_full(k3, 1, false, true, vec![mk_box("C", 10.0, 10.0, 20.0, 10.0)]);
        assert_eq!(cache.len(), 2);
        assert!(cache.cached_generation(1).is_some());
        assert!(cache.cached_generation(2).is_none());
        assert!(cache.cached_generation(3).is_some());
    }

    #[test]
    fn incremental_plan_expands_dirty_rect_to_full_cached_line_without_mid_word_slicing() {
        // Exact M5/M6 Host regression:
        // "Device: Phone" @200,124,99,14 changes to "Device: Tablet" with pixel diff only on the
        // right half (@240,112,64,32). Previously normalize_dirty_rects cropped at x >= 232,
        // slicing through "Device:" and caching garbled ":e: Tablet".
        let mut cache = OcrCache::new(4, DirtyConfig::default());
        let key = OcrCacheKey::new(54015, 520.0, 392.0, 1.0);
        let device_box = CachedTextBox {
            text: "Device: Phone".into(),
            confidence: 0.99,
            frame: Rect::new(200.0, 124.0, 99.0, 14.0),
            words: vec![
                Rect::new(200.0, 124.0, 46.0, 14.0),
                Rect::new(250.0, 124.0, 49.0, 14.0),
            ],
            popup: None,
        };
        cache.put_full(
            key,
            1,
            true,
            true,
            vec![
                mk_box("Explorer", 16.0, 47.0, 51.0, 13.0),
                mk_box("Baseplate", 36.0, 101.0, 61.0, 13.0),
                device_box,
                mk_box("SpikePart", 36.0, 126.0, 59.0, 15.0),
            ],
        );

        let dirty_raw = vec![Rect::new(240.0, 112.0, 64.0, 32.0)];
        let crops = match cache.plan(key, 2, Some(&dirty_raw), true, true) {
            OcrPlan::Incremental {
                dirty_crops,
                coverage,
            } => {
                assert_eq!(
                    dirty_crops.len(),
                    1,
                    "expected single expanded crop: {dirty_crops:?}"
                );
                assert!(
                    coverage < 0.10,
                    "expanded crop should stay localized, coverage={coverage}"
                );
                dirty_crops
            }
            other => panic!("expected Incremental, got {other:?}"),
        };

        let crop = crops[0];
        assert!(
            crop.x <= 200.0,
            "crop must cover entire cached line start (x <= 200): {crop:?}"
        );
        assert!(
            crop.x + crop.w >= 304.0,
            "crop must cover entire dirty rect right edge: {crop:?}"
        );
        assert!(
            crop.y <= 112.0 && crop.y + crop.h >= 144.0,
            "crop must cover dirty vertical span: {crop:?}"
        );
        // Must NOT swallow unrelated rows on the left column ("SpikePart" is at x=36..95).
        assert!(
            crop.x > 100.0,
            "crop should not needlessly pull in distant left-column text: {crop:?}"
        );

        // Fresh Vision OCR over the expanded crop sees the complete updated line "Device: Tablet".
        let fresh = vec![CachedTextBox {
            text: "Device: Tablet".into(),
            confidence: 0.99,
            frame: Rect::new(200.0, 124.0, 94.0, 14.0),
            words: vec![
                Rect::new(200.0, 124.0, 46.0, 14.0),
                Rect::new(250.0, 124.0, 44.0, 14.0),
            ],
            popup: None,
        }];
        let merged = cache.apply_incremental(key, 2, true, true, &crops, fresh);
        let texts: Vec<&str> = merged.iter().map(|b| b.text.as_str()).collect();
        // Reading order groups y in 6-pt bands (124 and 126 both fall in band 21), then sorts by x.
        assert_eq!(
            texts,
            vec!["Explorer", "Baseplate", "SpikePart", "Device: Tablet"]
        );
        assert!(!texts.iter().any(|t| t.contains(":e:") || t.contains("Phone")));
    }

    #[test]
    fn box_aware_expansion_handles_word_boxes_chained_neighbors_and_coverage_upgrade() {
        let mut cache = OcrCache::new(4, DirtyConfig::default());
        let key = OcrCacheKey::new(77, 400.0, 100.0, 1.0);
        // Box A is adjacent to Box B (within padding distance) and has a word extending left.
        let box_a = CachedTextBox {
            text: "Status:".into(),
            confidence: 0.99,
            frame: Rect::new(40.0, 30.0, 60.0, 14.0),
            words: vec![Rect::new(34.0, 30.0, 66.0, 14.0)],
            popup: None,
        };
        let box_b = mk_box("Ready", 104.0, 30.0, 50.0, 14.0);
        cache.put_full(key, 1, true, true, vec![box_a, box_b]);

        // Dirty rect touches only the right end of "Ready" (x=140..158).
        // Phase 1 expands to "Ready" (104..158); Phase 2 pads left to 96, touching "Status:" (34..100);
        // Phase 3 encloses "Status:" including its word box at x=34 so neither box is sliced or orphaned!
        let crops = match cache.plan(key, 2, Some(&[Rect::new(140.0, 30.0, 18.0, 14.0)]), true, true) {
            OcrPlan::Incremental { dirty_crops, .. } => dirty_crops,
            other => panic!("expected Incremental, got {other:?}"),
        };
        assert_eq!(crops.len(), 1);
        assert!(
            crops[0].x <= 34.0,
            "post-pad enclosure must cover chained word box x<=34: {:?}",
            crops[0]
        );
        assert!(
            crops[0].x + crops[0].w >= 158.0,
            "crop must cover right edge: {:?}",
            crops[0]
        );

        // Coverage upgrade: when a small dirty rect expands across a wide banner covering >50%
        // of the window, OcrCache::plan upgrades cleanly to FullFrame(CoverageExceeded).
        let mut small_cache = OcrCache::new(4, DirtyConfig::default());
        let small_key = OcrCacheKey::new(88, 200.0, 100.0, 1.0);
        small_cache.put_full(
            small_key,
            1,
            false,
            true,
            vec![mk_box("Wide Banner Title", 10.0, 10.0, 180.0, 70.0)],
        );
        match small_cache.plan(
            small_key,
            2,
            Some(&[Rect::new(175.0, 40.0, 15.0, 15.0)]),
            false,
            true,
        ) {
            OcrPlan::FullFrame {
                reason: FullOcrReason::CoverageExceeded { coverage },
            } => {
                assert!(coverage > 0.50, "coverage={coverage}");
            }
            other => panic!("expected CoverageExceeded after box-aware expansion, got {other:?}"),
        }
    }
}
