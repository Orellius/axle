//! Incremental Vision OCR runner (decision 0006).
//!
//! Combines `stream_watch` (lazy `SCStream` dirty rects + latest BGRA frame),
//! `axle_core::ocr_cache::OcrCache` (dirty-rect normalization, eviction, remapping,
//! boundary deduplication, hit/area-savings stats), and Vision OCR (`capture::ocr_words`).
//!
//! Falls back cleanly to full-frame OCR on cold cache, window resize, backing-scale change,
//! high dirty coverage (> 50%), or stream unavailability. Never logs recognized app text
//! (preserving M4 data hygiene).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axle_core::ocr_cache::{
    self, CachedTextBox, DirtyConfig, OcrCache, OcrCacheKey, OcrCacheStats, OcrPlan,
};
use axle_core::Rect;
use axle_proto::OcrLine;

use crate::capture::{self, Read};
use crate::logf;
use crate::stream_watch::{self, DirtyPoll, StreamFrame};

/// Maximum wait for the first frame when lazily starting a window's `SCStream`.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_millis(250);
/// Maximum number of per-region sub-caches retained across windows.
const MAX_REGION_CACHES: usize = 32;

/// Options controlling one incremental OCR invocation.
#[derive(Clone, Debug)]
pub struct IncrementalOcrOptions {
    pub fast: bool,
    pub words: bool,
    pub upscale: Option<f64>,
    pub max_dim: u32,
    pub allow_stream: bool,
}

impl Default for IncrementalOcrOptions {
    fn default() -> Self {
        IncrementalOcrOptions {
            fast: false,
            words: false,
            upscale: None,
            max_dim: 8000,
            allow_stream: true,
        }
    }
}

/// How an OCR query was satisfied.
#[derive(Clone, Debug, PartialEq)]
pub enum IncrementalMode {
    CacheHit,
    Incremental { crops: usize, coverage: f64 },
    FullFrame { reason: String },
    DirectFallback { reason: String },
}

/// Output of an incremental OCR pass.
pub struct IncrementalOcrOutput {
    pub reads: Vec<Read>,
    pub mode: IncrementalMode,
    pub ms: u64,
}

/// Snapshot obtained from `stream_watch` (abstracted for headless testing).
pub struct StreamSnapshot {
    pub frame: Arc<StreamFrame>,
    pub poll: DirtyPoll,
}

/// Pluggable backend so the entire incremental OCR planner/merger/fallback flow is
/// unit-testable headlessly without live ScreenCaptureKit or Vision calls.
pub trait OcrBackend: Sync {
    fn fetch_stream(&self, window_id: u32, since_gen: u64) -> Result<StreamSnapshot, String>;
    #[allow(clippy::too_many_arguments)]
    fn ocr_crop(
        &self,
        window_id: u32,
        origin: (f64, f64),
        frame: &StreamFrame,
        crop_pt: Rect,
        upscale: f64,
        max_dim: u32,
        fast: bool,
        words: bool,
    ) -> Result<Vec<Read>, String>;
    #[allow(clippy::too_many_arguments)]
    fn ocr_direct(
        &self,
        window_id: u32,
        origin: (f64, f64),
        region: Option<Rect>,
        upscale: f64,
        max_dim: u32,
        fast: bool,
        words: bool,
    ) -> Result<Vec<Read>, String>;
}

/// Production backend wired to `stream_watch` + `capture` (in-RAM BGRA crop + Vision OCR).
pub struct RealOcrBackend;

impl OcrBackend for RealOcrBackend {
    fn fetch_stream(&self, window_id: u32, since_gen: u64) -> Result<StreamSnapshot, String> {
        stream_watch::ensure_watching(window_id)?;
        let (frame, poll) =
            stream_watch::wait_snapshot_and_poll(window_id, since_gen, FIRST_FRAME_TIMEOUT).ok_or_else(
                || {
                    format!(
                        "stream for window {window_id} produced no frame within {} ms",
                        FIRST_FRAME_TIMEOUT.as_millis()
                    )
                },
            )?;
        Ok(StreamSnapshot { frame, poll })
    }

    #[allow(clippy::too_many_arguments)]
    fn ocr_crop(
        &self,
        window_id: u32,
        origin: (f64, f64),
        frame: &StreamFrame,
        crop_pt: Rect,
        upscale: f64,
        max_dim: u32,
        fast: bool,
        words: bool,
    ) -> Result<Vec<Read>, String> {
        // Fast path: crop & upscale directly from the stream's in-RAM BGRA buffer.
        let shot = match capture::shot_from_bgra_crop(
            &frame.bgra,
            frame.width_px,
            frame.height_px,
            frame.bytes_per_row,
            origin,
            (frame.width_pt, frame.height_pt),
            crop_pt,
            upscale,
            max_dim,
        ) {
            Ok(s) => s,
            Err(_) => capture::capture(window_id, origin, Some(crop_pt), Some(upscale), Some(max_dim))?,
        };
        capture::ocr_words(&shot, origin, fast, words)
    }

