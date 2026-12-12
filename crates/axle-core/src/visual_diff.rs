//! Pure-Rust PNG visual diffing for native macOS UI verification.
//!
//! Compares two PNG images (or a baseline PNG file against a live window capture) with a
//! configurable per-channel noise threshold, clusters changed pixels into tight merged
//! bounding boxes, and optionally renders an annotated diff PNG.

use std::fmt;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Default per-channel delta (0..=255) ignored to filter subpixel antialiasing jitter.
pub const DEFAULT_CHANNEL_THRESHOLD: u8 = 12;
/// Default pixel gap within which nearby changed regions are merged into one box.
pub const DEFAULT_CLUSTER_GAP_PX: u32 = 16;
/// Default maximum number of clustered bounding boxes returned.
pub const DEFAULT_MAX_BOXES: usize = 32;

/// Spatial grid cell size (pixels) used to accelerate connected-component clustering
/// while preserving exact per-pixel tight bounds inside each dirty cell.
const CELL_PX: usize = 8;
/// Hard cap on input PNG file size (64 MiB) to keep reads bounded.
const MAX_PNG_BYTES: u64 = 64 * 1024 * 1024;
/// Hard cap on decoded RGBA image byte size (256 MiB, ~67 megapixels).
const MAX_RGBA_BYTES: usize = 256 * 1024 * 1024;

/// Axis-aligned pixel bounding box `{x, y, w, h}` (top-left origin).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PixelBox {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl PixelBox {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    const fn x2(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    const fn y2(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    const fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }

    const fn within_gap(&self, other: &Self, gap: u32) -> bool {
        self.x <= other.x2().saturating_add(gap)
            && other.x <= self.x2().saturating_add(gap)
            && self.y <= other.y2().saturating_add(gap)
            && other.y <= self.y2().saturating_add(gap)
    }

    fn union(&self, other: &Self) -> Self {
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.x2().max(other.x2());
        let y1 = self.y2().max(other.y2());
        Self::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }
}

/// Configuration for [`compare_png_bytes`] and file helpers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisualDiffOptions {
    /// Per-channel delta (`0..=255`) at or below which pixel differences are ignored.
    pub threshold: u8,
    /// Merge changed boxes separated by at most this many pixels.
    pub cluster_gap_px: u32,
    /// Maximum number of bounding boxes returned (0 = unlimited).
    pub max_boxes: usize,
}

impl Default for VisualDiffOptions {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_CHANNEL_THRESHOLD,
            cluster_gap_px: DEFAULT_CLUSTER_GAP_PX,
            max_boxes: DEFAULT_MAX_BOXES,
        }
    }
}

/// Structured visual diff metrics and clustered changed UI regions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VisualDiffReport {
    pub width: u32,
    pub height: u32,
    pub diff_pixels: u64,
    pub total_pixels: u64,
    pub changed_pct: f64,
    pub threshold: u8,
    pub changed_boxes: Vec<PixelBox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_image_path: Option<String>,
}

/// Output of an in-memory PNG visual diff, with an optional annotated diff PNG.
#[derive(Clone, Debug, PartialEq)]
pub struct VisualDiffOutput {
    pub report: VisualDiffReport,
    pub annotated_png: Option<Vec<u8>>,
}

/// Typed errors returned by visual diff operations (never panics on bad inputs or mismatches).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VisualDiffError {
    Io {
        path: Option<String>,
        message: String,
    },
    Decode(String),
    Encode(String),
    DimensionMismatch {
        baseline_width: u32,
        baseline_height: u32,
        current_width: u32,
        current_height: u32,
    },
    InvalidDimensions {
        width: u32,
        height: u32,
    },
}

