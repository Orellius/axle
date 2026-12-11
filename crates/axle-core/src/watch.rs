//! Pure reactive zero-token watcher model, evaluation state machine, and formatting.
//!
//! Used by `axle-agent`'s reactive watcher runner (`watcher.rs`, backed by `SCStream` dirty
//! rects, incremental Vision OCR, and `AXObserver`), serialized over `axle-proto` inside
//! `Step::WaitForChange`, and exposed in `axle-mcp` as an additive `act` step op (zero new
//! MCP tools, zero new JSON-RPC methods).

use serde::{Deserialize, Serialize};

use crate::node::Rect;
use crate::ocr_cache;
use crate::serialize::clip;
use crate::verify::{StepVerification, VerificationStatus};

/// Default watcher timeout (30 seconds).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Maximum watcher timeout (110 seconds — safely below `axle-proto`'s 120 s client socket timeout).
pub const MAX_TIMEOUT_MS: u64 = 110_000;
/// Default quiet duration for `WatchKind::PixelsIdle`.
pub const DEFAULT_QUIET_MS: u64 = 500;
/// Maximum quiet duration for `WatchKind::PixelsIdle`.
pub const MAX_QUIET_MS: u64 = 60_000;
/// Default minimum dirty-rect coverage ratio for `WatchKind::PixelsChanged`.
pub const DEFAULT_MIN_AREA_RATIO: f64 = 0.01;
/// Maximum retained dirty rectangles per `PixelsChanged` watch before coalescing.
const MAX_ACCUMULATED_RECTS: usize = 256;

fn default_quiet_ms() -> u64 {
    DEFAULT_QUIET_MS
}

fn default_min_area_ratio() -> f64 {
    DEFAULT_MIN_AREA_RATIO
}

/// Condition awaited by a reactive zero-token watcher (`Step::WaitForChange`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchKind {
    /// Wakes when target text appears in the window via incremental OCR (only dirty crops re-OCRed).
    TextAppear { text: String },
    /// Wakes when target text disappears from the window (e.g. `"Building..."`, `"Exporting..."`).
    TextDisappear { text: String },
    /// Wakes once `stream_watch` dirty rects stay quiet for `quiet_ms` milliseconds.
    PixelsIdle {
        #[serde(default = "default_quiet_ms")]
        quiet_ms: u64,
    },
    /// Wakes once accumulated dirty-rect coverage exceeds `min_area_ratio` (`(0.0, 1.0]`).
    PixelsChanged {
        #[serde(default = "default_min_area_ratio")]
        min_area_ratio: f64,
    },
    /// Wakes on the first Accessibility tree / value / focus change notification.
    AxChanged,
}

