//! Custom-drawn UI (decision 0003). OCR of the regions no AX element covers and of the app's
//! pop-ups; text targets resolved per step; the pixel settle; and the before/after pixel
//! comparison with a per-window mask of areas that change by themselves (an animated viewport).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axle_core::custom::{self, TextLine};
use axle_core::Rect;
use axle_proto::{OcrLine, Pixels, TextTarget};

use crate::capture::{self, Read};

/// Pixel comparison: captures at 0.5 px/pt hashed in 8-px tiles, so 16-pt tiles.
const PIX_SCALE: f64 = 0.5;
const TILE_PX: usize = 8;
const TILE_PT: f64 = TILE_PX as f64 / PIX_SCALE;
/// A tile that changed while axle was idle stays masked for this many acts after it last did.
const MASK_ACTS: u8 = 5;

/// Upscale for a region: 3× for small ones (spike S5), less for big ones so one read stays
/// near 6 megapixels.
pub fn upscale_for(r: &Rect) -> f64 {
    (6.0e6 / (r.w * r.h).max(1.0)).sqrt().clamp(1.0, 3.0)
}

/// OCR of `rect` (window points; the whole window if `None`) of window `id` at `origin`.
/// Uses the lazy `SCStream` incremental OCR cache when available, falling back cleanly to
/// one-shot `SCScreenshotManager` capture + Vision OCR.
pub fn read_window(
    id: u32,
    origin: (f64, f64),
    rect: Option<Rect>,
    up: f64,
    words: bool,
) -> Result<Vec<Read>, String> {
    read_window_level(id, origin, rect, up, words, false)
}

/// OCR of `rect` with explicit Vision recognition level (`fast = true` uses
/// `VNRequestTextRecognitionLevelFast` for low-latency targeting).
pub fn read_window_level(
    id: u32,
    origin: (f64, f64),
    rect: Option<Rect>,
    up: f64,
    words: bool,
    fast: bool,
) -> Result<Vec<Read>, String> {
    let opts = crate::incremental_ocr::IncrementalOcrOptions {
        fast,
        words,
        upscale: Some(up),
        max_dim: 8000,
        allow_stream: true,
    };
    let out = match rect {
        Some(r) => crate::incremental_ocr::ocr_region_incremental(id, origin, r, &opts),
        None => {
            // Whole-window size is inferred from the active stream frame when available;
            // `DirectFallback` ignores `win_size_pt` if `upscale` is explicitly set.
            crate::incremental_ocr::ocr_window_incremental(id, origin, (1.0, 1.0), &opts)
        }
    };
    match out {
        Ok(res) => Ok(res.reads),
        Err(_) => {
            let shot = capture::capture(id, origin, rect, Some(up), Some(8000))?;
            capture::ocr_words(&shot, origin, fast, words)
        }
    }
}

/// OCR of each of the app's pop-ups; boxes in window points of the window at `origin`.
pub fn read_popups(pid: i32, origin: (f64, f64), words: bool) -> Vec<Read> {
    read_popups_level(pid, origin, words, false)
}

pub fn read_popups_level(pid: i32, origin: (f64, f64), words: bool, fast: bool) -> Vec<Read> {
    let mut out = Vec::new();
    for p in crate::apps::popups(pid) {
        let up = upscale_for(&p.frame);
        if let Ok(shot) = capture::capture(p.id, (p.frame.x, p.frame.y), None, Some(up), Some(8000)) {
            if let Ok(rs) = capture::ocr_words(&shot, origin, fast, words) {
                out.extend(rs.into_iter().map(|mut r| {
                    r.line.popup = Some(p.id);
                    r
                }));
            }
        }
    }
    out
}

/// OCR of the regions, in parallel; results in region order (reading order kept per region).
pub fn read_regions(id: u32, origin: (f64, f64), regions: &[Rect], words: bool) -> Vec<Read> {
    read_regions_level(id, origin, regions, words, false)
}