impl fmt::Display for VisualDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io {
                path: Some(p),
                message,
            } => write!(f, "{p}: {message}"),
            Self::Io {
                path: None,
                message,
            } => f.write_str(message),
            Self::Decode(msg) => write!(f, "PNG decode failed: {msg}"),
            Self::Encode(msg) => write!(f, "PNG encode failed: {msg}"),
            Self::DimensionMismatch {
                baseline_width,
                baseline_height,
                current_width,
                current_height,
            } => write!(
                f,
                "dimension mismatch: baseline {baseline_width}x{baseline_height} px vs current {current_width}x{current_height} px"
            ),
            Self::InvalidDimensions { width, height } => {
                write!(f, "invalid image dimensions: {width}x{height} px")
            }
        }
    }
}

impl std::error::Error for VisualDiffError {}

/// Decoded RGBA8 image buffer.
struct RgbaImage {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

/// Tight pixel bounds of changed pixels inside one `CELL_PX x CELL_PX` grid cell.
#[derive(Clone, Copy)]
struct CellBounds {
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
}

impl CellBounds {
    const EMPTY: Self = Self {
        min_x: u32::MAX,
        min_y: u32::MAX,
        max_x: 0,
        max_y: 0,
    };

    const fn is_empty(&self) -> bool {
        self.min_x == u32::MAX
    }