impl WatchKind {
    /// Validate parameters before starting a watcher.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            WatchKind::TextAppear { text } => {
                if text.trim().is_empty() {
                    return Err("text_appear requires non-empty `text`".into());
                }
                Ok(())
            }
            WatchKind::TextDisappear { text } => {
                if text.trim().is_empty() {
                    return Err("text_disappear requires non-empty `text`".into());
                }
                Ok(())
            }
            WatchKind::PixelsIdle { quiet_ms } => {
                if *quiet_ms == 0 || *quiet_ms > MAX_QUIET_MS {
                    return Err(format!(
                        "pixels_idle `quiet_ms` must be in 1..={MAX_QUIET_MS} (got {quiet_ms})"
                    ));
                }
                Ok(())
            }
            WatchKind::PixelsChanged { min_area_ratio } => {
                if !min_area_ratio.is_finite() || *min_area_ratio <= 0.0 || *min_area_ratio > 1.0 {
                    return Err(format!(
                        "pixels_changed `min_area_ratio` must be in (0.0, 1.0] (got {min_area_ratio})"
                    ));
                }
                Ok(())
            }
            WatchKind::AxChanged => Ok(()),
        }
    }

    /// Snake-case wire/diagnostic kind name.
    pub fn kind_name(&self) -> &'static str {
        match self {
            WatchKind::TextAppear { .. } => "text_appear",
            WatchKind::TextDisappear { .. } => "text_disappear",
            WatchKind::PixelsIdle { .. } => "pixels_idle",
            WatchKind::PixelsChanged { .. } => "pixels_changed",
            WatchKind::AxChanged => "ax_changed",
        }
    }

    /// True if this watch condition consumes `SCStream` dirty rects / frames.
    pub fn uses_stream(&self) -> bool {
        !matches!(self, WatchKind::AxChanged)
    }

    /// True if this watch condition evaluates incremental Vision OCR lines.
    pub fn uses_ocr(&self) -> bool {
        matches!(
            self,
            WatchKind::TextAppear { .. } | WatchKind::TextDisappear { .. }
        )
    }

    /// Human-readable description for Topbar menus and step notes (clipped).
    pub fn short_description(&self) -> String {
        match self {
            WatchKind::TextAppear { text } => format!("text appear {:?}", clip(text.trim(), 28)),
            WatchKind::TextDisappear { text } => format!("text disappear {:?}", clip(text.trim(), 28)),
            WatchKind::PixelsIdle { quiet_ms } => format!("pixels idle {quiet_ms}ms"),
            WatchKind::PixelsChanged { min_area_ratio } => {
                format!("pixels changed >= {:.1}%", min_area_ratio * 100.0)
            }
            WatchKind::AxChanged => "AX change".into(),
        }
    }

    /// Log-safe description that never records raw watched text strings in append-only logs.
    pub fn log_safe_description(&self) -> String {
        match self {
            WatchKind::TextAppear { text } => format!("text_appear({} chars)", text.chars().count()),
            WatchKind::TextDisappear { text } => {
                format!("text_disappear({} chars)", text.chars().count())
            }
            WatchKind::PixelsIdle { quiet_ms } => format!("pixels_idle({quiet_ms}ms)"),
            WatchKind::PixelsChanged { min_area_ratio } => {
                format!("pixels_changed({:.4})", min_area_ratio)
            }
            WatchKind::AxChanged => "ax_changed".into(),
        }
    }
}

/// Normalize text for case-insensitive, whitespace-folded substring matching.
pub fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Return true if `needle` appears case-insensitively (with whitespace folded) in `lines`.
/// Checks individual OCR lines first, then whitespace-joined lines when `needle` spans multiple words.
pub fn text_present_in_lines<S: AsRef<str>>(needle: &str, lines: &[S]) -> bool {
    let norm_needle = normalize_text(needle);
    if norm_needle.is_empty() {
        return false;
    }
    for line in lines {
        if normalize_text(line.as_ref()).contains(&norm_needle) {
            return true;
        }
    }
    if norm_needle.contains(' ') && lines.len() > 1 {
        let mut joined = String::new();
        for line in lines {
            let nl = normalize_text(line.as_ref());
            if !nl.is_empty() {
                if !joined.is_empty() {
                    joined.push(' ');
                }
                joined.push_str(&nl);
            }
        }
        return joined.contains(&norm_needle);
    }
    false
}

/// Clamp caller-provided timeout to `[1, MAX_TIMEOUT_MS]` (defaulting to `DEFAULT_TIMEOUT_MS`).
pub fn clamp_timeout_ms(timeout_ms: Option<u64>) -> u64 {
    timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).clamp(1, MAX_TIMEOUT_MS)
}

/// One observation tick fed into [`WatchState::evaluate`].
#[derive(Clone, Debug)]
pub struct WatchSample<'a> {
    /// Milliseconds elapsed since the watcher started.
    pub now_ms: u64,
    /// Newly accumulated dirty rectangles since the previous tick (window points).
    pub dirty_rects: &'a [Rect],
    /// Window bounds in local points (`0, 0, width_pt, height_pt`).
    pub window_bounds: Rect,
    /// True if the stream invalidated the full window (e.g. resize or history overflow).
    pub full_invalidated: bool,
    /// Latest OCR lines if incremental OCR ran on this tick (`None` when skipped on clean frames).
    pub ocr_lines: Option<&'a [String]>,
    /// Cumulative `AXObserver` notifications received since this watcher started.
    pub ax_events_delta: u64,
}

/// Result of evaluating a single watcher tick.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WatchDecision {
    Pending,
    Matched { elapsed_ms: u64, reason: String },
    TimedOut { elapsed_ms: u64, reason: String },
}