pub fn read_regions_level(
    id: u32,
    origin: (f64, f64),
    regions: &[Rect],
    words: bool,
    fast: bool,
) -> Vec<Read> {
    let parts: Vec<Vec<Read>> = std::thread::scope(|sc| {
        let hs: Vec<_> = regions
            .iter()
            .map(|r| {
                sc.spawn(move || {
                    read_window_level(id, origin, Some(*r), upscale_for(r), words, fast)
                        .unwrap_or_default()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    parts.into_iter().flatten().collect()
}

/// The window outside the custom-drawn regions, in bounded pieces read in parallel (one big
/// image that holds a 3D viewport makes Vision misread small text, or read it as rotated
/// garbage; a crop of a panel reads exactly). Lines already in `already`, or read twice where
/// pieces overlap, are dropped.
pub fn read_outside(
    id: u32,
    origin: (f64, f64),
    size: (f64, f64),
    regions: &[Rect],
    words: bool,
    already: &[Read],
) -> Vec<Read> {
    let rects = custom::outside_regions(size, regions, 6.0, (1300.0, 600.0));
    let parts: Vec<Vec<Read>> = std::thread::scope(|sc| {
        // AX-covered areas hold standard UI text: 2× crops read it exactly (3× costs twice as
        // much for nothing).
        let hs: Vec<_> = rects
            .iter()
            .map(|r| {
                sc.spawn(move || {
                    read_window(id, origin, Some(*r), upscale_for(r).min(2.0), words).unwrap_or_default()
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap_or_default()).collect()
    });
    crate::log::log(&format!("read outside the regions: {} pieces", rects.len()));
    let mut kept: Vec<TextLine> = to_lines(already);
    let mut out: Vec<Read> = Vec::new();
    for r in parts.into_iter().flatten() {
        let one = to_lines(std::slice::from_ref(&r));
        let n = kept.len();
        kept = custom::dedupe([std::mem::take(&mut kept), one.clone()].concat());
        if kept.len() > n {
            out.push(r);
        }
    }
    out
}

/// Where a text target landed.
pub struct Hit {
    /// Window points (center plus the offset).
    pub x: f64,
    pub y: f64,
    /// The pop-up it was found in.
    pub popup: Option<u32>,
    pub line: OcrLine,
    /// Matched only allowing an OCR misread (the note says so).
    pub fuzzy: bool,
}

fn show_line(l: &OcrLine) -> String {
    let f = l.frame;
    let w = l.popup.map(|p| format!(" in pop-up {p}")).unwrap_or_default();
    format!(
        "{:?} @{},{},{},{}{w}",
        axle_core::serialize::clip(&l.text, 60),
        f.x,
        f.y,
        f.w,
        f.h
    )
}

fn to_lines(rs: &[Read]) -> Vec<TextLine> {
    rs.iter()
        .map(|r| TextLine {
            text: r.line.text.clone(),
            frame: r.line.frame,
            words: r.words.clone(),
        })
        .collect()
}

fn intersects(a: &Rect, b: &Rect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// Find the center of the nearest OCR cell to the right of `anchor` on the same row.
pub(crate) fn find_next_column_center(anchor: &Rect, seen: &[OcrLine]) -> Option<(f64, f64)> {
    let (_, ay) = anchor.center();
    let row_tol = anchor.h.max(16.0) * 0.85;
    let right_edge = anchor.x + anchor.w - 4.0;
    seen.iter()
        .filter(|l| l.frame.x >= right_edge && (l.frame.center().1 - ay).abs() <= row_tol)
        .min_by(|a, b| a.frame.x.total_cmp(&b.frame.x))
        .map(|l| l.frame.center())
}

/// Return true if `candidate` lies on the same row to the right of at least one `anchor_text` line.
pub(crate) fn is_right_of_anchor(candidate: &Rect, seen: &[OcrLine], anchor_text: &str) -> bool {
    let needle = anchor_text.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return true;
    }
    let (_, cy) = candidate.center();
    seen.iter().any(|l| {
        if !l.text.to_ascii_lowercase().contains(&needle) {
            return false;
        }
        let row_tol = l.frame.h.max(16.0) * 0.85;
        let right_edge = l.frame.x + l.frame.w - 4.0;
        candidate.x >= right_edge && (cy - l.frame.center().1).abs() <= row_tol
    })
}

/// Resolve a text target now: settle the pixels, try fast Vision OCR first (`VNRequestTextRecognitionLevelFast`)
/// and automatically fall back to accurate OCR if no exact match was found; match, and refuse unless
/// exactly one match (or `nth`). Never falls back to a different text.
pub fn resolve(
    pid: i32,
    win_id: u32,
    origin: (f64, f64),
    win_size: (f64, f64),
    regions: &[Rect],
    t: &TextTarget,
) -> Result<Hit, String> {
    if t.text.split_whitespace().next().is_none() {
        return Err("the text target is empty".into());
    }
    let t0 = Instant::now();
    let settle = settle_pixels(win_id, origin, regions, Duration::from_millis(600));
    let exact = |hits: &[Found]| hits.iter().any(|h| !h.1.fuzzy);
    type Found = (TextLine, custom::TextHit, OcrLine);
    fn search(reads: &[Read], query: &str, seen: &mut Vec<OcrLine>, hits: &mut Vec<Found>) -> bool {
        let lines = to_lines(reads);
        let found = custom::find_text(&lines, query);
        seen.extend(reads.iter().map(|r| r.line.clone()));
        let any = !found.is_empty();
        for h in found {
            hits.push((lines[h.line].clone(), h.clone(), reads[h.line].line.clone()));
        }
        any
    }

    let mut seen: Vec<OcrLine> = Vec::new();
    let mut hits: Vec<Found> = Vec::new();
    let mut last_sources: Vec<Vec<Read>> = Vec::new();
    let mut t_pop = 0u128;
    let mut t_src = 0u128;

    for fast in [true, false] {
        seen.clear();
        hits.clear();
        let popups = read_popups_level(pid, origin, true, fast);
        t_pop = t0.elapsed().as_millis();
        let mut sources: Vec<Vec<Read>> = Vec::new();
        match t.within {
            Some(w) => {
                sources.push(
                    popups
                        .into_iter()
                        .filter(|r| intersects(&r.line.frame, &w))
                        .collect(),
                );
                sources.push(read_window_level(
                    win_id,
                    origin,
                    Some(w),
                    upscale_for(&w),
                    true,
                    fast,
                )?);
            }
            None => {
                sources.push(popups);
                if !regions.is_empty() {
                    sources.push(read_regions_level(win_id, origin, regions, true, fast));
                }
            }
        }
        t_src = t0.elapsed().as_millis();
        for (k, src) in sources.iter().enumerate() {
            if search(src, &t.text, &mut seen, &mut hits)
                && exact(&hits)
                && (k == 0 || t.within.is_some())
            {
                break;
            }
        }
        last_sources = sources;
        if exact(&hits) {
            break;
        }
    }

    // Nothing exact in the pop-ups or the custom-drawn regions: read the rest of the window.
    if !exact(&hits) && t.within.is_none() {
        let already: Vec<Read> = last_sources.iter().skip(1).flatten().cloned().collect();
        let rest = read_outside(win_id, origin, win_size, regions, true, &already);
        search(&rest, &t.text, &mut seen, &mut hits);
    }
    if let Some(anchor) = t.right_of.as_deref() {
        hits.retain(|h| is_right_of_anchor(&h.1.frame, &seen, anchor));
    }
    crate::log::log(&format!("text target: settle {settle} ms, pop-ups by {t_pop} ms, regions by {t_src} ms, done {} ms, {} hits", t0.elapsed().as_millis(), hits.len()));
    // The find_text order across sources too: exact whole, exact partial, fuzzy whole, fuzzy
    // partial (stable: pop-ups, then reading order, within each group).
    hits.sort_by_key(|h| (h.1.fuzzy, !h.1.whole));
    let only: Vec<custom::TextHit> = hits.iter().map(|h| h.1.clone()).collect();
    let pick = match custom::pick(&only, t.nth) {
        Some(k) => k,
        None if hits.is_empty() => {
            let q: Vec<String> = t.text.split_whitespace().map(|w| w.to_lowercase()).collect();
            let mut near: Vec<&OcrLine> = seen
                .iter()
                .filter(|l| q.iter().any(|w| l.text.to_lowercase().contains(w.as_str())))
                .take(6)
                .collect();
            if near.is_empty() {
                near = seen.iter().take(6).collect();
            }
            let list: Vec<String> = near.iter().map(|l| show_line(l)).collect();
            return Err(format!(
                "no text {:?} on screen ({} lines read); {}: {}",
                axle_core::serialize::clip(&t.text, 60),
                seen.len(),
                if near.is_empty() {
                    "nothing was read"
                } else {
                    "closest"
                },
                list.join(", ")
            ));
        }
        None => {
            let list: Vec<String> = hits
                .iter()
                .enumerate()
                .map(|(k, h)| {
                    let how = match (h.1.whole, h.1.fuzzy) {
                        (true, false) => "",
                        (false, false) => " (inside a longer line)",
                        (true, true) => " (close: an OCR misread?)",
                        (false, true) => " (close, inside a longer line)",
                    };
                    format!(
                        "{k}: {}{how}",
                        show_line(&OcrLine {
                            frame: h.1.frame,
                            ..h.2.clone()
                        })
                    )
                })
                .collect();
            return Err(match t.nth {
                Some(k) => format!(
                    "nth {k} but only {} matches for {:?}: {}",
                    hits.len(),
                    axle_core::serialize::clip(&t.text, 60),
                    list.join(", ")
                ),
                None => format!(
                    "{} matches for {:?}: {}; pick one with nth or narrow with within",
                    hits.len(),
                    axle_core::serialize::clip(&t.text, 60),
                    list.join(", ")
                ),
            });
        }
    };
    let (_, h, line) = &hits[pick];
    let (base_x, base_y) = if t.next_column {
        find_next_column_center(&h.frame, &seen).unwrap_or_else(|| {
            let (_, cy) = h.frame.center();
            (h.frame.x + h.frame.w + 80.0, cy)
        })
    } else {
        h.frame.center()
    };
    let (x, y) = (base_x + t.dx, base_y + t.dy);
    match line.popup {
        Some(p) => {
            let inside = crate::apps::popups(pid).iter().any(|w| {
                w.id == p && {
                    let (gx, gy) = (origin.0 + x, origin.1 + y);
                    gx >= w.frame.x
                        && gx < w.frame.x + w.frame.w
                        && gy >= w.frame.y
                        && gy < w.frame.y + w.frame.h
                }
            });
            if !inside {
                return Err(format!(
                    "{} plus dx {}, dy {} falls outside its pop-up",
                    show_line(line),
                    t.dx,
                    t.dy
                ));
            }
        }
        None => {
            if x < 0.0 || y < 0.0 || x >= win_size.0 || y >= win_size.1 {
                return Err(format!(
                    "{} plus dx {}, dy {} falls outside the window",
                    show_line(line),
                    t.dx,
                    t.dy
                ));
            }
        }
    }
    Ok(Hit {
        x,
        y,
        popup: line.popup,
        line: OcrLine {
            frame: h.frame,
            ..line.clone()
        },
        fuzzy: h.fuzzy,
    })
}

/// Low-res tile hashes of window `id` (the whole window), along with whether the capture was
/// served from `stream_watch`'s in-RAM BGRA frame (`true`) or one-shot `SCScreenshotManager`
/// (`false`). Never forces one-shot capture against an active `SCStream`.
fn hashes_tracking_source(id: u32, origin: (f64, f64)) -> Option<((Vec<u64>, usize), bool)> {
    let (shot, from_stream) =
        capture::capture_tracking_source(id, origin, None, None, Some(PIX_SCALE), None).ok()?;
    let (h, cols) = capture::tile_hashes(&shot.image, TILE_PX);
    Some(((h, cols as usize), from_stream))
}

/// Pure guard: diff two tile-hash grids only when both were rendered by the same capture source
/// (`stream_watch` CGBitmapContext vs one-shot `SCScreenshotManager`) and have equal tile counts.
pub(crate) fn diff_if_same_source(
    a: &[u64],
    a_stream: bool,
    b: &[u64],
    b_stream: bool,
) -> Option<Vec<usize>> {
    if a_stream != b_stream || a.len() != b.len() {
        return None;
    }
    Some(custom::changed_tiles(a, b))
}

/// Pure probe resolver for `begin`: when the capture source stays constant across the idle probe,
/// returns `(h0, h0_stream, changed_tiles)`; if the source switched mid-probe, re-baselines to
/// `(h0b, h0b_stream, [])` so mismatched downscalers are never diffed.
pub(crate) fn resolve_begin_probe(
    h0: (Vec<u64>, usize),
    h0_stream: bool,
    h0b: (Vec<u64>, usize),
    h0b_stream: bool,
) -> ((Vec<u64>, usize), bool, Vec<usize>) {
    match diff_if_same_source(&h0.0, h0_stream, &h0b.0, h0b_stream) {
        Some(idle) => (h0, h0_stream, idle),
        None => (h0b, h0b_stream, Vec::new()),
    }
}

/// Pure timing delays `(begin_idle_ms, finish_pre_h1_ms, finish_h1_to_h2_ms)` accounting for
/// `SCStream`'s 100 ms `minimumFrameInterval` (10 FPS) so stream-backed probes never alias with
/// a single frame interval:
/// - Stream active: 220 ms first-act idle probe (>2 intervals), +60 ms pre-h1 (total 120 ms with
///   `act.rs`'s 60 ms post-unfocus sleep), and 140 ms between `h1` and `h2`.
/// - One-shot: 150 ms, 0 ms, 100 ms (existing timings).
pub(crate) fn stream_cadence_delays_ms(from_stream: bool) -> (u64, u64, u64) {
    if from_stream {
        (220, 60, 140)
    } else {
        (150, 0, 100)
    }
}

/// Tiles (indices) whose 16-pt cell lies inside one of `regions`.
fn tiles_in(regions: &[Rect], n: usize, cols: usize) -> Vec<bool> {
    custom::tiles_inside(regions, n, cols, TILE_PT)
}

type Key = (i64, i64, i64, i64);

fn key(r: &Rect) -> Key {
    (r.x as i64, r.y as i64, r.w as i64, r.h as i64)
}

#[derive(Default)]
struct WinPix {
    /// The last after-capture (hashes, columns).
    last: Option<(Vec<u64>, usize)>,
    /// Whether `last` was produced from `stream_watch`'s BGRA cropper (must match before diffing).
    last_from_stream: bool,
    /// Regions that change by themselves (a 3D viewport), masked whole, with how many more
    /// acts they stay masked.
    animated: HashMap<Key, u8>,
    /// Single masked tiles (a caret, a spinner), with a one-tile margin.
    noisy: HashMap<usize, u8>,
}

/// Tiles that changed with nothing done: a region with 3 or more of them animates (masked
/// whole); fewer are masked one by one, with their neighbours.
fn learn(st: &mut WinPix, idle: &[usize], regions: &[Rect], n: usize, cols: usize) {
    for r in regions {
        let inside = tiles_in(std::slice::from_ref(r), n, cols);
        let here: Vec<usize> = idle
            .iter()
            .copied()
            .filter(|i| inside.get(*i) == Some(&true))
            .collect();
        if here.len() >= 3 {
            st.animated.insert(key(r), MASK_ACTS);
        } else {
            for i in here {
                let (c, row) = ((i % cols) as i64, (i / cols) as i64);
                for dr in -1..=1 {
                    for dc in -1..=1 {
                        let (nc, nr) = (c + dc, row + dr);
                        if nc >= 0
                            && nr >= 0
                            && (nc as usize) < cols
                            && (nr as usize * cols + nc as usize) < n
                        {
                            st.noisy.insert(nr as usize * cols + nc as usize, MASK_ACTS);
                        }
                    }
                }
            }
        }
    }
}

/// Per tile: masked (in an animated region, or a noisy tile).
fn masked(st: &WinPix, regions: &[Rect], n: usize, cols: usize) -> Vec<bool> {
    let anim: Vec<Rect> = regions
        .iter()
        .filter(|r| st.animated.contains_key(&key(r)))
        .copied()
        .collect();
    let in_anim = tiles_in(&anim, n, cols);
    (0..n).map(|i| in_anim[i] || st.noisy.contains_key(&i)).collect()
}

static PIX: Mutex<Option<HashMap<u32, WinPix>>> = Mutex::new(None);

/// Wait until two captures 60 ms apart agree inside `regions`, outside the mask (≤ `cap`).
/// When a lazy `SCStream` watcher is already active for `id`, uses dirty-rect stream quiet
/// detection directly (respecting any learned animated-region mask) instead of polling
/// `SCScreenshotManager`.
pub fn settle_pixels(id: u32, origin: (f64, f64), regions: &[Rect], cap: Duration) -> u64 {
    if regions.is_empty() {
        return 0;
    }
    let unmasked: Vec<Rect> = {
        let g = PIX.lock().unwrap();
        match g.as_ref().and_then(|m| m.get(&id)) {
            Some(w) => regions
                .iter()
                .filter(|r| !w.animated.contains_key(&key(r)))
                .copied()
                .collect(),
            None => regions.to_vec(),
        }
    };
    if unmasked.is_empty() {
        return 0;
    }
    if let Some((waited_ms, settled)) =
        crate::stream_watch::wait_for_quiet(id, &unmasked, Duration::from_millis(60), cap)
    {
        if settled || waited_ms >= cap.as_millis() as u64 {
            return waited_ms;
        }
    }
    let t = Instant::now();
    let Some((mut prev, mut prev_stream)) = hashes_tracking_source(id, origin) else {
        return 0;
    };
    let (n, cols) = (prev.0.len(), prev.1);
    let inside = tiles_in(regions, n, cols);
    let mask = PIX
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&id))
        .map(|w| masked(w, regions, n, cols))
        .unwrap_or_else(|| vec![false; n]);
    while t.elapsed() < cap {
        std::thread::sleep(Duration::from_millis(60));
        let Some((cur, cur_stream)) = hashes_tracking_source(id, origin) else {
            break;
        };
        let moving = match diff_if_same_source(&prev.0, prev_stream, &cur.0, cur_stream) {
            Some(ch) => ch.into_iter().any(|i| inside[i] && !mask[i]),
            None => true,
        };
        prev = cur;
        prev_stream = cur_stream;
        if !moving {
            break;
        }
    }
    t.elapsed().as_millis() as u64
}

/// The baseline of an act, taken before its first step.
pub struct Baseline {
    id: u32,
    origin: (f64, f64),
    regions: Vec<Rect>,
    hashes: (Vec<u64>, usize),
    ms: u64,
    /// Every region was flat at the baseline.
    blank: bool,
    /// Whether `hashes` was captured via an active `stream_watch` BGRA frame.
    from_stream: bool,
}

/// Take the baseline, and learn what changed while axle was idle (since the last act's
/// after-capture; on a window's first act, over 150 ms or 220 ms when stream-backed).
pub fn begin(id: u32, origin: (f64, f64), regions: &[Rect]) -> Option<Baseline> {
    if regions.is_empty() {
        return None;
    }
    let t = Instant::now();
    let (mut h0, mut from_stream) = hashes_tracking_source(id, origin)?;
    // Every region one flat color (blank space no AX element covers): nothing drawn to learn
    // from. Skip the idle learning and the second after-capture; `finish` still compares one
    // after-capture with this baseline, so a region the act paints is reported.
    if regions
        .iter()
        .all(|r| custom::flat_region(r, &h0.0, h0.1, TILE_PT))
    {
        return Some(Baseline {
            id,
            origin,
            regions: regions.to_vec(),
            hashes: h0,
            ms: t.elapsed().as_millis() as u64,
            blank: true,
            from_stream,
        });
    }
    let last = PIX
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&id))
        .filter(|w| w.last_from_stream == from_stream)
        .and_then(|w| w.last.clone());
    let idle: Vec<usize> = match last {
        Some(last) if last.0.len() == h0.0.len() => custom::changed_tiles(&last.0, &h0.0),
        _ => {
            let (idle_probe_ms, _, _) = stream_cadence_delays_ms(from_stream);
            std::thread::sleep(Duration::from_millis(idle_probe_ms));
            let (h0b, h0b_stream) = hashes_tracking_source(id, origin)?;
            let (base_h, base_stream, diff) = resolve_begin_probe(h0, from_stream, h0b, h0b_stream);
            h0 = base_h;
            from_stream = base_stream;
            diff
        }
    };
    let mut g = PIX.lock().unwrap();
    let st = g.get_or_insert_with(HashMap::new).entry(id).or_default();
    if st.last.as_ref().is_some_and(|l| l.0.len() != h0.0.len()) {
        // The window changed size: the old tiles mean nothing.
        st.noisy.clear();
        st.animated.clear();
    }
    st.noisy.retain(|_, left| {
        *left = left.saturating_sub(1);
        *left > 0
    });
    st.animated.retain(|_, left| {
        *left = left.saturating_sub(1);
        *left > 0
    });
    learn(st, &idle, regions, h0.0.len(), h0.1);
    Some(Baseline {
        id,
        origin,
        regions: regions.to_vec(),
        hashes: h0,
        ms: t.elapsed().as_millis() as u64,
        blank: false,
        from_stream,
    })
}

/// Compare with the baseline after the batch settled. A second capture 100 ms later (140 ms when
/// stream-backed to clear the 100 ms `SCStream` cadence) catches what is still moving by itself;
/// that joins the mask and is not reported as changed.
pub fn finish(b: Baseline) -> Option<Pixels> {
    let t = Instant::now();
    // When an `SCStream` watcher is active, pad past one 100 ms stream interval after `act.rs`'s
    // 60 ms post-unfocus sleep so `h1` never reads a stale pre-unfocus/pre-paint frame.
    let (_, pre_h1_ms, _) = stream_cadence_delays_ms(crate::stream_watch::is_watching(b.id));
    if pre_h1_ms > 0 {
        std::thread::sleep(Duration::from_millis(pre_h1_ms));
    }
    let (h1, h1_from_stream) = hashes_tracking_source(b.id, b.origin)?;
    if b.blank {
        let (n, cols) = (h1.0.len(), h1.1);
        let inside = tiles_in(&b.regions, n, cols);
        let all = Rect::new(0.0, 0.0, 1e6, 1e6);
        let changed = if h1_from_stream != b.from_stream {
            None
        } else if let Some(ch) = diff_if_same_source(&b.hashes.0, b.from_stream, &h1.0, h1_from_stream) {
            let ch: Vec<usize> = ch.into_iter().filter(|&i| inside[i]).collect();
            Some(custom::tile_groups(&ch, cols, TILE_PT, (0.0, 0.0), all))
        } else {
            Some(b.regions.clone())
        };
        let tiles = inside.iter().filter(|v| **v).count() as u32;
        let mut g = PIX.lock().unwrap();
        let st = g.get_or_insert_with(HashMap::new).entry(b.id).or_default();
        st.last = Some(h1);
        st.last_from_stream = h1_from_stream;
        return changed.map(|c| Pixels {
            changed: clip_all(c, &b.regions),
            masked: vec![],
            tiles,
            ms: b.ms + t.elapsed().as_millis() as u64,
            blank: true,
        });
    }
    let (_, _, h1_to_h2_ms) = stream_cadence_delays_ms(h1_from_stream);
    std::thread::sleep(Duration::from_millis(h1_to_h2_ms));
    let (h2, h2_from_stream) = hashes_tracking_source(b.id, b.origin)?;
    let mut g = PIX.lock().unwrap();
    let st = g.get_or_insert_with(HashMap::new).entry(b.id).or_default();
    let (n, cols) = (h1.0.len(), h1.1);
    let inside = tiles_in(&b.regions, n, cols);
    if let Some(still_moving) = diff_if_same_source(&h1.0, h1_from_stream, &h2.0, h2_from_stream) {
        learn(st, &still_moving, &b.regions, n, cols);
    }
    st.last = Some(h2);
    st.last_from_stream = h2_from_stream;
    // Never diff before/after across different downscalers (e.g. if `stream_watch` started or
    // stopped mid-batch); `st.last` and `st.last_from_stream` above are already updated accurately.
    if h1_from_stream != b.from_stream {
        return None;
    }
    let all: Rect = Rect::new(0.0, 0.0, 1e6, 1e6);
    let mask = masked(st, &b.regions, n, cols);
    let (changed, masked_rects) =
        if let Some(ch) = diff_if_same_source(&b.hashes.0, b.from_stream, &h1.0, h1_from_stream) {
            let ch: Vec<usize> = ch.into_iter().filter(|&i| inside[i] && !mask[i]).collect();
            let mut out: Vec<Rect> = b
                .regions
                .iter()
                .filter(|r| st.animated.contains_key(&key(r)))
                .copied()
                .collect();
            let anim = tiles_in(&out, n, cols);
            let mut lone: Vec<usize> = st
                .noisy
                .keys()
                .copied()
                .filter(|&i| i < n && inside[i] && !anim[i])
                .collect();
            lone.sort_unstable();
            out.extend(custom::tile_groups(&lone, cols, TILE_PT, (0.0, 0.0), all));
            (custom::tile_groups(&ch, cols, TILE_PT, (0.0, 0.0), all), out)
        } else {
            (b.regions.clone(), vec![])
        };
    let tiles = inside.iter().filter(|v| **v).count() as u32;
    Some(Pixels {
        changed: clip_all(changed, &b.regions),
        masked: clip_all(masked_rects, &b.regions),
        tiles,
        ms: b.ms + t.elapsed().as_millis() as u64,
        blank: false,
    })
}

/// Keep the parts of `rs` inside the regions (tile boxes can hang over a region's edge).
fn clip_all(rs: Vec<Rect>, regions: &[Rect]) -> Vec<Rect> {
    let mut out = Vec::new();
    for r in rs {
        for g in regions {
            let x0 = r.x.max(g.x);
            let y0 = r.y.max(g.y);
            let x1 = (r.x + r.w).min(g.x + g.w);
            let y1 = (r.y + r.h).min(g.y + g.h);
            if x1 > x0 && y1 > y0 {
                out.push(Rect::new(x0, y0, x1 - x0, y1 - y0));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_match_guard_blocks_cross_downscaler_diffs_and_rebaselines_probe() {
        let a = vec![1u64, 2, 3, 4];
        let b = vec![1u64, 99, 3, 4];

        // Same source diffs normally.
        assert_eq!(diff_if_same_source(&a, true, &b, true), Some(vec![1]));
        assert_eq!(diff_if_same_source(&a, false, &b, false), Some(vec![1]));

        // Mismatched source (one-shot vs stream_watch) never diffs across downscalers.
        assert_eq!(diff_if_same_source(&a, false, &b, true), None);
        assert_eq!(diff_if_same_source(&a, true, &b, false), None);

        // Length mismatch returns None.
        assert_eq!(diff_if_same_source(&a, true, &[1, 2], true), None);

        // Begin probe with matching source keeps h0 and reports changed tiles.
        let (base, from_stream, idle) = resolve_begin_probe((a.clone(), 2), true, (b.clone(), 2), true);
        assert_eq!(base.0, a);
        assert!(from_stream);
        assert_eq!(idle, vec![1]);

        // Begin probe where source flipped mid-probe re-baselines to h0b with empty idle.
        let (base2, from_stream2, idle2) = resolve_begin_probe((a, 2), false, (b.clone(), 2), true);
        assert_eq!(base2.0, b);
        assert!(from_stream2);
        assert!(idle2.is_empty());
    }

    #[test]
    fn stream_cadence_delays_clear_100ms_scstream_interval() {
        let (idle_ms, pre_h1_ms, h1_h2_ms) = stream_cadence_delays_ms(true);
        assert!(
            idle_ms >= 200,
            "stream idle probe must span >=2 100ms intervals: {idle_ms}"
        );
        assert!(
            60 + pre_h1_ms > 100,
            "act.rs 60ms + pre_h1 must exceed 100ms interval: {pre_h1_ms}"
        );
        assert!(
            h1_h2_ms > 100,
            "h1->h2 wait must exceed 100ms interval: {h1_h2_ms}"
        );

        assert_eq!(stream_cadence_delays_ms(false), (150, 0, 100));
    }

    #[test]
    fn relative_ocr_next_column_and_right_of() {
        let seen = vec![
            OcrLine {
                text: "Transparency".into(),
                frame: Rect::new(20.0, 100.0, 90.0, 18.0),
                confidence: 1.0,
                popup: None,
            },
            OcrLine {
                text: "0.5".into(),
                frame: Rect::new(150.0, 101.0, 30.0, 16.0),
                confidence: 1.0,
                popup: None,
            },
            OcrLine {
                text: "Reflectance".into(),
                frame: Rect::new(20.0, 130.0, 85.0, 18.0),
                confidence: 1.0,
                popup: None,
            },
            OcrLine {
                text: "0.5".into(),
                frame: Rect::new(150.0, 131.0, 30.0, 16.0),
                confidence: 1.0,
                popup: None,
            },
        ];
        let next = find_next_column_center(&seen[0].frame, &seen).unwrap();
        assert!((next.0 - 165.0).abs() < 1e-6 && (next.1 - 109.0).abs() < 1e-6);
        assert!(is_right_of_anchor(&seen[1].frame, &seen, "transparency"));
        assert!(!is_right_of_anchor(&seen[3].frame, &seen, "transparency"));
        assert!(is_right_of_anchor(&seen[3].frame, &seen, "Reflectance"));
    }
}