    fn include(&mut self, x: u32, y: u32) {
        if self.is_empty() {
            self.min_x = x;
            self.min_y = y;
            self.max_x = x;
            self.max_y = y;
        } else {
            self.min_x = self.min_x.min(x);
            self.min_y = self.min_y.min(y);
            self.max_x = self.max_x.max(x);
            self.max_y = self.max_y.max(y);
        }
    }
}

/// Decode any standard PNG (RGBA, RGB, Grayscale, GrayscaleAlpha, Indexed, 8/16-bit) to RGBA8.
fn decode_png_rgba(bytes: &[u8]) -> Result<RgbaImage, VisualDiffError> {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder
        .read_info()
        .map_err(|e| VisualDiffError::Decode(e.to_string()))?;

    let info = reader.info();
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 {
        return Err(VisualDiffError::InvalidDimensions { width, height });
    }
    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(VisualDiffError::InvalidDimensions { width, height })?;
    if rgba_len > MAX_RGBA_BYTES {
        return Err(VisualDiffError::Decode(format!(
            "decoded image too large ({width}x{height} px exceeds {} MiB limit)",
            MAX_RGBA_BYTES / (1024 * 1024)
        )));
    }

    let mut raw = vec![0u8; reader.output_buffer_size()];
    let out = reader
        .next_frame(&mut raw)
        .map_err(|e| VisualDiffError::Decode(e.to_string()))?;
    let frame = &raw[..out.buffer_size()];

    let data = match out.color_type {
        png::ColorType::Rgba => {
            if frame.len() < rgba_len {
                return Err(VisualDiffError::Decode(
                    "truncated RGBA frame buffer".into(),
                ));
            }
            frame[..rgba_len].to_vec()
        }
        png::ColorType::Rgb => {
            let expected = (width as usize) * (height as usize) * 3;
            if frame.len() < expected {
                return Err(VisualDiffError::Decode("truncated RGB frame buffer".into()));
            }
            let mut rgba = Vec::with_capacity(rgba_len);
            for &[r, g, b] in frame[..expected].as_chunks::<3>().0 {
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
            rgba
        }
        png::ColorType::GrayscaleAlpha => {
            let expected = (width as usize) * (height as usize) * 2;
            if frame.len() < expected {
                return Err(VisualDiffError::Decode(
                    "truncated GrayscaleAlpha frame buffer".into(),
                ));
            }
            let mut rgba = Vec::with_capacity(rgba_len);
            for &[l, a] in frame[..expected].as_chunks::<2>().0 {
                rgba.extend_from_slice(&[l, l, l, a]);
            }
            rgba
        }
        png::ColorType::Grayscale => {
            let expected = (width as usize) * (height as usize);
            if frame.len() < expected {
                return Err(VisualDiffError::Decode(
                    "truncated Grayscale frame buffer".into(),
                ));
            }
            let mut rgba = Vec::with_capacity(rgba_len);
            for &g in &frame[..expected] {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
            rgba
        }
        other => {
            return Err(VisualDiffError::Decode(format!(
                "unsupported decoded color type: {other:?}"
            )));
        }
    };

    Ok(RgbaImage {
        width,
        height,
        data,
    })
}

/// Encode an RGBA8 buffer (`width * height * 4` bytes) as a PNG byte vector.
pub fn encode_rgba_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, VisualDiffError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or(VisualDiffError::InvalidDimensions { width, height })?;
    if width == 0 || height == 0 || rgba.len() != expected {
        return Err(VisualDiffError::InvalidDimensions { width, height });
    }
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| VisualDiffError::Encode(e.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| VisualDiffError::Encode(e.to_string()))?;
    }
    Ok(out)
}

/// Compare two PNG images in memory.
pub fn compare_png_bytes(
    baseline_png: &[u8],
    current_png: &[u8],
    opts: &VisualDiffOptions,
    render_annotated: bool,
) -> Result<VisualDiffOutput, VisualDiffError> {
    let base = decode_png_rgba(baseline_png)?;
    let curr = decode_png_rgba(current_png)?;

    if base.width != curr.width || base.height != curr.height {
        return Err(VisualDiffError::DimensionMismatch {
            baseline_width: base.width,
            baseline_height: base.height,
            current_width: curr.width,
            current_height: curr.height,
        });
    }

    let width = base.width;
    let height = base.height;
    let w_usize = width as usize;
    let h_usize = height as usize;
    let total_pixels = (width as u64) * (height as u64);

    let grid_cols = w_usize.div_ceil(CELL_PX);
    let grid_rows = h_usize.div_ceil(CELL_PX);
    let mut cells = vec![CellBounds::EMPTY; grid_cols * grid_rows];

    let mut annotated = if render_annotated {
        vec![0u8; w_usize * h_usize * 4]
    } else {
        Vec::new()
    };

    let threshold = opts.threshold;
    let mut diff_pixels: u64 = 0;

    for y in 0..h_usize {
        let row_off = y * w_usize * 4;
        let cell_row = (y / CELL_PX) * grid_cols;
        for x in 0..w_usize {
            let idx = row_off + x * 4;
            let br = base.data[idx];
            let bg = base.data[idx + 1];
            let bb = base.data[idx + 2];
            let ba = base.data[idx + 3];

            let cr = curr.data[idx];
            let cg = curr.data[idx + 1];
            let cb = curr.data[idx + 2];
            let ca = curr.data[idx + 3];

            let changed = br.abs_diff(cr) > threshold
                || bg.abs_diff(cg) > threshold
                || bb.abs_diff(cb) > threshold
                || ba.abs_diff(ca) > threshold;

            if changed {
                diff_pixels += 1;
                cells[cell_row + (x / CELL_PX)].include(x as u32, y as u32);
                if render_annotated {
                    // Blend vivid magenta-red highlight (70%) over the current pixel (30%).
                    annotated[idx] = ((cr as u16 * 30 + 255 * 70) / 100) as u8;
                    annotated[idx + 1] = ((cg as u16 * 30 + 48 * 70) / 100) as u8;
                    annotated[idx + 2] = ((cb as u16 * 30 + 96 * 70) / 100) as u8;
                    annotated[idx + 3] = 255;
                }
            } else if render_annotated {
                // Dim unchanged pixels so changed regions and outlines stand out cleanly.
                annotated[idx] = ((cr as u16 * 45) / 100) as u8;
                annotated[idx + 1] = ((cg as u16 * 45) / 100) as u8;
                annotated[idx + 2] = ((cb as u16 * 45) / 100) as u8;
                annotated[idx + 3] = 255;
            }
        }
    }

    let changed_boxes = cluster_boxes(&cells, grid_cols, grid_rows, opts.cluster_gap_px, opts.max_boxes);
    let changed_pct = if total_pixels == 0 {
        0.0
    } else {
        (diff_pixels as f64 * 100.0) / (total_pixels as f64)
    };

    let annotated_png = if render_annotated {
        for b in &changed_boxes {
            draw_box_outline(&mut annotated, width, height, *b, [0, 230, 255, 255], 2);
        }
        Some(encode_rgba_png(width, height, &annotated)?)
    } else {
        None
    };

    Ok(VisualDiffOutput {
        report: VisualDiffReport {
            width,
            height,
            diff_pixels,
            total_pixels,
            changed_pct,
            threshold,
            changed_boxes,
            diff_image_path: None,
        },
        annotated_png,
    })
}

/// Group 8-connected dirty cells into tight pixel boxes, then merge boxes within `gap` px.
fn cluster_boxes(
    cells: &[CellBounds],
    cols: usize,
    rows: usize,
    gap: u32,
    max_boxes: usize,
) -> Vec<PixelBox> {
    let mut visited = vec![false; cells.len()];
    let mut boxes = Vec::new();
    let mut stack = Vec::new();

    for r in 0..rows {
        for c in 0..cols {
            let start = r * cols + c;
            if visited[start] || cells[start].is_empty() {
                continue;
            }
            visited[start] = true;
            stack.push((c, r));

            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;

            while let Some((cc, cr)) = stack.pop() {
                let cell = cells[cr * cols + cc];
                min_x = min_x.min(cell.min_x);
                min_y = min_y.min(cell.min_y);
                max_x = max_x.max(cell.max_x);
                max_y = max_y.max(cell.max_y);

                let r_lo = cr.saturating_sub(1);
                let r_hi = (cr + 1).min(rows - 1);
                let c_lo = cc.saturating_sub(1);
                let c_hi = (cc + 1).min(cols - 1);
                for nr in r_lo..=r_hi {
                    for nc in c_lo..=c_hi {
                        let idx = nr * cols + nc;
                        if !visited[idx] && !cells[idx].is_empty() {
                            visited[idx] = true;
                            stack.push((nc, nr));
                        }
                    }
                }
            }

            boxes.push(PixelBox::new(
                min_x,
                min_y,
                max_x.saturating_sub(min_x).saturating_add(1),
                max_y.saturating_sub(min_y).saturating_add(1),
            ));
        }
    }

    // Merge overlapping or nearby boxes (within `gap` pixels) until fixpoint.
    let mut merged = true;
    while merged && boxes.len() > 1 {
        merged = false;
        let mut i = 0;
        while i < boxes.len() {
            let mut j = i + 1;
            while j < boxes.len() {
                if boxes[i].within_gap(&boxes[j], gap) {
                    boxes[i] = boxes[i].union(&boxes[j]);
                    boxes.swap_remove(j);
                    merged = true;
                } else {
                    j += 1;
                }
            }
            i += 1;
        }
    }

    if max_boxes > 0 && boxes.len() > max_boxes {
        boxes.sort_by_key(|a| std::cmp::Reverse(a.area()));
        boxes.truncate(max_boxes);
    }

    boxes.sort_by_key(|b| (b.y, b.x));
    boxes
}

/// Draw a `thickness`-px axis-aligned rectangle outline onto an RGBA buffer (clamped to bounds).
fn draw_box_outline(
    rgba: &mut [u8],
    width: u32,
    height: u32,
    b: PixelBox,
    color: [u8; 4],
    thickness: u32,
) {
    if width == 0 || height == 0 || b.w == 0 || b.h == 0 || thickness == 0 {
        return;
    }
    let x0 = b.x.min(width - 1);
    let y0 = b.y.min(height - 1);
    let x1 = b.x2().saturating_sub(1).min(width - 1);
    let y1 = b.y2().saturating_sub(1).min(height - 1);
    let w_usize = width as usize;

    let mut set_px = |x: u32, y: u32| {
        let idx = (y as usize * w_usize + x as usize) * 4;
        rgba[idx..idx + 4].copy_from_slice(&color);
    };

    for t in 0..thickness {
        let top = y0.saturating_sub(t);
        let bot = y1.saturating_add(t).min(height - 1);
        let left = x0.saturating_sub(t);
        let right = x1.saturating_add(t).min(width - 1);

        for x in left..=right {
            set_px(x, top);
            set_px(x, bot);
        }
        for y in top..=bot {
            set_px(left, y);
            set_px(right, y);
        }
    }
}

fn read_bounded_file(path: &Path) -> Result<Vec<u8>, VisualDiffError> {
    let file = File::open(path).map_err(|e| VisualDiffError::Io {
        path: Some(path.display().to_string()),
        message: e.to_string(),
    })?;
    let mut buf = Vec::new();
    file.take(MAX_PNG_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| VisualDiffError::Io {
            path: Some(path.display().to_string()),
            message: e.to_string(),
        })?;
    if buf.len() as u64 > MAX_PNG_BYTES {
        return Err(VisualDiffError::Io {
            path: Some(path.display().to_string()),
            message: format!("file exceeds {} MiB limit", MAX_PNG_BYTES / (1024 * 1024)),
        });
    }
    Ok(buf)
}

fn save_annotated(out_path: &Path, png_bytes: &[u8]) -> Result<String, VisualDiffError> {
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| VisualDiffError::Io {
            path: Some(parent.display().to_string()),
            message: e.to_string(),
        })?;
    }
    std::fs::write(out_path, png_bytes).map_err(|e| VisualDiffError::Io {
        path: Some(out_path.display().to_string()),
        message: e.to_string(),
    })?;
    Ok(out_path.display().to_string())
}