    #[allow(clippy::too_many_arguments)]
    fn ocr_direct(
        &self,
        window_id: u32,
        origin: (f64, f64),
        region: Option<Rect>,
        upscale: f64,
        max_dim: u32,
        fast: bool,
        words: bool,
    ) -> Result<Vec<Read>, String> {
        let shot = capture::capture(window_id, origin, region, Some(upscale), Some(max_dim))?;
        capture::ocr_words(&shot, origin, fast, words)
    }
}

fn read_to_cached(r: Read) -> CachedTextBox {
    CachedTextBox {
        text: r.line.text,
        confidence: r.line.confidence,
        frame: r.line.frame,
        words: r.words,
        popup: r.line.popup,
    }
}

fn cached_to_read(b: CachedTextBox) -> Read {
    Read {
        line: OcrLine {
            text: b.text,
            confidence: b.confidence,
            frame: b.frame,
            popup: b.popup,
        },
        words: b.words,
    }
}

type RegionKey = (u32, i64, i64, i64, i64);

fn region_key(window_id: u32, r: Rect) -> RegionKey {
    (
        window_id,
        r.x.round() as i64,
        r.y.round() as i64,
        r.w.round() as i64,
        r.h.round() as i64,
    )
}

/// Incremental OCR coordinator holding whole-window and per-region [`OcrCache`] instances.
pub struct IncrementalOcrEngine {
    window_cache: Mutex<OcrCache>,
    region_caches: Mutex<HashMap<RegionKey, OcrCache>>,
    config: DirtyConfig,
}

impl Default for IncrementalOcrEngine {
    fn default() -> Self {
        Self::new(DirtyConfig::default())
    }
}

impl IncrementalOcrEngine {
    pub fn new(config: DirtyConfig) -> Self {
        IncrementalOcrEngine {
            window_cache: Mutex::new(OcrCache::new(16, config)),
            region_caches: Mutex::new(HashMap::new()),
            config,
        }
    }

    /// Invalidate all whole-window and per-region OCR cache entries for `window_id`.
    pub fn invalidate(&self, window_id: u32) {
        self.window_cache.lock().unwrap().invalidate_window(window_id);
        self.region_caches.lock().unwrap().retain(|k, _| k.0 != window_id);
    }

    /// Aggregate statistics across whole-window and per-region caches.
    pub fn stats(&self) -> OcrCacheStats {
        let mut total = self.window_cache.lock().unwrap().stats();
        for rc in self.region_caches.lock().unwrap().values() {
            let s = rc.stats();
            total.total_queries += s.total_queries;
            total.full_hits += s.full_hits;
            total.incremental_hits += s.incremental_hits;
            total.full_misses += s.full_misses;
            total.dirty_crops_run += s.dirty_crops_run;
            total.total_window_area_pt2 += s.total_window_area_pt2;
            total.ocr_area_pt2 += s.ocr_area_pt2;
        }
        total
    }