/// Pure deterministic state machine tracking quiet durations, dirty coverage, text presence,
/// and timeouts across ticks.
#[derive(Clone, Debug)]
pub struct WatchState {
    kind: WatchKind,
    timeout_ms: u64,
    last_dirty_ms: u64,
    saw_text_once: bool,
    accumulated_dirty: Vec<Rect>,
    full_dirty_seen: bool,
}

impl WatchState {
    pub fn new(kind: WatchKind, timeout_ms: Option<u64>) -> Result<Self, String> {
        kind.validate()?;
        Ok(WatchState {
            kind,
            timeout_ms: clamp_timeout_ms(timeout_ms),
            last_dirty_ms: 0,
            saw_text_once: false,
            accumulated_dirty: Vec::new(),
            full_dirty_seen: false,
        })
    }

    pub fn kind(&self) -> &WatchKind {
        &self.kind
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    pub fn last_dirty_ms(&self) -> u64 {
        self.last_dirty_ms
    }

    /// Remaining milliseconds before timeout at `now_ms`.
    pub fn remaining_ms(&self, now_ms: u64) -> u64 {
        self.timeout_ms.saturating_sub(now_ms)
    }

    /// For `PixelsIdle`, how many milliseconds remain until `quiet_ms` elapses (capped at timeout).
    pub fn next_quiet_wake_ms(&self, now_ms: u64) -> Option<u64> {
        match self.kind {
            WatchKind::PixelsIdle { quiet_ms } => {
                let quiet_elapsed = now_ms.saturating_sub(self.last_dirty_ms);
                let to_quiet = quiet_ms.saturating_sub(quiet_elapsed);
                Some(to_quiet.min(self.remaining_ms(now_ms)))
            }
            _ => None,
        }
    }

    /// Advance state with `sample` and decide whether the watcher matched, timed out, or keeps waiting.
    pub fn evaluate(&mut self, sample: &WatchSample<'_>) -> WatchDecision {
        let now_ms = sample.now_ms;
        let has_dirty = sample.full_invalidated || !sample.dirty_rects.is_empty();
        if has_dirty {
            self.last_dirty_ms = now_ms;
        }

        // Check condition BEFORE timeout so a match right at the deadline still succeeds.
        match &self.kind {
            WatchKind::TextAppear { text } => {
                if let Some(lines) = sample.ocr_lines {
                    if text_present_in_lines(text, lines) {
                        return WatchDecision::Matched {
                            elapsed_ms: now_ms,
                            reason: format!("text {:?} appeared", clip(text.trim(), 48)),
                        };
                    }
                }
            }
            WatchKind::TextDisappear { text } => {
                if let Some(lines) = sample.ocr_lines {
                    if text_present_in_lines(text, lines) {
                        self.saw_text_once = true;
                    } else {
                        let verb = if self.saw_text_once {
                            "disappeared"
                        } else {
                            "not present"
                        };
                        return WatchDecision::Matched {
                            elapsed_ms: now_ms,
                            reason: format!("text {:?} {verb}", clip(text.trim(), 48)),
                        };
                    }
                }
            }
            WatchKind::PixelsIdle { quiet_ms } => {
                let quiet_for = now_ms.saturating_sub(self.last_dirty_ms);
                if quiet_for >= *quiet_ms {
                    return WatchDecision::Matched {
                        elapsed_ms: now_ms,
                        reason: format!("pixels idle for {quiet_for} ms (threshold {quiet_ms} ms)"),
                    };
                }
            }
            WatchKind::PixelsChanged { min_area_ratio } => {
                if sample.full_invalidated {
                    self.full_dirty_seen = true;
                } else if !sample.dirty_rects.is_empty() && !self.full_dirty_seen {
                    self.accumulated_dirty.extend_from_slice(sample.dirty_rects);
                    if self.accumulated_dirty.len() > MAX_ACCUMULATED_RECTS {
                        // Coalesce overlapping rects without inflating disjoint corners; if still
                        // above cap, keep the largest rects (conservative lower bound, no false positives).
                        self.accumulated_dirty = coalesce_overlapping(&self.accumulated_dirty);
                        if self.accumulated_dirty.len() > MAX_ACCUMULATED_RECTS {
                            self.accumulated_dirty.sort_by(|a, b| {
                                (b.w * b.h)
                                    .partial_cmp(&(a.w * a.h))
                                    .unwrap_or(std::cmp::Ordering::Equal)
                            });
                            self.accumulated_dirty.truncate(MAX_ACCUMULATED_RECTS);
                        }
                    }
                }
                let ratio = if self.full_dirty_seen {
                    1.0
                } else {
                    ocr_cache::coverage_ratio(&self.accumulated_dirty, sample.window_bounds)
                };
                if ratio >= *min_area_ratio {
                    return WatchDecision::Matched {
                        elapsed_ms: now_ms,
                        reason: format!(
                            "pixels changed ({:.1}% >= {:.1}% threshold)",
                            ratio * 100.0,
                            min_area_ratio * 100.0
                        ),
                    };
                }
            }
            WatchKind::AxChanged => {
                if sample.ax_events_delta > 0 {
                    let noun = if sample.ax_events_delta == 1 {
                        "event"
                    } else {
                        "events"
                    };
                    return WatchDecision::Matched {
                        elapsed_ms: now_ms,
                        reason: format!("AX changed ({} {noun})", sample.ax_events_delta),
                    };
                }
            }
        }

        if now_ms >= self.timeout_ms {
            let reason = match &self.kind {
                WatchKind::TextAppear { text } => {
                    format!(
                        "text_appear ({} chars) did not appear within {} ms",
                        text.chars().count(),
                        self.timeout_ms
                    )
                }
                WatchKind::TextDisappear { text } => {
                    format!(
                        "text_disappear ({} chars) still present after {} ms",
                        text.chars().count(),
                        self.timeout_ms
                    )
                }
                WatchKind::PixelsIdle { quiet_ms } => {
                    format!(
                        "pixels never stayed idle for {quiet_ms} ms within {} ms",
                        self.timeout_ms
                    )
                }
                WatchKind::PixelsChanged { min_area_ratio } => {
                    format!(
                        "pixels changed below {:.1}% threshold within {} ms",
                        min_area_ratio * 100.0,
                        self.timeout_ms
                    )
                }
                WatchKind::AxChanged => format!("no AX change observed within {} ms", self.timeout_ms),
            };
            return WatchDecision::TimedOut {
                elapsed_ms: now_ms,
                reason,
            };
        }

        WatchDecision::Pending
    }
}

/// Build the `[confirmed]` [`StepVerification`] returned by `act.rs` when `Step::WaitForChange`
/// succeeds.
pub fn format_watch_confirmation(elapsed_ms: u64, reason: &str) -> StepVerification {
    StepVerification {
        status: VerificationStatus::Confirmed,
        reason: format!("{reason} after {elapsed_ms} ms"),
        hint: None,
        next_call: None,
    }
}

fn coalesce_overlapping(rects: &[Rect]) -> Vec<Rect> {
    let mut out: Vec<Rect> = Vec::with_capacity(rects.len().min(MAX_ACCUMULATED_RECTS));
    for &r in rects {
        if r.is_empty() {
            continue;
        }
        let mut cur = r;
        let mut merged = true;
        while merged {
            merged = false;
            let mut i = 0;
            while i < out.len() {
                if ocr_cache::rects_intersect(&cur, &out[i]) {
                    let other = out.swap_remove(i);
                    let x0 = cur.x.min(other.x);
                    let y0 = cur.y.min(other.y);
                    let x1 = (cur.x + cur.w).max(other.x + other.w);
                    let y1 = (cur.y + cur.h).max(other.y + other.h);
                    cur = Rect::new(x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0));
                    merged = true;
                } else {
                    i += 1;
                }
            }
        }
        out.push(cur);
    }
    out
}