/// Compare two PNG files on disk; optionally write the annotated diff PNG to `out_path`.
pub fn compare_png_files(
    baseline: &Path,
    current: &Path,
    opts: &VisualDiffOptions,
    out_path: Option<&Path>,
) -> Result<VisualDiffReport, VisualDiffError> {
    let base_bytes = read_bounded_file(baseline)?;
    let curr_bytes = read_bounded_file(current)?;
    let mut out = compare_png_bytes(&base_bytes, &curr_bytes, opts, out_path.is_some())?;
    if let (Some(path), Some(png_bytes)) = (out_path, out.annotated_png.as_deref()) {
        out.report.diff_image_path = Some(save_annotated(path, png_bytes)?);
    }
    Ok(out.report)
}

/// Compare a baseline PNG file on disk against in-memory PNG bytes (e.g. a live capture).
pub fn compare_png_file_and_bytes(
    baseline: &Path,
    current_png: &[u8],
    opts: &VisualDiffOptions,
    out_path: Option<&Path>,
) -> Result<VisualDiffReport, VisualDiffError> {
    let base_bytes = read_bounded_file(baseline)?;
    let mut out = compare_png_bytes(&base_bytes, current_png, opts, out_path.is_some())?;
    if let (Some(path), Some(png_bytes)) = (out_path, out.annotated_png.as_deref()) {
        out.report.diff_image_path = Some(save_annotated(path, png_bytes)?);
    }
    Ok(out.report)
}