    /// Whole-window incremental OCR.
    pub fn ocr_window<B: OcrBackend>(
        &self,
        backend: &B,
        window_id: u32,
        origin: (f64, f64),
        win_size_pt: (f64, f64),
        opts: &IncrementalOcrOptions,
    ) -> Result<IncrementalOcrOutput, String> {
        let t0 = Instant::now();
        let default_full = Rect::new(0.0, 0.0, win_size_pt.0.max(1.0), win_size_pt.1.max(1.0));
        let full_upscale = opts
            .upscale
            .unwrap_or_else(|| crate::drawn::upscale_for(&default_full));

        if !opts.allow_stream || window_id == 0 {
            let reads = backend.ocr_direct(
                window_id,
                origin,
                None,
                full_upscale,
                opts.max_dim,
                opts.fast,
                opts.words,
            )?;
            return Ok(IncrementalOcrOutput {
                reads,
                mode: IncrementalMode::DirectFallback {
                    reason: "stream_disabled".into(),
                },
                ms: t0.elapsed().as_millis() as u64,
            });
        }

        let cached_gen = self
            .window_cache
            .lock()
            .unwrap()
            .cached_generation(window_id)
            .unwrap_or(0);
        let snap = match backend.fetch_stream(window_id, cached_gen) {
            Ok(s) => s,
            Err(reason) => {
                let reads = backend.ocr_direct(
                    window_id,
                    origin,
                    None,
                    full_upscale,
                    opts.max_dim,
                    opts.fast,
                    opts.words,
                )?;
                return Ok(IncrementalOcrOutput {
                    reads,
                    mode: IncrementalMode::DirectFallback { reason },
                    ms: t0.elapsed().as_millis() as u64,
                });
            }
        };

        let key = OcrCacheKey::new(
            window_id,
            snap.frame.width_pt,
            snap.frame.height_pt,
            snap.frame.px_per_pt,
        );
        let raw_dirty = if snap.poll.full_invalidated {
            None
        } else {
            Some(snap.poll.dirty_rects.as_slice())
        };
        let accurate = !opts.fast;
        let plan = self.window_cache.lock().unwrap().plan(
            key,
            snap.poll.generation,
            raw_dirty,
            opts.words,
            accurate,
        );

        match plan {
            OcrPlan::CacheHit { boxes, .. } => {
                let ms = t0.elapsed().as_millis() as u64;
                Ok(IncrementalOcrOutput {
                    reads: boxes.into_iter().map(cached_to_read).collect(),
                    mode: IncrementalMode::CacheHit,
                    ms,
                })
            }
            OcrPlan::Incremental {
                dirty_crops,
                coverage,
            } => {
                let frame = &snap.frame;
                let parts: Result<Vec<Vec<Read>>, String> = std::thread::scope(|sc| {
                    let handles: Vec<_> = dirty_crops
                        .iter()
                        .map(|&crop| {
                            let up = opts.upscale.unwrap_or_else(|| crate::drawn::upscale_for(&crop));
                            sc.spawn(move || {
                                backend.ocr_crop(
                                    window_id,
                                    origin,
                                    frame,
                                    crop,
                                    up,
                                    opts.max_dim,
                                    opts.fast,
                                    opts.words,
                                )
                            })
                        })
                        .collect();
                    let mut all = Vec::with_capacity(handles.len());
                    for h in handles {
                        all.push(
                            h.join()
                                .map_err(|_| "incremental OCR worker panicked".to_string())??,
                        );
                    }
                    Ok(all)
                });
                let fresh: Vec<CachedTextBox> =
                    parts?.into_iter().flatten().map(read_to_cached).collect();
                let merged = self.window_cache.lock().unwrap().apply_incremental(
                    key,
                    snap.poll.generation,
                    opts.words,
                    accurate,
                    &dirty_crops,
                    fresh,
                );
                let ms = t0.elapsed().as_millis() as u64;
                Ok(IncrementalOcrOutput {
                    reads: merged.into_iter().map(cached_to_read).collect(),
                    mode: IncrementalMode::Incremental {
                        crops: dirty_crops.len(),
                        coverage,
                    },
                    ms,
                })
            }
            OcrPlan::FullFrame { reason } => {
                let full_rect = key.bounds();
                let up = opts
                    .upscale
                    .unwrap_or_else(|| crate::drawn::upscale_for(&full_rect));
                let reads = backend.ocr_crop(
                    window_id,
                    origin,
                    &snap.frame,
                    full_rect,
                    up,
                    opts.max_dim,
                    opts.fast,
                    opts.words,
                )?;
                let boxes: Vec<CachedTextBox> = reads.into_iter().map(read_to_cached).collect();
                let stored = self
                    .window_cache
                    .lock()
                    .unwrap()
                    .put_full(key, snap.poll.generation, opts.words, accurate, boxes)
                    .to_vec();
                let ms = t0.elapsed().as_millis() as u64;
                Ok(IncrementalOcrOutput {
                    reads: stored.into_iter().map(cached_to_read).collect(),
                    mode: IncrementalMode::FullFrame {
                        reason: reason.label().into(),
                    },
                    ms,
                })
            }
        }
    }