/// Snapshot of a currently running reactive watcher for Topbar UI (`Watchers (N active)`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveWatcherSummary {
    pub id: u64,
    pub app_name: String,
    pub window_id: u32,
    pub kind: WatchKind,
    pub description: String,
    pub elapsed_ms: u64,
    pub timeout_ms: u64,
}

impl ActiveWatcherSummary {
    /// Format one compact menu item line for the Topbar `Watchers` submenu.
    pub fn format_menu_line(&self) -> String {
        let app = clip(&self.app_name, 22);
        let el_s = self.elapsed_ms / 1000;
        let cap_s = self.timeout_ms.div_ceil(1000);
        format!("{app} · {} ({el_s}s / {cap_s}s)", self.description)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> Rect {
        Rect::new(0.0, 0.0, 1000.0, 800.0)
    }

    #[test]
    fn watch_kind_serde_roundtrip_and_validation() {
        let cases = vec![
            (
                WatchKind::TextAppear {
                    text: "Build Succeeded".into(),
                },
                r#"{"kind":"text_appear","text":"Build Succeeded"}"#,
            ),
            (
                WatchKind::TextDisappear {
                    text: "Exporting...".into(),
                },
                r#"{"kind":"text_disappear","text":"Exporting..."}"#,
            ),
            (
                WatchKind::PixelsIdle { quiet_ms: 750 },
                r#"{"kind":"pixels_idle","quiet_ms":750}"#,
            ),
            (
                WatchKind::PixelsChanged { min_area_ratio: 0.05 },
                r#"{"kind":"pixels_changed","min_area_ratio":0.05}"#,
            ),
            (WatchKind::AxChanged, r#"{"kind":"ax_changed"}"#),
        ];
        for (kind, expected_json) in cases {
            kind.validate().unwrap();
            let s = serde_json::to_string(&kind).unwrap();
            assert_eq!(s, expected_json);
            let back: WatchKind = serde_json::from_str(&s).unwrap();
            assert_eq!(back, kind);
        }

        // Defaults fill in when optional numeric fields are omitted.
        let def_idle: WatchKind = serde_json::from_str(r#"{"kind":"pixels_idle"}"#).unwrap();
        assert_eq!(
            def_idle,
            WatchKind::PixelsIdle {
                quiet_ms: DEFAULT_QUIET_MS
            }
        );
        let def_chg: WatchKind = serde_json::from_str(r#"{"kind":"pixels_changed"}"#).unwrap();
        assert_eq!(
            def_chg,
            WatchKind::PixelsChanged {
                min_area_ratio: DEFAULT_MIN_AREA_RATIO
            }
        );

        // Validation rejects degenerate parameters.
        assert!(WatchKind::TextAppear { text: "   ".into() }.validate().is_err());
        assert!(WatchKind::TextDisappear { text: "".into() }.validate().is_err());
        assert!(WatchKind::PixelsIdle { quiet_ms: 0 }.validate().is_err());
        assert!(WatchKind::PixelsIdle {
            quiet_ms: MAX_QUIET_MS + 1
        }
        .validate()
        .is_err());
        assert!(WatchKind::PixelsChanged { min_area_ratio: 0.0 }
            .validate()
            .is_err());
        assert!(WatchKind::PixelsChanged { min_area_ratio: -0.1 }
            .validate()
            .is_err());
        assert!(WatchKind::PixelsChanged { min_area_ratio: 1.5 }
            .validate()
            .is_err());
        assert!(WatchKind::PixelsChanged {
            min_area_ratio: f64::NAN
        }
        .validate()
        .is_err());
    }

    #[test]
    fn text_matching_is_case_insensitive_whitespace_folded_and_multiline_safe() {
        assert_eq!(normalize_text("  Build\t\n  Succeeded!  "), "build succeeded!");
        let lines = vec!["Status: Compiling".to_string(), "Build   Succeeded".to_string()];
        assert!(text_present_in_lines("build succeeded", &lines));
        assert!(text_present_in_lines("COMPILING", &lines));
        assert!(!text_present_in_lines("Build Failed", &lines));
        assert!(!text_present_in_lines("   ", &lines));

        // Multi-line wrapped phrase matches across adjacent lines.
        let wrapped = vec!["Export".to_string(), "Complete!".to_string()];
        assert!(text_present_in_lines("export complete!", &wrapped));
    }

    #[test]
    fn text_appear_and_disappear_state_machine() {
        let mut appear =
            WatchState::new(WatchKind::TextAppear { text: "Done".into() }, Some(5000)).unwrap();
        let l0 = vec!["Working...".to_string()];
        assert_eq!(
            appear.evaluate(&WatchSample {
                now_ms: 0,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: Some(&l0),
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        // Clean frame (no OCR re-run) stays pending.
        assert_eq!(
            appear.evaluate(&WatchSample {
                now_ms: 200,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        // Dirty frame triggers OCR -> text appears!
        let l1 = vec!["Status: DONE".to_string()];
        match appear.evaluate(&WatchSample {
            now_ms: 420,
            dirty_rects: &[Rect::new(10.0, 10.0, 80.0, 20.0)],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: Some(&l1),
            ax_events_delta: 0,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 420);
                assert!(reason.contains("appeared"), "{reason}");
            }
            other => panic!("expected Matched, got {other:?}"),
        }

        // TextDisappear: present at t=0 -> vanishes at t=900.
        let mut disappear = WatchState::new(
            WatchKind::TextDisappear {
                text: "Building...".into(),
            },
            Some(5000),
        )
        .unwrap();
        let b0 = vec!["Building... 40%".to_string()];
        assert_eq!(
            disappear.evaluate(&WatchSample {
                now_ms: 0,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: Some(&b0),
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        let b1 = vec!["Ready".to_string()];
        match disappear.evaluate(&WatchSample {
            now_ms: 900,
            dirty_rects: &[Rect::new(0.0, 0.0, 100.0, 20.0)],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: Some(&b1),
            ax_events_delta: 0,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 900);
                assert!(reason.contains("disappeared"), "{reason}");
            }
            other => panic!("expected Matched, got {other:?}"),
        }

        // TextDisappear already gone at t=0 matches immediately without stalling!
        let mut already_gone = WatchState::new(
            WatchKind::TextDisappear {
                text: "Building...".into(),
            },
            Some(5000),
        )
        .unwrap();
        match already_gone.evaluate(&WatchSample {
            now_ms: 0,
            dirty_rects: &[],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: Some(&b1),
            ax_events_delta: 0,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 0);
                assert!(reason.contains("not present"), "{reason}");
            }
            other => panic!("expected immediate Matched, got {other:?}"),
        }
    }

    #[test]
    fn pixels_idle_tracks_quiet_window_resets_on_dirty_and_times_out() {
        let mut st = WatchState::new(WatchKind::PixelsIdle { quiet_ms: 500 }, Some(2000)).unwrap();
        // t=300: still 200ms short of 500ms quiet.
        assert_eq!(
            st.evaluate(&WatchSample {
                now_ms: 300,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        assert_eq!(st.next_quiet_wake_ms(300), Some(200));

        // t=450: dirty rect arrives -> resets last_dirty_ms to 450!
        assert_eq!(
            st.evaluate(&WatchSample {
                now_ms: 450,
                dirty_rects: &[Rect::new(20.0, 20.0, 40.0, 40.0)],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0,
            }),
            WatchDecision::Pending
        );
        assert_eq!(st.last_dirty_ms(), 450);
        assert_eq!(st.next_quiet_wake_ms(700), Some(250));

        // t=950: 500ms quiet since 450 -> matched!
        match st.evaluate(&WatchSample {
            now_ms: 950,
            dirty_rects: &[],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: None,
            ax_events_delta: 0,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 950);
                assert!(reason.contains("pixels idle"), "{reason}");
            }
            other => panic!("expected Matched, got {other:?}"),
        }

        // Continuous dirty rects until timeout -> TimedOut.
        let mut busy = WatchState::new(WatchKind::PixelsIdle { quiet_ms: 500 }, Some(1000)).unwrap();
        let d = [Rect::new(0.0, 0.0, 10.0, 10.0)];
        for t in [200, 600, 900] {
            assert_eq!(
                busy.evaluate(&WatchSample {
                    now_ms: t,
                    dirty_rects: &d,
                    window_bounds: bounds(),
                    full_invalidated: false,
                    ocr_lines: None,
                    ax_events_delta: 0
                }),
                WatchDecision::Pending
            );
        }
        assert!(matches!(
            busy.evaluate(&WatchSample {
                now_ms: 1000,
                dirty_rects: &d,
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::TimedOut { elapsed_ms: 1000, .. }
        ));
    }

    #[test]
    fn pixels_changed_accumulates_union_area_without_double_counting() {
        // Window is 1000x800 = 800_000 pt^2; 5% threshold = 40_000 pt^2.
        let mut st =
            WatchState::new(WatchKind::PixelsChanged { min_area_ratio: 0.05 }, Some(3000)).unwrap();
        // Same 100x200 (= 20_000 = 2.5%) rect arriving twice MUST NOT double-count to 5%!
        let r1 = [Rect::new(0.0, 0.0, 100.0, 200.0)];
        assert_eq!(
            st.evaluate(&WatchSample {
                now_ms: 100,
                dirty_rects: &r1,
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        assert_eq!(
            st.evaluate(&WatchSample {
                now_ms: 200,
                dirty_rects: &r1,
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );

        // Disjoint second 100x200 rect brings union coverage to 40_000 / 800_000 = 5.0% -> Matched!
        let r2 = [Rect::new(200.0, 0.0, 100.0, 200.0)];
        match st.evaluate(&WatchSample {
            now_ms: 350,
            dirty_rects: &r2,
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: None,
            ax_events_delta: 0,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 350);
                assert!(reason.contains("5.0%"), "{reason}");
            }
            other => panic!("expected Matched, got {other:?}"),
        }
    }

    #[test]
    fn ax_changed_wakes_on_first_event_and_times_out_when_silent() {
        let mut st = WatchState::new(WatchKind::AxChanged, Some(1500)).unwrap();
        assert_eq!(
            st.evaluate(&WatchSample {
                now_ms: 100,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::Pending
        );
        match st.evaluate(&WatchSample {
            now_ms: 240,
            dirty_rects: &[],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: None,
            ax_events_delta: 2,
        }) {
            WatchDecision::Matched { elapsed_ms, reason } => {
                assert_eq!(elapsed_ms, 240);
                assert!(reason.contains("2 events"), "{reason}");
            }
            other => panic!("expected Matched, got {other:?}"),
        }

        let mut silent = WatchState::new(WatchKind::AxChanged, Some(800)).unwrap();
        assert!(matches!(
            silent.evaluate(&WatchSample {
                now_ms: 800,
                dirty_rects: &[],
                window_bounds: bounds(),
                full_invalidated: false,
                ocr_lines: None,
                ax_events_delta: 0
            }),
            WatchDecision::TimedOut { elapsed_ms: 800, .. }
        ));
    }

    #[test]
    fn log_safe_description_never_leaks_watched_text_and_confirmation_is_confirmed() {
        let secret = "SuperSecretToken-9942";
        let kind = WatchKind::TextAppear { text: secret.into() };
        let safe = kind.log_safe_description();
        assert!(
            !safe.contains(secret),
            "log_safe_description must never include raw text: {safe}"
        );
        assert!(safe.contains("21 chars"), "{safe}");

        // TimedOut reason also never leaks raw watched text (it flows into agent.log on error).
        let mut st = WatchState::new(kind, Some(500)).unwrap();
        let empty: Vec<String> = vec![];
        match st.evaluate(&WatchSample {
            now_ms: 500,
            dirty_rects: &[],
            window_bounds: bounds(),
            full_invalidated: false,
            ocr_lines: Some(&empty),
            ax_events_delta: 0,
        }) {
            WatchDecision::TimedOut { reason, .. } => {
                assert!(
                    !reason.contains(secret),
                    "TimedOut reason must never leak raw watched text: {reason}"
                );
                assert!(reason.contains("21 chars"), "{reason}");
            }
            other => panic!("expected TimedOut, got {other:?}"),
        }

        let ver = format_watch_confirmation(420, "text \"Done\" appeared");
        assert_eq!(ver.status, VerificationStatus::Confirmed);
        assert!(ver.reason.contains("420 ms"));
        assert!(ver.hint.is_none());
        assert!(ver.next_call.is_none());

        let summary = ActiveWatcherSummary {
            id: 7,
            app_name: "Xcode".into(),
            window_id: 123,
            kind: WatchKind::TextDisappear {
                text: "Building...".into(),
            },
            description: "text disappear \"Building...\"".into(),
            elapsed_ms: 4200,
            timeout_ms: 30_000,
        };
        assert_eq!(
            summary.format_menu_line(),
            "Xcode · text disappear \"Building...\" (4s / 30s)"
        );
    }
}