/// Format a concise, low-token summary of a [`VisualDiffReport`] for MCP and CLI output.
pub fn format_summary(report: &VisualDiffReport) -> String {
    let boxes_json =
        serde_json::to_string(&report.changed_boxes).unwrap_or_else(|_| "[]".to_string());
    let mut out = format!(
        "# visual_diff: {}x{} px · {:.2}% changed ({}/{} px, threshold {}) · {} region{}\nchanged_boxes: {boxes_json}\n",
        report.width,
        report.height,
        report.changed_pct,
        report.diff_pixels,
        report.total_pixels,
        report.threshold,
        report.changed_boxes.len(),
        if report.changed_boxes.len() == 1 { "" } else { "s" }
    );
    if let Some(path) = &report.diff_image_path {
        out.push_str(&format!("diff_image: {path}\n"));
    }
    out
}

/// Decode standard base64 (ignoring ASCII whitespace, supporting `=` padding) into raw bytes.
pub fn decode_b64(s: &str) -> Result<Vec<u8>, String> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        let mut n = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = if c == b'=' {
                0
            } else {
                val(c).ok_or("bad base64")?
            };
            n |= v << (18 - 6 * i);
        }
        let b = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&b[..3usize.saturating_sub(pad).min(chunk.len().saturating_sub(1))]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_rgba(w: u32, h: u32, color: [u8; 4]) -> Vec<u8> {
        let mut buf = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..(w * h) {
            buf.extend_from_slice(&color);
        }
        buf
    }

    fn paint_rect(buf: &mut [u8], w: u32, rect: PixelBox, color: [u8; 4]) {
        for y in rect.y..rect.y2() {
            for x in rect.x..rect.x2() {
                let idx = ((y * w + x) * 4) as usize;
                buf[idx..idx + 4].copy_from_slice(&color);
            }
        }
    }

    #[test]
    fn identical_images_report_zero_diff_and_no_boxes() {
        let rgba = solid_rgba(120, 80, [30, 40, 50, 255]);
        let png = encode_rgba_png(120, 80, &rgba).unwrap();

        let out = compare_png_bytes(&png, &png, &VisualDiffOptions::default(), true).unwrap();
        assert_eq!(out.report.width, 120);
        assert_eq!(out.report.height, 80);
        assert_eq!(out.report.diff_pixels, 0);
        assert_eq!(out.report.total_pixels, 120 * 80);
        assert_eq!(out.report.changed_pct, 0.0);
        assert!(out.report.changed_boxes.is_empty());
        assert!(out.annotated_png.is_some());
    }

    #[test]
    fn single_changed_region_produces_exact_bounding_box_and_annotated_png() {
        let base_rgba = solid_rgba(200, 120, [24, 24, 28, 255]);
        let mut curr_rgba = base_rgba.clone();
        let region = PixelBox::new(35, 22, 48, 30);
        paint_rect(&mut curr_rgba, 200, region, [240, 240, 245, 255]);

        let base_png = encode_rgba_png(200, 120, &base_rgba).unwrap();
        let curr_png = encode_rgba_png(200, 120, &curr_rgba).unwrap();

        let out = compare_png_bytes(&base_png, &curr_png, &VisualDiffOptions::default(), true)
            .unwrap();
        assert_eq!(out.report.diff_pixels, 48 * 30);
        assert_eq!(out.report.total_pixels, 200 * 120);
        assert!((out.report.changed_pct - 6.0).abs() < 1e-9);
        assert_eq!(out.report.changed_boxes, vec![region]);

        let annotated = out.annotated_png.expect("annotated png requested");
        let decoded = decode_png_rgba(&annotated).unwrap();
        assert_eq!(decoded.width, 200);
        assert_eq!(decoded.height, 120);
        // Cyan outline should appear on the top-left corner of the bounding box.
        let corner_idx = ((region.y * 200 + region.x) * 4) as usize;
        assert_eq!(&decoded.data[corner_idx..corner_idx + 4], &[0, 230, 255, 255]);
    }

    #[test]
    fn below_threshold_antialiasing_jitter_is_ignored() {
        let base_rgba = solid_rgba(100, 60, [100, 100, 100, 255]);
        let mut curr_rgba = base_rgba.clone();
        // Subpixel jitter of +/- 8 per channel (<= default threshold 12).
        paint_rect(
            &mut curr_rgba,
            100,
            PixelBox::new(10, 10, 40, 20),
            [108, 92, 105, 255],
        );

        let base_png = encode_rgba_png(100, 60, &base_rgba).unwrap();
        let curr_png = encode_rgba_png(100, 60, &curr_rgba).unwrap();

        let out = compare_png_bytes(&base_png, &curr_png, &VisualDiffOptions::default(), false)
            .unwrap();
        assert_eq!(out.report.diff_pixels, 0);
        assert_eq!(out.report.changed_pct, 0.0);
        assert!(out.report.changed_boxes.is_empty());

        // Lowering threshold to 4 catches the same 8-level delta.
        let strict = VisualDiffOptions {
            threshold: 4,
            ..Default::default()
        };
        let out_strict = compare_png_bytes(&base_png, &curr_png, &strict, false).unwrap();
        assert_eq!(out_strict.report.diff_pixels, 40 * 20);
        assert_eq!(
            out_strict.report.changed_boxes,
            vec![PixelBox::new(10, 10, 40, 20)]
        );
    }

    #[test]
    fn clusters_nearby_regions_and_keeps_distant_regions_separate() {
        let base_rgba = solid_rgba(300, 200, [20, 20, 20, 255]);
        let mut curr_rgba = base_rgba.clone();
        // Two nearby glyphs 6 px apart -> merged under default gap 16 px.
        paint_rect(
            &mut curr_rgba,
            300,
            PixelBox::new(20, 20, 10, 14),
            [250, 250, 250, 255],
        );
        paint_rect(
            &mut curr_rgba,
            300,
            PixelBox::new(36, 20, 12, 14),
            [250, 250, 250, 255],
        );
        // One distant button far to the bottom-right -> stays separate.
        let distant = PixelBox::new(210, 150, 50, 24);
        paint_rect(&mut curr_rgba, 300, distant, [80, 180, 255, 255]);

        let base_png = encode_rgba_png(300, 200, &base_rgba).unwrap();
        let curr_png = encode_rgba_png(300, 200, &curr_rgba).unwrap();

        let out = compare_png_bytes(&base_png, &curr_png, &VisualDiffOptions::default(), false)
            .unwrap();
        assert_eq!(
            out.report.changed_boxes,
            vec![PixelBox::new(20, 20, 28, 14), distant]
        );
    }

    #[test]
    fn mismatched_dimensions_return_clean_error_without_panicking() {
        let a = encode_rgba_png(100, 80, &solid_rgba(100, 80, [0, 0, 0, 255])).unwrap();
        let b = encode_rgba_png(120, 90, &solid_rgba(120, 90, [0, 0, 0, 255])).unwrap();

        let err = compare_png_bytes(&a, &b, &VisualDiffOptions::default(), false).unwrap_err();
        assert_eq!(
            err,
            VisualDiffError::DimensionMismatch {
                baseline_width: 100,
                baseline_height: 80,
                current_width: 120,
                current_height: 90,
            }
        );
        assert!(err.to_string().contains("100x80"));
        assert!(err.to_string().contains("120x90"));
    }

    #[test]
    fn compare_png_files_writes_annotated_diff_to_disk() {
        let dir = std::env::temp_dir().join(format!(
            "axle-vdiff-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.png");
        let curr_path = dir.join("curr.png");
        let diff_path = dir.join("diff.png");

        let base_rgba = solid_rgba(80, 60, [10, 10, 10, 255]);
        let mut curr_rgba = base_rgba.clone();
        paint_rect(
            &mut curr_rgba,
            80,
            PixelBox::new(15, 10, 20, 15),
            [255, 255, 255, 255],
        );
        std::fs::write(&base_path, encode_rgba_png(80, 60, &base_rgba).unwrap()).unwrap();
        std::fs::write(&curr_path, encode_rgba_png(80, 60, &curr_rgba).unwrap()).unwrap();

        let report = compare_png_files(
            &base_path,
            &curr_path,
            &VisualDiffOptions::default(),
            Some(&diff_path),
        )
        .unwrap();
        assert_eq!(report.changed_boxes, vec![PixelBox::new(15, 10, 20, 15)]);
        assert_eq!(
            report.diff_image_path.as_deref(),
            Some(diff_path.to_string_lossy().as_ref())
        );
        assert!(diff_path.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decode_b64_handles_padding_whitespace_and_invalid_input() {
        assert_eq!(decode_b64("SGVsbG8=").unwrap(), b"Hello");
        assert_eq!(
            decode_b64("SGVs\nbG8sIHdvcmxkIQ==").unwrap(),
            b"Hello, world!"
        );
        assert_eq!(decode_b64("").unwrap(), b"");
        assert!(decode_b64("!!!").is_err());
    }
}