    /// Region-scoped incremental OCR (for custom-drawn panels in `drawn::read_regions` and
    /// `within` queries). Keeps each region's cache independent so unchanged panels hit cache
    /// with 0 Vision OCR calls while dirty panels OCR only their changed sub-rects at high upscale.
    pub fn ocr_region<B: OcrBackend>(
        &self,
        backend: &B,
        window_id: u32,
        origin: (f64, f64),
        region: Rect,
        opts: &IncrementalOcrOptions,
    ) -> Result<IncrementalOcrOutput, String> {
        let t0 = Instant::now();
        let region_up = opts.upscale.unwrap_or_else(|| crate::drawn::upscale_for(&region));
        if !opts.allow_stream || window_id == 0 || region.is_empty() {
            let reads = backend.ocr_direct(
                window_id,
                origin,
                Some(region),
                region_up,
                opts.max_dim,
                opts.fast,
                opts.words,
            )?;
            return Ok(IncrementalOcrOutput {
                reads,
                mode: IncrementalMode::DirectFallback {
                    reason: "stream_disabled".into(),
                },
                ms: t0.elapsed().as_millis() as u64,
            });
        }

        let rkey = region_key(window_id, region);
        let cached_gen = self
            .region_caches
            .lock()
            .unwrap()
            .get(&rkey)
            .and_then(|c| c.cached_generation(window_id))
            .unwrap_or(0);

        let snap = match backend.fetch_stream(window_id, cached_gen) {
            Ok(s) => s,
            Err(reason) => {
                let reads = backend.ocr_direct(
                    window_id,
                    origin,
                    Some(region),
                    region_up,
                    opts.max_dim,
                    opts.fast,
                    opts.words,
                )?;
                return Ok(IncrementalOcrOutput {
                    reads,
                    mode: IncrementalMode::DirectFallback { reason },
                    ms: t0.elapsed().as_millis() as u64,
                });
            }
        };

        // Translate window-space dirty rects into region-local coordinates [0..region.w, 0..region.h].
        let local_dirty: Option<Vec<Rect>> = if snap.poll.full_invalidated {
            None
        } else {
            let clipped: Vec<Rect> = snap
                .poll
                .dirty_rects
                .iter()
                .filter_map(|d| ocr_cache::intersect_rect(d, &region))
                .map(|d| Rect::new(d.x - region.x, d.y - region.y, d.w, d.h))
                .collect();
            Some(clipped)
        };

        let key = OcrCacheKey::new(window_id, region.w, region.h, snap.frame.px_per_pt);
        let accurate = !opts.fast;
        let plan = {
            let mut map = self.region_caches.lock().unwrap();
            if !map.contains_key(&rkey) && map.len() >= MAX_REGION_CACHES {
                if let Some(evict) = map.keys().next().copied() {
                    map.remove(&evict);
                }
            }
            let cache = map.entry(rkey).or_insert_with(|| OcrCache::new(1, self.config));
            cache.plan(
                key,
                snap.poll.generation,
                local_dirty.as_deref(),
                opts.words,
                accurate,
            )
        };

        let to_local = |b: CachedTextBox| CachedTextBox {
            frame: Rect::new(b.frame.x - region.x, b.frame.y - region.y, b.frame.w, b.frame.h),
            words: b
                .words
                .into_iter()
                .map(|w| Rect::new(w.x - region.x, w.y - region.y, w.w, w.h))
                .collect(),
            ..b
        };
        let to_window = |b: CachedTextBox| CachedTextBox {
            frame: ocr_cache::remap_crop_box(region, b.frame),
            words: b
                .words
                .into_iter()
                .map(|w| ocr_cache::remap_crop_box(region, w))
                .collect(),
            ..b
        };

        match plan {
            OcrPlan::CacheHit { boxes, .. } => Ok(IncrementalOcrOutput {
                reads: boxes.into_iter().map(to_window).map(cached_to_read).collect(),
                mode: IncrementalMode::CacheHit,
                ms: t0.elapsed().as_millis() as u64,
            }),
            OcrPlan::Incremental {
                dirty_crops,
                coverage,
            } => {
                let frame = &snap.frame;
                let parts: Result<Vec<Vec<Read>>, String> = std::thread::scope(|sc| {
                    let handles: Vec<_> = dirty_crops
                        .iter()
                        .map(|&local_crop| {
                            let win_crop = Rect::new(
                                region.x + local_crop.x,
                                region.y + local_crop.y,
                                local_crop.w,
                                local_crop.h,
                            );
                            let up = opts
                                .upscale
                                .unwrap_or_else(|| crate::drawn::upscale_for(&win_crop));
                            sc.spawn(move || {
                                backend.ocr_crop(
                                    window_id,
                                    origin,
                                    frame,
                                    win_crop,
                                    up,
                                    opts.max_dim,
                                    opts.fast,
                                    opts.words,
                                )
                            })
                        })
                        .collect();
                    let mut all = Vec::with_capacity(handles.len());
                    for h in handles {
                        all.push(
                            h.join()
                                .map_err(|_| "incremental region OCR worker panicked".to_string())??,
                        );
                    }
                    Ok(all)
                });
                let fresh_local: Vec<CachedTextBox> = parts?
                    .into_iter()
                    .flatten()
                    .map(read_to_cached)
                    .map(to_local)
                    .collect();
                let merged = {
                    let mut map = self.region_caches.lock().unwrap();
                    let cache = map.entry(rkey).or_insert_with(|| OcrCache::new(1, self.config));
                    cache.apply_incremental(
                        key,
                        snap.poll.generation,
                        opts.words,
                        accurate,
                        &dirty_crops,
                        fresh_local,
                    )
                };
                Ok(IncrementalOcrOutput {
                    reads: merged.into_iter().map(to_window).map(cached_to_read).collect(),
                    mode: IncrementalMode::Incremental {
                        crops: dirty_crops.len(),
                        coverage,
                    },
                    ms: t0.elapsed().as_millis() as u64,
                })
            }
            OcrPlan::FullFrame { reason } => {
                let reads = backend.ocr_crop(
                    window_id,
                    origin,
                    &snap.frame,
                    region,
                    region_up,
                    opts.max_dim,
                    opts.fast,
                    opts.words,
                )?;
                let local_boxes: Vec<CachedTextBox> =
                    reads.into_iter().map(read_to_cached).map(to_local).collect();
                let stored = {
                    let mut map = self.region_caches.lock().unwrap();
                    let cache = map.entry(rkey).or_insert_with(|| OcrCache::new(1, self.config));
                    cache
                        .put_full(key, snap.poll.generation, opts.words, accurate, local_boxes)
                        .to_vec()
                };
                Ok(IncrementalOcrOutput {
                    reads: stored.into_iter().map(to_window).map(cached_to_read).collect(),
                    mode: IncrementalMode::FullFrame {
                        reason: reason.label().into(),
                    },
                    ms: t0.elapsed().as_millis() as u64,
                })
            }
        }
    }
}

static ENGINE: OnceLock<IncrementalOcrEngine> = OnceLock::new();

fn engine() -> &'static IncrementalOcrEngine {
    ENGINE.get_or_init(IncrementalOcrEngine::default)
}

/// Run whole-window incremental OCR on `window_id` and log numeric metrics (never OCR text).
pub fn ocr_window_incremental(
    window_id: u32,
    origin: (f64, f64),
    win_size_pt: (f64, f64),
    opts: &IncrementalOcrOptions,
) -> Result<IncrementalOcrOutput, String> {
    let out = engine().ocr_window(&RealOcrBackend, window_id, origin, win_size_pt, opts)?;
    log_metrics(window_id, "window", &out);
    Ok(out)
}

/// Run region-scoped incremental OCR on `window_id` and log numeric metrics (never OCR text).
pub fn ocr_region_incremental(
    window_id: u32,
    origin: (f64, f64),
    region: Rect,
    opts: &IncrementalOcrOptions,
) -> Result<IncrementalOcrOutput, String> {
    let out = engine().ocr_region(&RealOcrBackend, window_id, origin, region, opts)?;
    log_metrics(window_id, "region", &out);
    Ok(out)
}

fn log_metrics(window_id: u32, scope: &str, out: &IncrementalOcrOutput) {
    let st = engine().stats();
    let savings_pct = (st.area_savings_ratio() * 100.0).round() as u32;
    match &out.mode {
        IncrementalMode::CacheHit => {
            logf!(
                "incremental_ocr {scope} win={window_id} mode=hit lines={} {}ms savings={savings_pct}%",
                out.reads.len(),
                out.ms
            );
        }
        IncrementalMode::Incremental { crops, coverage } => {
            logf!(
                "incremental_ocr {scope} win={window_id} mode=incremental crops={crops} cov={:.0}% lines={} {}ms savings={savings_pct}%",
                coverage * 100.0,
                out.reads.len(),
                out.ms
            );
        }
        IncrementalMode::FullFrame { reason } => {
            logf!("incremental_ocr {scope} win={window_id} mode=full({reason}) lines={} {}ms savings={savings_pct}%", out.reads.len(), out.ms);
        }
        IncrementalMode::DirectFallback { reason } => {
            logf!(
                "incremental_ocr {scope} win={window_id} mode=fallback({reason}) lines={} {}ms",
                out.reads.len(),
                out.ms
            );
        }
    }
}

/// Invalidate cached OCR entries for `window_id`.
pub fn invalidate(window_id: u32) {
    engine().invalidate(window_id);
}

/// Aggregate incremental OCR cache metrics across the agent.
pub fn stats() -> OcrCacheStats {
    engine().stats()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream_watch::DirtySource;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockBackend {
        stream_ok: bool,
        frame: Mutex<Arc<StreamFrame>>,
        dirty_rects: Mutex<Vec<Rect>>,
        full_invalidated: Mutex<bool>,
        scene_boxes: Mutex<Vec<Read>>,
        seen_crops: Mutex<Vec<Rect>>,
        crop_calls: AtomicUsize,
        direct_calls: AtomicUsize,
    }

    impl MockBackend {
        fn new(w_pt: f64, h_pt: f64, scale: f64, boxes: Vec<Read>) -> Self {
            let w_px = (w_pt * scale) as u32;
            let h_px = (h_pt * scale) as u32;
            let frame = Arc::new(StreamFrame {
                window_id: 55,
                generation: 1,
                width_px: w_px,
                height_px: h_px,
                width_pt: w_pt,
                height_pt: h_pt,
                px_per_pt: scale,
                bytes_per_row: w_px as usize * 4,
                bgra: vec![0u8; w_px as usize * h_px as usize * 4],
                captured_at: Instant::now(),
            });
            MockBackend {
                stream_ok: true,
                frame: Mutex::new(frame),
                dirty_rects: Mutex::new(vec![]),
                full_invalidated: Mutex::new(true),
                scene_boxes: Mutex::new(boxes),
                seen_crops: Mutex::new(vec![]),
                crop_calls: AtomicUsize::new(0),
                direct_calls: AtomicUsize::new(0),
            }
        }

        fn advance(&self, generation: u64, dirty: Vec<Rect>, full_inv: bool, boxes: Vec<Read>) {
            let mut f = self.frame.lock().unwrap();
            let mut nf = (**f).clone();
            nf.generation = generation;
            *f = Arc::new(nf);
            *self.dirty_rects.lock().unwrap() = dirty;
            *self.full_invalidated.lock().unwrap() = full_inv;
            *self.scene_boxes.lock().unwrap() = boxes;
        }

        fn resize(&self, generation: u64, w_pt: f64, h_pt: f64, scale: f64, boxes: Vec<Read>) {
            let w_px = (w_pt * scale) as u32;
            let h_px = (h_pt * scale) as u32;
            *self.frame.lock().unwrap() = Arc::new(StreamFrame {
                window_id: 55,
                generation,
                width_px: w_px,
                height_px: h_px,
                width_pt: w_pt,
                height_pt: h_pt,
                px_per_pt: scale,
                bytes_per_row: w_px as usize * 4,
                bgra: vec![0u8; w_px as usize * h_px as usize * 4],
                captured_at: Instant::now(),
            });
            *self.dirty_rects.lock().unwrap() = vec![Rect::new(0.0, 0.0, w_pt, h_pt)];
            *self.full_invalidated.lock().unwrap() = true;
            *self.scene_boxes.lock().unwrap() = boxes;
        }
    }

    impl OcrBackend for MockBackend {
        fn fetch_stream(&self, window_id: u32, _since_gen: u64) -> Result<StreamSnapshot, String> {
            if !self.stream_ok {
                return Err("mock stream unavailable".into());
            }
            let frame = Arc::clone(&self.frame.lock().unwrap());
            let dirty = self.dirty_rects.lock().unwrap().clone();
            let full_inv = *self.full_invalidated.lock().unwrap();
            Ok(StreamSnapshot {
                poll: DirtyPoll {
                    window_id,
                    generation: frame.generation,
                    dirty_rects: dirty,
                    full_invalidated: full_inv,
                    source: DirtySource::StreamMetadata,
                    frame_size_pt: (frame.width_pt, frame.height_pt),
                    px_per_pt: frame.px_per_pt,
                    active: true,
                },
                frame,
            })
        }

        #[allow(clippy::too_many_arguments)]
        fn ocr_crop(
            &self,
            _wid: u32,
            _origin: (f64, f64),
            _frame: &StreamFrame,
            crop_pt: Rect,
            _up: f64,
            _max: u32,
            _fast: bool,
            _words: bool,
        ) -> Result<Vec<Read>, String> {
            self.crop_calls.fetch_add(1, Ordering::SeqCst);
            self.seen_crops.lock().unwrap().push(crop_pt);
            let all = self.scene_boxes.lock().unwrap();
            Ok(all
                .iter()
                .filter(|r| ocr_cache::rects_intersect(&r.line.frame, &crop_pt))
                .cloned()
                .collect())
        }

        #[allow(clippy::too_many_arguments)]
        fn ocr_direct(
            &self,
            _wid: u32,
            _origin: (f64, f64),
            region: Option<Rect>,
            _up: f64,
            _max: u32,
            _fast: bool,
            _words: bool,
        ) -> Result<Vec<Read>, String> {
            self.direct_calls.fetch_add(1, Ordering::SeqCst);
            let all = self.scene_boxes.lock().unwrap();
            Ok(match region {
                Some(rg) => all
                    .iter()
                    .filter(|r| ocr_cache::rects_intersect(&r.line.frame, &rg))
                    .cloned()
                    .collect(),
                None => all.clone(),
            })
        }
    }

    fn mk_read(text: &str, x: f64, y: f64, w: f64, h: f64) -> Read {
        Read {
            line: OcrLine {
                text: text.into(),
                confidence: 0.99,
                frame: Rect::new(x, y, w, h),
                popup: None,
            },
            words: vec![],
        }
    }

    #[test]
    fn incremental_window_pipeline_handles_cold_hit_dirty_crop_resize_and_fallback() {
        let eng = IncrementalOcrEngine::default();
        let initial = vec![
            mk_read("Explorer", 20.0, 20.0, 100.0, 16.0),
            mk_read("Transparency 0", 700.0, 400.0, 120.0, 16.0),
        ];
        let mock = MockBackend::new(1000.0, 800.0, 2.0, initial);
        let opts = IncrementalOcrOptions {
            words: true,
            ..Default::default()
        };

        // 1. Cold start -> FullFrame.
        let r1 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (1000.0, 800.0), &opts)
            .unwrap();
        assert!(matches!(r1.mode, IncrementalMode::FullFrame { .. }));
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(r1.reads.len(), 2);

        // 2. Clean frame (no dirty rects) -> CacheHit with 0 OCR calls.
        mock.advance(
            2,
            vec![],
            false,
            vec![
                mk_read("Explorer", 20.0, 20.0, 100.0, 16.0),
                mk_read("Transparency 0", 700.0, 400.0, 120.0, 16.0),
            ],
        );
        let r2 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (1000.0, 800.0), &opts)
            .unwrap();
        assert_eq!(r2.mode, IncrementalMode::CacheHit);
        assert_eq!(
            mock.crop_calls.load(Ordering::SeqCst),
            1,
            "cache hit must not call OCR"
        );

        // 3. Localized change -> Incremental crop updates ONLY the changed text box!
        mock.advance(
            3,
            vec![Rect::new(695.0, 396.0, 130.0, 24.0)],
            false,
            vec![
                mk_read("Explorer", 20.0, 20.0, 100.0, 16.0),
                mk_read("Transparency 0.5", 700.0, 400.0, 130.0, 16.0),
            ],
        );
        let r3 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (1000.0, 800.0), &opts)
            .unwrap();
        assert!(matches!(r3.mode, IncrementalMode::Incremental { crops: 1, .. }));
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 2);
        let texts: Vec<&str> = r3.reads.iter().map(|r| r.line.text.as_str()).collect();
        assert_eq!(texts, vec!["Explorer", "Transparency 0.5"]);

        // 4. Resize -> FullFrame invalidation.
        mock.resize(
            4,
            1280.0,
            800.0,
            2.0,
            vec![mk_read("Explorer", 20.0, 20.0, 100.0, 16.0)],
        );
        let r4 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (1280.0, 800.0), &opts)
            .unwrap();
        assert!(matches!(r4.mode, IncrementalMode::FullFrame { .. }));
        assert_eq!(r4.reads.len(), 1);

        // 5. Stream unavailable -> graceful direct fallback.
        let mut offline = MockBackend::new(
            1000.0,
            800.0,
            1.0,
            vec![mk_read("Fallback", 10.0, 10.0, 60.0, 14.0)],
        );
        offline.stream_ok = false;
        let r5 = eng
            .ocr_window(&offline, 55, (0.0, 0.0), (1000.0, 800.0), &opts)
            .unwrap();
        assert!(matches!(r5.mode, IncrementalMode::DirectFallback { .. }));
        assert_eq!(offline.direct_calls.load(Ordering::SeqCst), 1);
        assert_eq!(r5.reads[0].line.text, "Fallback");
    }

    #[test]
    fn region_incremental_skips_unchanged_panels_and_updates_dirty_panel() {
        let eng = IncrementalOcrEngine::default();
        let explorer = Rect::new(0.0, 100.0, 300.0, 600.0);
        let props = Rect::new(700.0, 100.0, 300.0, 600.0);
        let mock = MockBackend::new(
            1000.0,
            800.0,
            2.0,
            vec![
                mk_read("Workspace", 20.0, 150.0, 90.0, 16.0),
                mk_read("Anchored true", 720.0, 200.0, 110.0, 16.0),
            ],
        );
        let opts = IncrementalOcrOptions {
            words: true,
            ..Default::default()
        };

        // Cold pass for both regions.
        let _ = eng.ocr_region(&mock, 55, (0.0, 0.0), explorer, &opts).unwrap();
        let _ = eng.ocr_region(&mock, 55, (0.0, 0.0), props, &opts).unwrap();
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 2);

        // Dirty rect lands ONLY in Properties!
        mock.advance(
            2,
            vec![Rect::new(715.0, 195.0, 120.0, 25.0)],
            false,
            vec![
                mk_read("Workspace", 20.0, 150.0, 90.0, 16.0),
                mk_read("Anchored false", 720.0, 200.0, 115.0, 16.0),
            ],
        );

        // Explorer hits cache with 0 OCR calls and preserves exact window-space frame!
        let exp2 = eng.ocr_region(&mock, 55, (0.0, 0.0), explorer, &opts).unwrap();
        assert_eq!(exp2.mode, IncrementalMode::CacheHit);
        assert_eq!(exp2.reads[0].line.text, "Workspace");
        assert_eq!(exp2.reads[0].line.frame, Rect::new(20.0, 150.0, 90.0, 16.0));
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 2);

        // Properties runs ONE incremental dirty crop and updates its box with exact window coords!
        let prop2 = eng.ocr_region(&mock, 55, (0.0, 0.0), props, &opts).unwrap();
        assert!(matches!(
            prop2.mode,
            IncrementalMode::Incremental { crops: 1, .. }
        ));
        assert_eq!(prop2.reads[0].line.text, "Anchored false");
        assert_eq!(prop2.reads[0].line.frame, Rect::new(720.0, 200.0, 115.0, 16.0));
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn fast_cache_entry_upgrades_when_accurate_ocr_requested() {
        let eng = IncrementalOcrEngine::default();
        let mock = MockBackend::new(
            800.0,
            600.0,
            2.0,
            vec![mk_read("Explorer", 10.0, 10.0, 80.0, 14.0)],
        );
        let fast_opts = IncrementalOcrOptions {
            fast: true,
            words: false,
            ..Default::default()
        };
        let accurate_opts = IncrementalOcrOptions {
            fast: false,
            words: false,
            ..Default::default()
        };

        // Cold pass with fast=true.
        let r1 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (800.0, 600.0), &fast_opts)
            .unwrap();
        assert!(matches!(r1.mode, IncrementalMode::FullFrame { .. }));
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 1);

        // Next clean frame with fast=true hits cache.
        mock.advance(
            2,
            vec![],
            false,
            vec![mk_read("Explorer", 10.0, 10.0, 80.0, 14.0)],
        );
        let r2 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (800.0, 600.0), &fast_opts)
            .unwrap();
        assert_eq!(r2.mode, IncrementalMode::CacheHit);
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 1);

        // Requesting fast=false (accurate) MUST upgrade instead of returning fast-mode cache!
        let r3 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (800.0, 600.0), &accurate_opts)
            .unwrap();
        assert_eq!(
            r3.mode,
            IncrementalMode::FullFrame {
                reason: "accuracy_required".into()
            }
        );
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 2);

        // Subsequent fast=true AND fast=false queries now both hit cache cleanly!
        let r4 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (800.0, 600.0), &fast_opts)
            .unwrap();
        let r5 = eng
            .ocr_window(&mock, 55, (0.0, 0.0), (800.0, 600.0), &accurate_opts)
            .unwrap();
        assert_eq!(r4.mode, IncrementalMode::CacheHit);
        assert_eq!(r5.mode, IncrementalMode::CacheHit);
        assert_eq!(mock.crop_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn region_incremental_expands_right_half_dirty_rect_to_full_line_in_window_coords() {
        let eng = IncrementalOcrEngine::default();
        let panel = Rect::new(0.0, 32.0, 352.0, 320.0);
        let mock = MockBackend::new(
            520.0,
            392.0,
            1.0,
            vec![
                mk_read("Explorer", 16.0, 47.0, 51.0, 13.0),
                mk_read("Device: Phone", 200.0, 124.0, 99.0, 14.0),
                mk_read("SpikePart", 36.0, 126.0, 59.0, 15.0),
            ],
        );
        let opts = IncrementalOcrOptions {
            words: false,
            ..Default::default()
        };

        // Cold region OCR populates "Device: Phone" @200,124,99,14.
        let r1 = eng.ocr_region(&mock, 55, (0.0, 0.0), panel, &opts).unwrap();
        assert!(matches!(r1.mode, IncrementalMode::FullFrame { .. }));

        // Dirty rect covers only the right half (@240,112,64,32) where "Phone" -> "Tablet".
        mock.advance(
            2,
            vec![Rect::new(240.0, 112.0, 64.0, 32.0)],
            false,
            vec![
                mk_read("Explorer", 16.0, 47.0, 51.0, 13.0),
                mk_read("Device: Tablet", 200.0, 124.0, 94.0, 14.0),
                mk_read("SpikePart", 36.0, 126.0, 59.0, 15.0),
            ],
        );
        let r2 = eng.ocr_region(&mock, 55, (0.0, 0.0), panel, &opts).unwrap();
        assert!(matches!(r2.mode, IncrementalMode::Incremental { crops: 1, .. }));
        let last_crop = *mock.seen_crops.lock().unwrap().last().unwrap();
        assert!(
            last_crop.x <= 200.0,
            "region crop must cover full line start (x <= 200), got {last_crop:?}"
        );
        assert!(
            last_crop.x + last_crop.w >= 304.0,
            "region crop must cover right edge, got {last_crop:?}"
        );
        let texts: Vec<&str> = r2.reads.iter().map(|r| r.line.text.as_str()).collect();
        assert_eq!(texts, vec!["Explorer", "Device: Tablet", "SpikePart"]);
    }
}
