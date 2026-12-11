//! Virtual Cursor overlay and privacy-safe step narration (decision 0007).
//!
//! Renders Axle's Virtual Cursor (respecting `prefs::cursor_overlay()` and `AXLE_OVERLAY=0`):
//! a crisp vector pointer using Axle's 7-vertex cursor polygon (`tools/make-icon.py`) plus a
//! compact `"Axle"` badge that glides smoothly on an async non-blocking animator to target
//! coordinates (`click`, `drag`, `scroll`, `press`, `type`) with an expanding click pulse
//! ring and smooth fade-out when a batch finishes.
//!
//! Critical safety invariants enforced on the overlay window:
//! - `ignoresMouseEvents = true` (100% click-through; never intercepts user or synthetic input).
//! - `sharingType = NSWindowSharingNone (0)` by default (excluded from ScreenCaptureKit, Vision
//!   OCR, and screen recordings unless `AXLE_OVERLAY_RECORDABLE=1` is explicitly set).
//! - Non-activating borderless `AxleOverlayPanel` subclass (`canBecomeKeyWindow = false`,
//!   `canBecomeMainWindow = false`, `constrainFrameRect:toScreen:` unclamped so the cursor can
//!   reach screen edges).
//! - `CURSOR_WINDOW_ID` is registered immediately on creation and exposed via
//!   [`overlay_window_ids`] so `apps::window_owner_at` looks straight through it while NEVER
//!   skipping Axle's level-8 grant prompt (`prompt.rs`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axle_core::prefs::UseMode;
use axle_core::Rect;
use axle_proto::{Direction, Step, Target};
use objc2::runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use crate::ax::class;
use crate::ui::{ns, on_main, CgPoint, CgRect, CgSize};
use crate::{bg_input, prefs};

// ---------- geometry & visual palette (original Axle steel/ice + warm amber) ----------

/// TTL for caching `apps::displays()` bounds inside `overlay.rs` so 12 ms glide frames do not
/// re-enumerate screens on every tick.
const DISPLAY_CACHE_TTL: Duration = Duration::from_millis(500);

/// Virtual cursor panel dimensions (points) & pointer-tip hotspot inside the panel.
pub const CURSOR_W: f64 = 112.0;
pub const CURSOR_H: f64 = 68.0;
const CURSOR_PX_W: usize = 224; // @2x Retina
const CURSOR_PX_H: usize = 136;
pub const CURSOR_HOTSPOT_X: f64 = 28.0;
pub const CURSOR_HOTSPOT_Y: f64 = 24.0;

/// Axle's original 7-vertex cursor polygon from `tools/make-icon.py`.
const AXLE_CURSOR_POLY: [(f64, f64); 7] = [
    (0.0, 0.0),
    (0.0, 16.0),
    (3.6, 12.6),
    (6.4, 19.2),
    (9.2, 18.0),
    (6.4, 11.5),
    (11.5, 11.5),
];

/// `NSWindowSharingNone` (0): excludes window from ScreenCaptureKit & screen capture APIs.
const NS_WINDOW_SHARING_NONE: usize = 0;
/// `NSWindowSharingReadOnly` (1): opt-in only via `AXLE_OVERLAY_RECORDABLE=1` for demo video capture.
const NS_WINDOW_SHARING_READ_ONLY: usize = 1;
/// `NSStatusWindowLevel` (25).
const NS_STATUS_WINDOW_LEVEL: isize = 25;
/// `borderless (0) | NSWindowStyleMaskNonactivatingPanel (1 << 7)`.
const PANEL_STYLE_MASK: usize = 1usize << 7;
/// `canJoinAllSpaces (1) | stationary (1<<4) | ignoresCycle (1<<6) | fullScreenAuxiliary (1<<8)`.
const PANEL_COLLECTION_BEHAVIOR: usize = 1usize | (1 << 4) | (1 << 6) | (1 << 8);

/// Resolve `NSWindowSharingType` for overlay panels. Defaults strictly to `NSWindowSharingNone (0)`
/// so ScreenCaptureKit captures and Vision OCR never see Axle's own overlays; returns
/// `NSWindowSharingReadOnly (1)` only when `AXLE_OVERLAY_RECORDABLE=1` is explicitly set (e.g.
/// recording a user-facing demo video).
pub(crate) fn overlay_sharing_type(env_recordable: Option<&str>) -> usize {
    if bg_input::parse_env_bool(env_recordable, false) {
        NS_WINDOW_SHARING_READ_ONLY
    } else {
        NS_WINDOW_SHARING_NONE
    }
}

const TAG_CURSOR_IMG: isize = 201;
const TAG_CURSOR_TAG_LABEL: isize = 202;

use crate::ffi_cg::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpaceCreateDeviceRGB, CGColorSpaceRelease,
    CGContextAddArc, CGContextAddArcToPoint, CGContextAddLineToPoint, CGContextBeginPath,
    CGContextClosePath, CGContextFillPath, CGContextMoveToPoint, CGContextRelease,
    CGContextSetAllowsAntialiasing, CGContextSetLineJoin, CGContextSetLineWidth,
    CGContextSetRGBFillColor, CGContextSetRGBStrokeColor, CGContextSetShouldAntialias,
    CGContextStrokePath, CGImageRelease, BITMAP_INFO_RGBA,
};

const CG_LINE_JOIN_ROUND: i32 = 1;

// ---------- pure math, state machine, formatting & coordinate helpers (unit-tested) ----------

/// Effective overlay policy resolved from `prefs.json` + `AXLE_OVERLAY` env override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayPolicy {
    /// Whether the Virtual Cursor & click pulse ring are enabled.
    pub cursor_enabled: bool,
}

pub fn resolve_overlay_policy(
    pref_cursor_overlay: bool,
    env_axle_overlay: Option<&str>,
) -> OverlayPolicy {
    match env_axle_overlay.and_then(axle_core::prefs::parse_toggle) {
        Some(false) => OverlayPolicy {
            cursor_enabled: false,
        },
        Some(true) => OverlayPolicy { cursor_enabled: true },
        None => OverlayPolicy {
            cursor_enabled: pref_cursor_overlay,
        },
    }
}

pub fn current_overlay_policy() -> OverlayPolicy {
    let env_val = std::env::var("AXLE_OVERLAY").ok();
    resolve_overlay_policy(prefs::get().cursor_overlay, env_val.as_deref())
}

/// Whether a main-thread draw/show closure for `gen` is still live (guards against stale
/// `update_cursor_on_main` closures queued right before `end_batch(true)` or a newer batch).
pub(crate) fn should_apply_live_frame(gen: u64, live_gen: u64) -> bool {
    gen != 0 && live_gen == gen
}

/// Whether a main-thread fade/hide closure for `gen` still owns the fade-out (guards against
/// stale `FadeOut` alpha/hide closures dimming or hiding a newly started batch).
pub(crate) fn should_apply_fade_frame(gen: u64, live_gen: u64, fade_gen: u64) -> bool {
    gen != 0 && live_gen == 0 && fade_gen == gen
}

/// Format a human-readable, privacy-safe step action phrase (without step counter).
///
/// Security/privacy invariant: callers MUST pass ONLY element labels or non-secret metadata in
/// `target_desc` — NEVER raw typed text, pasted text, `set_value` payloads, or passwords.
pub fn format_step_action(op: &str, target_desc: Option<&str>) -> String {
    let clean = target_desc
        .map(|s| axle_core::serialize::clip(s.trim(), 28))
        .filter(|s| !s.is_empty());
    match op.trim().to_ascii_lowercase().as_str() {
        "press" => match clean {
            Some(t) => format!("Pressing \"{t}\""),
            None => "Pressing element".into(),
        },
        "click" => match clean {
            Some(t) => format!("Clicking \"{t}\""),
            None => "Clicking".into(),
        },
        "type" => match clean {
            Some(t) => format!("Typing into \"{t}\""),
            None => "Typing into focused field".into(),
        },
        "paste" => match clean {
            Some(t) => format!("Pasting into \"{t}\""),
            None => "Pasting into focused field".into(),
        },
        "set_value" => match clean {
            Some(t) => format!("Setting \"{t}\""),
            None => "Setting value".into(),
        },
        "select_text" => match clean {
            Some(t) => format!("Selecting text in \"{t}\""),
            None => "Selecting text".into(),
        },
        "drag" => match clean {
            Some(t) => format!("Dragging \"{t}\""),
            None => "Dragging".into(),
        },
        "scroll" => match clean {
            Some(t) => format!("Scrolling {t}"),
            None => "Scrolling".into(),
        },
        "key" => match clean {
            Some(t) => format!("Pressing key {t}"),
            None => "Pressing key".into(),
        },
        "menu" => match clean {
            Some(t) => format!("Choosing menu \"{t}\""),
            None => "Choosing menu item".into(),
        },
        "action" => match clean {
            Some(t) => format!("Running action on \"{t}\""),
            None => "Running action".into(),
        },
        "focus" => match clean {
            Some(t) => format!("Focusing \"{t}\""),
            None => "Focusing element".into(),
        },
        "wait_for" => match clean {
            Some(t) => format!("Waiting for \"{t}\""),
            None => "Waiting for UI".into(),
        },
        "wait_for_change" => match clean {
            Some(t) => format!("Watching for \"{t}\""),
            None => "Watching for change".into(),
        },
        "wait" => match clean {
            Some(t) => format!("Waiting {t}"),
            None => "Waiting".into(),
        },
        "read" => match clean {
            Some(t) => format!("Reading \"{t}\""),
            None => "Reading element".into(),
        },
        "raise" => "Raising window".into(),
        other => match clean {
            Some(t) => format!("Running {other} on \"{t}\""),
            None => format!("Running {other}"),
        },
    }
}

/// Pure helper formatting a step narration with a 1-based `(step/total)` progress suffix
/// (`idx` is 0-based: `idx = 1, total = 4` renders `(2/4)`).
///
/// Privacy invariant: NEVER includes raw typed/pasted text or passwords — for `type`/`paste`/
/// `set_value`/`select_text` only the target field label is rendered.
pub fn format_step_narration(op: &str, target_desc: Option<&str>, idx: usize, total: usize) -> String {
    let action = format_step_action(op, target_desc);
    if total > 0 {
        let step_num = idx.saturating_add(1).min(total);
        format!("{action} ({step_num}/{total})")
    } else {
        action
    }
}

fn describe_target_safe(t: &Target) -> Option<String> {
    match t {
        Target::Index { index, fingerprint } => {
            if fingerprint.role == "AXSecureTextField"
                || fingerprint.subrole.as_deref() == Some("AXSecureTextField")
            {
                return Some("protected field".into());
            }
            if let Some(l) = fingerprint
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(axle_core::serialize::clip(l, 28))
            } else if !fingerprint.role.is_empty() {
                Some(fingerprint.role.trim_start_matches("AX").to_string())
            } else {
                Some(format!("#{index}"))
            }
        }
        Target::Query(q) => {
            if q.role.as_deref().is_some_and(|r| {
                r.eq_ignore_ascii_case("AXSecureTextField") || r.eq_ignore_ascii_case("SecureTextField")
            }) {
                return Some("protected field".into());
            }
            q.text
                .as_deref()
                .or(q.id.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| axle_core::serialize::clip(s, 28))
                .or_else(|| {
                    q.role
                        .as_deref()
                        .map(|r| r.trim().trim_start_matches("AX"))
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
        }
        Target::Point { x, y } => Some(format!("({x:.0}, {y:.0})")),
        Target::Text(tt) => {
            let s = tt.text.trim();
            (!s.is_empty()).then(|| axle_core::serialize::clip(s, 28))
        }
    }
}

/// Only expose modifier shortcuts (`cmd+s`) and named non-character keys (`Return`, `Tab`, `Esc`,
/// arrows, function keys); redact single printable characters so keystrokes are never leaked.
fn safe_chord_label(chord: &str) -> Option<String> {
    let c = chord.trim();
    if c.is_empty() || c.chars().any(char::is_whitespace) {
        return None;
    }
    if c.contains('+') || c.chars().count() > 1 {
        Some(axle_core::serialize::clip(c, 24))
    } else {
        None
    }
}

/// Produce a privacy-safe, human-readable action phrase for a protocol [`Step`].
///
/// Strictly redacts `Type.text`, `Paste.text`, `SetValue.value`, `SelectText.text`, and single
/// printable `Key.chord` characters so secrets/passwords can never reach the overlay or Menu Bar.
pub fn narrate_step(step: &Step) -> String {
    let (op, desc) = match step {
        Step::Press { target, .. } => ("press", describe_target_safe(target)),
        Step::Click { target, .. } => ("click", describe_target_safe(target)),
        Step::Drag { path, .. } => ("drag", path.first().and_then(describe_target_safe)),
        Step::SetValue { target, .. } => ("set_value", describe_target_safe(target)),
        Step::SelectText { target, .. } => ("select_text", describe_target_safe(target)),
        Step::Action { target, name } => {
            let desc = describe_target_safe(target).or_else(|| {
                let n = name.trim().trim_start_matches("AX");
                (!n.is_empty()).then(|| n.to_string())
            });
            ("action", desc)
        }
        Step::Focus { target } => ("focus", describe_target_safe(target)),
        Step::Scroll {
            target, direction, ..
        } => {
            let dir = match direction {
                Direction::Up => "up",
                Direction::Down => "down",
                Direction::Left => "left",
                Direction::Right => "right",
            };
            let desc = match target.as_ref().and_then(describe_target_safe) {
                Some(t) => format!("{dir} in \"{t}\""),
                None => dir.to_string(),
            };
            ("scroll", Some(desc))
        }
        Step::Key { chord, .. } => ("key", safe_chord_label(chord)),
        Step::Type { target, .. } => ("type", target.as_ref().and_then(describe_target_safe)),
        Step::Paste { target, .. } => ("paste", target.as_ref().and_then(describe_target_safe)),
        Step::Menu { path } => ("menu", (!path.is_empty()).then(|| path.join(" > "))),
        Step::WaitFor {
            query, text, gone, ..
        } => {
            let base = text
                .as_ref()
                .map(|t| t.text.trim())
                .filter(|s| !s.is_empty())
                .map(|s| axle_core::serialize::clip(s, 24))
                .or_else(|| describe_target_safe(&Target::Query(query.clone())));
            let desc = match (base, *gone) {
                (Some(b), true) => Some(format!("{b} to vanish")),
                (Some(b), false) => Some(b),
                (None, true) => Some("element to vanish".into()),
                (None, false) => None,
            };
            ("wait_for", desc)
        }
        Step::WaitForChange { watch, .. } => ("wait_for_change", Some(watch.log_safe_description())),
        Step::Wait { ms } => ("wait", Some(format!("{ms} ms"))),
        Step::Read { target, .. } => ("read", describe_target_safe(target)),
        Step::Raise { .. } => ("raise", None),
    };
    format_step_narration(op, desc.as_deref(), 0, 0)
}

/// TTL-cached display bounds avoiding `NSScreen` enumeration on every 12 ms glide frame.
struct DisplayBoundsCache {
    fetched_at: Option<Instant>,
    bounds: Vec<Rect>,
}

impl DisplayBoundsCache {
    const fn new() -> Self {
        Self {
            fetched_at: None,
            bounds: Vec::new(),
        }
    }

    fn get_or_refresh(
        &mut self,
        now: Instant,
        ttl: Duration,
        fetch: impl FnOnce() -> Vec<Rect>,
    ) -> Vec<Rect> {
        let fresh = self
            .fetched_at
            .is_some_and(|at| !self.bounds.is_empty() && now.saturating_duration_since(at) < ttl);
        if !fresh {
            self.bounds = fetch();
            self.fetched_at = Some(now);
        }
        self.bounds.clone()
    }

    fn clear(&mut self) {
        self.fetched_at = None;
        self.bounds.clear();
    }
}

static DISPLAY_CACHE: Mutex<DisplayBoundsCache> = Mutex::new(DisplayBoundsCache::new());

fn cached_display_bounds_on_main() -> Vec<Rect> {
    let mut cache = DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.get_or_refresh(Instant::now(), DISPLAY_CACHE_TTL, || {
        crate::apps::displays().into_iter().map(|d| d.frame).collect()
    })
}

/// Convert a global top-left screen point `(gx, gy)` (Axle/Quartz space) into the Cocoa
/// bottom-left frame origin for the Virtual Cursor panel so its tip lands exactly on `(gx, gy)`.
///
/// Works across multi-display arrangements (including negative X/Y displays) because Cocoa
/// anchors `(0, 0)` at the bottom-left of `NSScreen.screens[0]` (`main_display_h`).
pub fn global_to_cocoa_cursor_origin(gx: f64, gy: f64, main_display_h: f64) -> (f64, f64) {
    let top_left_x = gx - CURSOR_HOTSPOT_X;
    let top_left_y = gy - CURSOR_HOTSPOT_Y;
    let cocoa_y = main_display_h - (top_left_y + CURSOR_H);
    (top_left_x, cocoa_y)
}

/// Clamp a global point `(gx, gy)` into the nearest display bounds (if displays are known) so
/// bogus/NaN coordinates never send the cursor panel off-world.
pub fn clamp_point_to_displays(gx: f64, gy: f64, displays: &[Rect]) -> Option<(f64, f64)> {
    if !gx.is_finite() || !gy.is_finite() {
        return None;
    }
    if displays.is_empty() {
        return Some((gx, gy));
    }
    // Already inside a display -> keep exact coordinates.
    for d in displays {
        if d.w > 0.0 && d.h > 0.0 && gx >= d.x && gx <= d.x + d.w && gy >= d.y && gy <= d.y + d.h {
            return Some((gx, gy));
        }
    }
    // Otherwise clamp to the display with minimum Euclidean distance.
    let mut best: Option<(f64, (f64, f64))> = None;
    for d in displays {
        if d.w <= 0.0 || d.h <= 0.0 {
            continue;
        }
        let cx = gx.clamp(d.x, (d.x + d.w - 1.0).max(d.x));
        let cy = gy.clamp(d.y, (d.y + d.h - 1.0).max(d.y));
        let dist = (gx - cx).hypot(gy - cy);
        if best.is_none_or(|(bd, _)| dist < bd) {
            best = Some((dist, (cx, cy)));
        }
    }
    best.map(|(_, pt)| pt)
}

/// Cubic ease-out curve `1 - (1 - t)^3` for smooth cursor deceleration.
pub fn ease_out_cubic(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    1.0 - inv * inv * inv
}

/// Plan smooth cursor glide waypoints from `from` to `to` (global screen points).
///
/// - When `from` is `None` or distance `< 20 pt`: snaps directly (`vec![to]`).
/// - For longer hops: interpolates with ease-out cubic spacing and a subtle perpendicular arc
///   (at most 16 pt) so long cross-window hops feel fluid without overshooting.
pub fn plan_cursor_glide(from: Option<(f64, f64)>, to: (f64, f64), max_steps: usize) -> Vec<(f64, f64)> {
    let Some(start) = from else {
        return vec![to];
    };
    let dx = to.0 - start.0;
    let dy = to.1 - start.1;
    let dist = dx.hypot(dy);
    if !dist.is_finite() || dist < 20.0 || max_steps <= 1 {
        return vec![to];
    }
    let steps = (((dist / 45.0).ceil() as usize).clamp(4, max_steps)).max(2);
    // Gentle arc perpendicular to motion, capped at 16 pt.
    let arc = if dist >= 100.0 {
        (dist * 0.05).min(16.0)
    } else {
        0.0
    };
    let (nx, ny) = (-dy / dist, dx / dist);
    let ctrl = (
        (start.0 + to.0) * 0.5 + nx * arc,
        (start.1 + to.1) * 0.5 + ny * arc,
    );

    let mut pts = Vec::with_capacity(steps);
    for i in 1..=steps {
        let u = ease_out_cubic(i as f64 / steps as f64);
        let omt = 1.0 - u;
        let x = omt * omt * start.0 + 2.0 * omt * u * ctrl.0 + u * u * to.0;
        let y = omt * omt * start.1 + 2.0 * omt * u * ctrl.1 + u * u * to.1;
        pts.push((x, y));
    }
    if let Some(last) = pts.last_mut() {
        *last = to;
    }
    pts
}

/// Pure click-pulse ring animation parameters at normalized progress `t in [0, 1]`:
/// returns `(radius_pt, alpha)`.
pub fn pulse_ring_frame(t: f64) -> (f64, f64) {
    let u = ease_out_cubic(t);
    let radius = 5.0 + 18.0 * u;
    let alpha = (1.0 - u) * 0.88;
    (radius, alpha.max(0.0))
}

/// Pure state machine tracking batch activity, cursor position, and generation epochs so
/// delayed fade-outs from an older batch NEVER hide a newer batch.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlayStateMachine {
    pub generation: u64,
    pub active: bool,
    pub cursor_pos: Option<(f64, f64)>,
    pub cursor_visible: bool,
}

impl OverlayStateMachine {
    pub fn begin(&mut self, policy: OverlayPolicy) -> u64 {
        self.generation = match self.generation.wrapping_add(1) {
            0 => 1,
            g => g,
        };
        self.active = true;
        if !policy.cursor_enabled {
            self.cursor_visible = false;
            self.cursor_pos = None;
        }
        self.generation
    }

    pub fn has_visible_overlay(&self) -> bool {
        self.cursor_visible
    }

    pub fn move_to(&mut self, pt: (f64, f64), policy: OverlayPolicy) -> Vec<(f64, f64)> {
        if !policy.cursor_enabled {
            self.cursor_visible = false;
            return Vec::new();
        }
        let path = plan_cursor_glide(self.cursor_pos, pt, 10);
        self.cursor_pos = Some(pt);
        self.cursor_visible = true;
        path
    }

    pub fn end(&mut self) -> u64 {
        self.active = false;
        self.generation
    }

    /// True if a delayed hide for `gen` should hide the overlays now (no newer batch began).
    pub fn should_hide_for(&self, gen: u64) -> bool {
        !self.active && self.generation == gen
    }

    pub fn mark_hidden(&mut self) {
        self.cursor_visible = false;
        self.cursor_pos = None;
    }
}

// ---------- CoreGraphics @2x renderers (headless-testable, zero private APIs) ----------

fn mode_accent_rgb(mode: UseMode) -> (f64, f64, f64) {
    match mode {
        // Steel-ice blue (#4fb3ff) from Axle's hubcap glow
        UseMode::Background => (0.310, 0.702, 1.000),
        // Warm amber (#ff9f1c) for explicit Front Use
        UseMode::Front => (1.000, 0.624, 0.110),
    }
}

pub(crate) unsafe fn add_rounded_rect(ctx: *mut c_void, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5);
    CGContextBeginPath(ctx);
    CGContextMoveToPoint(ctx, x + r, y);
    CGContextAddArcToPoint(ctx, x + w, y, x + w, y + h, r);
    CGContextAddArcToPoint(ctx, x + w, y + h, x, y + h, r);
    CGContextAddArcToPoint(ctx, x, y + h, x, y, r);
    CGContextAddArcToPoint(ctx, x, y, x + w, y, r);
    CGContextClosePath(ctx);
}

/// Render Axle's Virtual Cursor sprite (`@2x` 224×136 px RGBA): optional expanding click pulse
/// ring at the pointer tip, Axle's 7-vertex steel-ice cursor polygon, mode hub dot, and the
/// compact dark-steel pill backing for the `"Axle"` badge.
pub(crate) fn render_cursor_rgba(mode: UseMode, pulse_progress: Option<f64>) -> Vec<u8> {
    let mut buf = vec![0u8; CURSOR_PX_W * CURSOR_PX_H * 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            CURSOR_PX_W,
            CURSOR_PX_H,
            8,
            CURSOR_PX_W * 4,
            space,
            BITMAP_INFO_RGBA,
        );
        if !ctx.is_null() {
            CGContextSetAllowsAntialiasing(ctx, true);
            CGContextSetShouldAntialias(ctx, true);
            CGContextSetLineJoin(ctx, CG_LINE_JOIN_ROUND);

            let scale = 2.0; // @2x Retina
            let h_px = CURSOR_PX_H as f64;
            let to_cg = |x_pt: f64, y_pt: f64| -> (f64, f64) { (x_pt * scale, h_px - y_pt * scale) };
            let (ar, ag, ab) = mode_accent_rgb(mode);

            // 1. Optional expanding click pulse ring centered directly on the pointer tip hotspot.
            if let Some(t) = pulse_progress {
                let (rad_pt, alpha) = pulse_ring_frame(t);
                if alpha > 0.01 {
                    let (hx, hy) = to_cg(CURSOR_HOTSPOT_X, CURSOR_HOTSPOT_Y);
                    // Soft fill wash
                    CGContextSetRGBFillColor(ctx, ar, ag, ab, alpha * 0.22);
                    CGContextBeginPath(ctx);
                    CGContextAddArc(ctx, hx, hy, rad_pt * scale, 0.0, std::f64::consts::TAU, 0);
                    CGContextFillPath(ctx);
                    // Crisp outer pulse stroke
                    CGContextSetRGBStrokeColor(ctx, ar, ag, ab, alpha);
                    CGContextSetLineWidth(ctx, 4.0);
                    CGContextBeginPath(ctx);
                    CGContextAddArc(ctx, hx, hy, rad_pt * scale, 0.0, std::f64::consts::TAU, 0);
                    CGContextStrokePath(ctx);
                }
            }

            // 2. Compact "Axle" pill capsule tucked to lower-right of cursor tail.
            let bx = 46.0 * scale;
            let by_top = 38.0;
            let bw = 46.0 * scale;
            let bh = 18.0 * scale;
            let by_cg = h_px - (by_top * scale + bh);
            CGContextSetRGBFillColor(ctx, 0.059, 0.090, 0.141, 0.90);
            add_rounded_rect(ctx, bx, by_cg, bw, bh, bh * 0.5);
            CGContextFillPath(ctx);

            CGContextSetRGBStrokeColor(ctx, ar, ag, ab, 0.85);
            CGContextSetLineWidth(ctx, 2.0);
            add_rounded_rect(ctx, bx + 1.0, by_cg + 1.0, bw - 2.0, bh - 2.0, bh * 0.5 - 1.0);
            CGContextStrokePath(ctx);

            // 3. Soft cast shadow beneath Axle's 7-vertex cursor polygon.
            let poly_scale = 1.25;
            let draw_poly = |ox_pt: f64, oy_pt: f64| {
                CGContextBeginPath(ctx);
                let (x0, y0) = to_cg(
                    CURSOR_HOTSPOT_X + ox_pt + AXLE_CURSOR_POLY[0].0 * poly_scale,
                    CURSOR_HOTSPOT_Y + oy_pt + AXLE_CURSOR_POLY[0].1 * poly_scale,
                );
                CGContextMoveToPoint(ctx, x0, y0);
                for &(px, py) in &AXLE_CURSOR_POLY[1..] {
                    let (x, y) = to_cg(
                        CURSOR_HOTSPOT_X + ox_pt + px * poly_scale,
                        CURSOR_HOTSPOT_Y + oy_pt + py * poly_scale,
                    );
                    CGContextAddLineToPoint(ctx, x, y);
                }
                CGContextClosePath(ctx);
            };

            CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 0.30);
            draw_poly(1.5, 2.5);
            CGContextFillPath(ctx);

            // 4. Cursor outer steel rim + ice-white body.
            CGContextSetRGBStrokeColor(ctx, 0.055, 0.075, 0.114, 0.98);
            CGContextSetLineWidth(ctx, 4.4);
            draw_poly(0.0, 0.0);
            CGContextStrokePath(ctx);

            CGContextSetRGBFillColor(ctx, 0.945, 0.965, 0.992, 1.0);
            draw_poly(0.0, 0.0);
            CGContextFillPath(ctx);

            // 5. Mode-colored axle hub pin inside the cursor body.
            let (dot_x, dot_y) = to_cg(CURSOR_HOTSPOT_X + 4.8, CURSOR_HOTSPOT_Y + 11.4);
            CGContextSetRGBFillColor(ctx, ar, ag, ab, 1.0);
            CGContextBeginPath(ctx);
            CGContextAddArc(ctx, dot_x, dot_y, 2.3 * scale, 0.0, std::f64::consts::TAU, 0);
            CGContextFillPath(ctx);

            CGContextRelease(ctx);
        }
        if !space.is_null() {
            CGColorSpaceRelease(space);
        }
    }
    buf
}

pub(crate) unsafe fn rgba_to_nsimage(
    mut rgba: Vec<u8>,
    px_w: usize,
    px_h: usize,
    pt_w: f64,
    pt_h: f64,
) -> *mut AnyObject {
    let space = CGColorSpaceCreateDeviceRGB();
    let ctx = CGBitmapContextCreate(
        rgba.as_mut_ptr() as *mut c_void,
        px_w,
        px_h,
        8,
        px_w * 4,
        space,
        BITMAP_INFO_RGBA,
    );
    let cg_img = if ctx.is_null() {
        std::ptr::null()
    } else {
        CGBitmapContextCreateImage(ctx)
    };
    if !ctx.is_null() {
        CGContextRelease(ctx);
    }
    if !space.is_null() {
        CGColorSpaceRelease(space);
    }
    if cg_img.is_null() {
        return std::ptr::null_mut();
    }
    let img: *mut AnyObject = msg_send![class(c"NSImage"), alloc];
    let img: *mut AnyObject = msg_send![img, initWithCGImage: cg_img, size: CgSize { w: pt_w, h: pt_h }];
    CGImageRelease(cg_img);
    img
}

// ---------- custom non-activating unclamped NSPanel subclass ----------

unsafe extern "C-unwind" fn panel_constrain_frame(
    _this: *mut AnyObject,
    _sel: Sel,
    frame: CgRect,
    _screen: *mut AnyObject,
) -> CgRect {
    frame
}

unsafe extern "C-unwind" fn panel_can_become_key(_this: *mut AnyObject, _sel: Sel) -> Bool {
    Bool::NO
}

unsafe extern "C-unwind" fn panel_can_become_main(_this: *mut AnyObject, _sel: Sel) -> Bool {
    Bool::NO
}

fn overlay_panel_class() -> &'static AnyClass {
    static CLS: OnceLock<&'static AnyClass> = OnceLock::new();
    CLS.get_or_init(
        || match ClassBuilder::new(c"AxleOverlayPanel", class(c"NSPanel")) {
            Some(mut b) => {
                unsafe {
                    b.add_method(
                        sel!(constrainFrameRect:toScreen:),
                        panel_constrain_frame
                            as unsafe extern "C-unwind" fn(
                                *mut AnyObject,
                                Sel,
                                CgRect,
                                *mut AnyObject,
                            ) -> CgRect,
                    );
                    b.add_method(
                        sel!(canBecomeKeyWindow),
                        panel_can_become_key as unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Bool,
                    );
                    b.add_method(
                        sel!(canBecomeMainWindow),
                        panel_can_become_main
                            as unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> Bool,
                    );
                }
                b.register()
            }
            None => class(c"AxleOverlayPanel"),
        },
    )
}

unsafe fn configure_overlay_panel(rect: CgRect) -> *mut AnyObject {
    let cls = overlay_panel_class();
    let panel: *mut AnyObject = msg_send![cls, alloc];
    let panel: *mut AnyObject = msg_send![panel, initWithContentRect: rect, styleMask: PANEL_STYLE_MASK, backing: 2usize, defer: false];
    let _: () = msg_send![panel, setLevel: NS_STATUS_WINDOW_LEVEL];
    let _: () = msg_send![panel, setIgnoresMouseEvents: true];
    let sharing = overlay_sharing_type(std::env::var("AXLE_OVERLAY_RECORDABLE").ok().as_deref());
    let _: () = msg_send![panel, setSharingType: sharing];
    let _: () = msg_send![panel, setOpaque: false];
    let clear: *mut AnyObject = msg_send![class(c"NSColor"), clearColor];
    let _: () = msg_send![panel, setBackgroundColor: clear];
    let _: () = msg_send![panel, setHasShadow: false];
    let _: () = msg_send![panel, setReleasedWhenClosed: false];
    let _: () = msg_send![panel, setHidesOnDeactivate: false];
    let _: () = msg_send![panel, setAnimationBehavior: 2isize];
    let _: () = msg_send![panel, setCollectionBehavior: PANEL_COLLECTION_BEHAVIOR];
    panel
}

// ---------- main-thread panel & window ID registry ----------

static CURSOR_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Cached static `@2x` `NSImage` sprites (main thread only; released in `teardown_on_main`).
static CURSOR_IMG_BG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CURSOR_IMG_FRONT: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static LAST_CURSOR_IMG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CURSOR_WINDOW_ID: AtomicU32 = AtomicU32::new(0);
static OVERLAY_ENABLED_MAIN: AtomicBool = AtomicBool::new(true);
/// Generation currently permitted to show/update live overlay panels (0 when inactive/stopped).
static LIVE_GEN: AtomicU64 = AtomicU64::new(0);
/// Generation currently permitted to animate fade-out / final hide (0 when live or stopped).
static FADE_GEN: AtomicU64 = AtomicU64::new(0);

unsafe fn cached_cursor_image_on_main(mode: UseMode) -> *mut AnyObject {
    let slot = match mode {
        UseMode::Background => &CURSOR_IMG_BG,
        UseMode::Front => &CURSOR_IMG_FRONT,
    };
    let existing = slot.load(Ordering::Relaxed);
    if !existing.is_null() {
        return existing;
    }
    let img = rgba_to_nsimage(
        render_cursor_rgba(mode, None),
        CURSOR_PX_W,
        CURSOR_PX_H,
        CURSOR_W,
        CURSOR_H,
    );
    if !img.is_null() {
        slot.store(img, Ordering::Relaxed);
    }
    img
}

/// Currently allocated Axle click-through overlay window IDs (Virtual Cursor).
///
/// Passed to `apps::window_owner_at` so Axle's hit tests and occlusion checks look straight
/// through overlay panels while NEVER skipping Axle's level-8 Grant Prompt (`prompt.rs`).
pub fn overlay_window_ids() -> [u32; 1] {
    [CURSOR_WINDOW_ID.load(Ordering::SeqCst)]
}

unsafe fn ensure_cursor_panel_on_main() -> *mut AnyObject {
    let existing = CURSOR_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let panel = configure_overlay_panel(CgRect {
        o: CgPoint { x: 0.0, y: 0.0 },
        s: CgSize {
            w: CURSOR_W,
            h: CURSOR_H,
        },
    });
    let content: *mut AnyObject = msg_send![panel, contentView];

    let img_view: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let img_view: *mut AnyObject = msg_send![img_view, initWithFrame: CgRect { o: CgPoint { x: 0.0, y: 0.0 }, s: CgSize { w: CURSOR_W, h: CURSOR_H } }];
    let _: () = msg_send![img_view, setTag: TAG_CURSOR_IMG];
    let _: () = msg_send![content, addSubview: img_view];
    let _: () = msg_send![img_view, release];

    let badge: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns("Axle")];
    let white: *mut AnyObject = msg_send![class(c"NSColor"), whiteColor];
    let _: () = msg_send![badge, setTextColor: white];
    let font: *mut AnyObject = msg_send![class(c"NSFont"), boldSystemFontOfSize: 10.5f64];
    let _: () = msg_send![badge, setFont: font];
    let _: () = msg_send![badge, setAlignment: 1isize]; // center
                                                        // Cocoa bottom-up y inside 68pt panel: badge rect top=38, h=18 -> bottom=12
    let _: () = msg_send![badge, setFrame: CgRect { o: CgPoint { x: 46.0, y: 14.0 }, s: CgSize { w: 46.0, h: 14.0 } }];
    let _: () = msg_send![badge, setTag: TAG_CURSOR_TAG_LABEL];
    let _: () = msg_send![content, addSubview: badge];

    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        CURSOR_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
    CURSOR_PANEL.store(panel, Ordering::SeqCst);
    panel
}

unsafe fn main_display_height_on_main(displays: &[Rect]) -> f64 {
    let screens: *mut AnyObject = msg_send![class(c"NSScreen"), screens];
    let n: usize = if screens.is_null() {
        0
    } else {
        msg_send![screens, count]
    };
    if n > 0 {
        let s0: *mut AnyObject = msg_send![screens, objectAtIndex: 0usize];
        let f: CgRect = msg_send![s0, frame];
        if f.s.h > 0.0 {
            return f.s.h;
        }
    }
    displays
        .first()
        .map(|d| d.h)
        .filter(|&h| h > 0.0)
        .unwrap_or(900.0)
}

unsafe fn update_cursor_on_main(
    gen: u64,
    gx: f64,
    gy: f64,
    mode: UseMode,
    pulse: Option<f64>,
    alpha: f64,
) {
    if !OVERLAY_ENABLED_MAIN.load(Ordering::Relaxed)
        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
    {
        return;
    }
    let panel = ensure_cursor_panel_on_main();
    let content: *mut AnyObject = msg_send![panel, contentView];
    let img_view: *mut AnyObject = msg_send![content, viewWithTag: TAG_CURSOR_IMG];
    if !img_view.is_null() {
        if pulse.is_some() {
            LAST_CURSOR_IMG.store(std::ptr::null_mut(), Ordering::Relaxed);
            let img = rgba_to_nsimage(
                render_cursor_rgba(mode, pulse),
                CURSOR_PX_W,
                CURSOR_PX_H,
                CURSOR_W,
                CURSOR_H,
            );
            if !img.is_null() {
                let _: () = msg_send![img_view, setImage: img];
                let _: () = msg_send![img, release];
            }
        } else {
            let img = cached_cursor_image_on_main(mode);
            if !img.is_null() && LAST_CURSOR_IMG.swap(img, Ordering::Relaxed) != img {
                let _: () = msg_send![img_view, setImage: img];
            }
        }
    }
    let displays = cached_display_bounds_on_main();
    let Some((cx_pt, cy_pt)) = clamp_point_to_displays(gx, gy, &displays) else {
        return;
    };
    let main_h = main_display_height_on_main(&displays);
    let (cx, cy) = global_to_cocoa_cursor_origin(cx_pt, cy_pt, main_h);
    let _: () = msg_send![panel, setFrameOrigin: CgPoint { x: cx, y: cy }];
    let _: () = msg_send![panel, setAlphaValue: alpha.clamp(0.0, 1.0)];
    let _: () = msg_send![panel, orderFrontRegardless];
    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        CURSOR_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
}

/// Immediately hide the Virtual Cursor panel on the main thread (e.g. Menu Bar toggle off).
pub fn hide_cursor_on_main() {
    OVERLAY_ENABLED_MAIN.store(false, Ordering::Relaxed);
    let panel = CURSOR_PANEL.load(Ordering::SeqCst);
    if !panel.is_null() {
        unsafe {
            let _: () = msg_send![panel, orderOut: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

unsafe fn hide_all_on_main() {
    let cur = CURSOR_PANEL.load(Ordering::SeqCst);
    if !cur.is_null() {
        let _: () = msg_send![cur, orderOut: std::ptr::null_mut::<AnyObject>()];
    }
}

/// Permanently close and release overlay panels during clean agent shutdown (main thread).
pub fn teardown_on_main() {
    LIVE_GEN.store(0, Ordering::SeqCst);
    FADE_GEN.store(0, Ordering::SeqCst);
    ANIM_SEQ.fetch_add(1, Ordering::SeqCst);
    clear_anim_queue();
    OVERLAY_ENABLED_MAIN.store(false, Ordering::SeqCst);
    let cur = CURSOR_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    LAST_CURSOR_IMG.store(std::ptr::null_mut(), Ordering::SeqCst);
    DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let imgs = [
        CURSOR_IMG_BG.swap(std::ptr::null_mut(), Ordering::SeqCst),
        CURSOR_IMG_FRONT.swap(std::ptr::null_mut(), Ordering::SeqCst),
    ];
    CURSOR_WINDOW_ID.store(0, Ordering::SeqCst);
    unsafe {
        if !cur.is_null() {
            let _: () = msg_send![cur, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![cur, close];
            let _: () = msg_send![cur, release];
        }
        for img in imgs {
            if !img.is_null() {
                let _: () = msg_send![img, release];
            }
        }
    }
}

// ---------- async non-blocking cursor animator ----------

#[derive(Clone, Debug, PartialEq)]
enum CursorCmd {
    Move { pt: (f64, f64), mode: UseMode, gen: u64 },
    Pulse { pt: (f64, f64), mode: UseMode, gen: u64 },
}

#[derive(Clone, Debug, PartialEq)]
enum NextAnim {
    Cursor(CursorCmd),
    FadeOut { gen: u64, after_cursor: bool },
}

#[derive(Default, Debug)]
struct AnimSlots {
    cursor: Option<CursorCmd>,
    pending_fade: Option<u64>,
    ran_cursor_gen: u64,
}

impl AnimSlots {
    fn clear(&mut self) {
        self.cursor = None;
        self.pending_fade = None;
    }

    fn push_cursor(&mut self, cmd: CursorCmd) {
        self.cursor = Some(cmd);
    }

    fn push_fade(&mut self, gen: u64) {
        // Keep any queued Move/Pulse intact so fast single-step batches finish gliding and
        // pulsing before fading out.
        self.pending_fade = Some(gen);
    }

    fn pop_next(&mut self) -> Option<NextAnim> {
        if let Some(cmd) = self.cursor.take() {
            let gen = match cmd {
                CursorCmd::Move { gen, .. } | CursorCmd::Pulse { gen, .. } => gen,
            };
            self.ran_cursor_gen = gen;
            return Some(NextAnim::Cursor(cmd));
        }
        if let Some(gen) = self.pending_fade.take() {
            let after_cursor = self.ran_cursor_gen == gen;
            return Some(NextAnim::FadeOut { gen, after_cursor });
        }
        None
    }
}

struct AnimQueue {
    slots: Mutex<AnimSlots>,
    cv: Condvar,
}

static STATE: Mutex<OverlayStateMachine> = Mutex::new(OverlayStateMachine {
    generation: 0,
    active: false,
    cursor_pos: None,
    cursor_visible: false,
});
static ANIM_SEQ: AtomicU64 = AtomicU64::new(0);
static ANIM_QUEUE: OnceLock<AnimQueue> = OnceLock::new();

fn ensure_animator() -> &'static AnimQueue {
    ANIM_QUEUE.get_or_init(|| {
        let q = AnimQueue {
            slots: Mutex::new(AnimSlots::default()),
            cv: Condvar::new(),
        };
        std::thread::spawn(animator_loop);
        q
    })
}

fn clear_anim_queue() {
    if let Some(q) = ANIM_QUEUE.get() {
        let mut g = q.slots.lock().unwrap_or_else(|e| e.into_inner());
        g.clear();
    }
}

fn enqueue_cursor(cmd: CursorCmd) {
    // Skip spawning threads if headless test env disables overlays completely.
    if bg_input::parse_env_bool(std::env::var("AXLE_NO_OVERLAY_THREAD").ok().as_deref(), false) {
        return;
    }
    ANIM_SEQ.fetch_add(1, Ordering::SeqCst);
    let q = ensure_animator();
    let mut g = q.slots.lock().unwrap_or_else(|e| e.into_inner());
    g.push_cursor(cmd);
    q.cv.notify_one();
}

fn enqueue_fade(gen: u64) {
    // Skip spawning threads if headless test env disables overlays completely.
    if bg_input::parse_env_bool(std::env::var("AXLE_NO_OVERLAY_THREAD").ok().as_deref(), false) {
        return;
    }
    // Intentionally do NOT bump ANIM_SEQ or clear `slots.cursor`: any in-flight or queued
    // Move/Pulse for this generation must finish before fade-out starts.
    let q = ensure_animator();
    let mut g = q.slots.lock().unwrap_or_else(|e| e.into_inner());
    g.push_fade(gen);
    q.cv.notify_one();
}

fn animator_loop() {
    let q = ensure_animator();
    loop {
        let next = {
            let mut g = q.slots.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(item) = g.pop_next() {
                    break item;
                }
                g = q.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        match next {
            NextAnim::Cursor(CursorCmd::Move { pt, mode, gen }) => {
                let my_seq = ANIM_SEQ.load(Ordering::SeqCst);
                if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
                    continue;
                }
                let path = {
                    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if st.generation != gen {
                        continue;
                    }
                    st.move_to(pt, current_overlay_policy())
                };
                for (i, &(x, y)) in path.iter().enumerate() {
                    if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
                    {
                        break;
                    }
                    on_main(Box::new(move || unsafe {
                        update_cursor_on_main(gen, x, y, mode, None, 1.0);
                    }));
                    if i + 1 < path.len() {
                        std::thread::sleep(Duration::from_millis(12));
                    }
                }
            }
            NextAnim::Cursor(CursorCmd::Pulse { pt, mode, gen }) => {
                let my_seq = ANIM_SEQ.load(Ordering::SeqCst);
                if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
                    continue;
                }
                let path = {
                    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if st.generation != gen {
                        continue;
                    }
                    st.move_to(pt, current_overlay_policy())
                };
                // Quick glide to click point (if moved far), then expanding pulse ring.
                for (i, &(x, y)) in path.iter().enumerate() {
                    if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
                    {
                        break;
                    }
                    on_main(Box::new(move || unsafe {
                        update_cursor_on_main(gen, x, y, mode, None, 1.0);
                    }));
                    if i + 1 < path.len() {
                        std::thread::sleep(Duration::from_millis(8));
                    }
                }
                const FRAMES: usize = 8;
                for frame in 0..=FRAMES {
                    if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
                    {
                        break;
                    }
                    let t = frame as f64 / FRAMES as f64;
                    let pulse = if frame == FRAMES { None } else { Some(t) };
                    let (x, y) = pt;
                    on_main(Box::new(move || unsafe {
                        update_cursor_on_main(gen, x, y, mode, pulse, 1.0);
                    }));
                    if frame < FRAMES {
                        std::thread::sleep(Duration::from_millis(18));
                    }
                }
            }
            NextAnim::FadeOut { gen, after_cursor } => {
                // Only transition LIVE_GEN -> 0 now that any Move/Pulse for `gen` has completed.
                // If Esc (`LIVE_GEN == 0`) or a newer batch (`LIVE_GEN != gen`) already took over,
                // bail out without touching the newer overlay.
                if LIVE_GEN
                    .compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    continue;
                }
                FADE_GEN.store(gen, Ordering::SeqCst);
                let my_seq = ANIM_SEQ.load(Ordering::SeqCst);
                // Hold briefly (~140 ms after cursor pulse, ~220 ms otherwise) then fade ~100 ms
                // -> stays cleanly inside m4-checks.sh's 600 ms post-batch hide budget.
                let hold_ticks = if after_cursor { 7 } else { 11 };
                for _ in 0..hold_ticks {
                    if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                        || !should_apply_fade_frame(
                            gen,
                            LIVE_GEN.load(Ordering::SeqCst),
                            FADE_GEN.load(Ordering::SeqCst),
                        )
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                    || !should_apply_fade_frame(
                        gen,
                        LIVE_GEN.load(Ordering::SeqCst),
                        FADE_GEN.load(Ordering::SeqCst),
                    )
                {
                    continue;
                }
                // Smooth 5-step fade out (~100 ms), checking ownership on every step and on main thread.
                for step in (0..5).rev() {
                    if ANIM_SEQ.load(Ordering::SeqCst) != my_seq
                        || !should_apply_fade_frame(
                            gen,
                            LIVE_GEN.load(Ordering::SeqCst),
                            FADE_GEN.load(Ordering::SeqCst),
                        )
                    {
                        break;
                    }
                    let still_hide = STATE
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .should_hide_for(gen);
                    if !still_hide {
                        break;
                    }
                    let alpha = step as f64 / 5.0;
                    on_main(Box::new(move || unsafe {
                        if !should_apply_fade_frame(
                            gen,
                            LIVE_GEN.load(Ordering::SeqCst),
                            FADE_GEN.load(Ordering::SeqCst),
                        ) {
                            return;
                        }
                        let cur = CURSOR_PANEL.load(Ordering::SeqCst);
                        if !cur.is_null() {
                            let _: () = msg_send![cur, setAlphaValue: alpha];
                        }
                    }));
                    std::thread::sleep(Duration::from_millis(20));
                }
                let should_hide = {
                    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if st.should_hide_for(gen)
                        && should_apply_fade_frame(
                            gen,
                            LIVE_GEN.load(Ordering::SeqCst),
                            FADE_GEN.load(Ordering::SeqCst),
                        )
                    {
                        st.mark_hidden();
                        true
                    } else {
                        false
                    }
                };
                if should_hide {
                    on_main(Box::new(move || unsafe {
                        if should_apply_fade_frame(
                            gen,
                            LIVE_GEN.load(Ordering::SeqCst),
                            FADE_GEN.load(Ordering::SeqCst),
                        ) {
                            hide_all_on_main();
                            let _ =
                                FADE_GEN.compare_exchange(gen, 0, Ordering::SeqCst, Ordering::SeqCst);
                        }
                    }));
                }
            }
        }
    }
}

// ---------- public hooks wired into stop.rs / act.rs / input.rs ----------

/// Arm the Virtual Cursor overlay (if enabled) for a batch or script.
/// Waits briefly (≤ 300 ms) so `CURSOR_WINDOW_ID` is registered before any hit test runs.
pub fn begin_batch() {
    let policy = current_overlay_policy();
    OVERLAY_ENABLED_MAIN.store(policy.cursor_enabled, Ordering::Relaxed);
    let gen = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.begin(policy)
    };
    // Cancel any in-flight fade/move animation from an older batch BEFORE showing the cursor.
    ANIM_SEQ.fetch_add(1, Ordering::SeqCst);
    clear_anim_queue();
    FADE_GEN.store(0, Ordering::SeqCst);
    if !policy.cursor_enabled {
        LIVE_GEN.store(0, Ordering::SeqCst);
        on_main(Box::new(|| unsafe {
            hide_all_on_main();
        }));
        return;
    }
    LIVE_GEN.store(gen, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    on_main(Box::new(move || {
        unsafe {
            if should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
                // Pre-create the cursor panel so its windowNumber is registered in
                // CURSOR_WINDOW_ID before any `check_hit` / `window_owner_at` runs.
                let _ = ensure_cursor_panel_on_main();
            }
        }
        let _ = tx.send(());
    }));
    let _ = rx.recv_timeout(Duration::from_millis(300));
}

/// Update the Menu Bar header with live semantic step narration (`step_idx` is 0-based).
/// Respects `prefs::live_narration()`.
pub fn set_step_narration(step_idx: usize, total: usize, text: &str) {
    if prefs::live_narration() {
        let menubar_line = if total > 0 {
            let step_num = step_idx.saturating_add(1).min(total);
            let counter = format!("({step_num}/{total})");
            if text.contains(&counter) {
                text.to_string()
            } else {
                format!("{text} {counter}")
            }
        } else {
            text.to_string()
        };
        crate::menubar::set_step_narration(Some(&menubar_line));
    } else {
        crate::menubar::set_step_narration(None);
    }
}

/// Glide the Virtual Cursor smoothly to global top-left screen coordinate `(gx, gy)`.
pub fn move_to(gx: f64, gy: f64) {
    if !prefs::cursor_overlay() || !gx.is_finite() || !gy.is_finite() {
        return;
    }
    let (mode, gen) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active {
            return;
        }
        st.cursor_visible = true;
        (prefs::use_mode(), st.generation)
    };
    if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
        return;
    }
    OVERLAY_ENABLED_MAIN.store(true, Ordering::Relaxed);
    enqueue_cursor(CursorCmd::Move {
        pt: (gx, gy),
        mode,
        gen,
    });
}

/// Move the Virtual Cursor to `(gx, gy)` and play an expanding click pulse ring.
pub fn pulse_click(gx: f64, gy: f64) {
    if !prefs::cursor_overlay() || !gx.is_finite() || !gy.is_finite() {
        return;
    }
    let (mode, gen) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active {
            return;
        }
        st.cursor_visible = true;
        (prefs::use_mode(), st.generation)
    };
    if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
        return;
    }
    OVERLAY_ENABLED_MAIN.store(true, Ordering::Relaxed);
    enqueue_cursor(CursorCmd::Pulse {
        pt: (gx, gy),
        mode,
        gen,
    });
}

/// End the active batch/script and fade out the Virtual Cursor (`immediate = true` on Esc/stop).
pub fn end_batch(immediate: bool) {
    let (gen, had_visible) = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let vis = st.has_visible_overlay();
        let g = st.end();
        if immediate || !vis {
            st.mark_hidden();
        }
        (g, vis)
    };
    if immediate {
        LIVE_GEN.store(0, Ordering::SeqCst);
        FADE_GEN.store(0, Ordering::SeqCst);
        ANIM_SEQ.fetch_add(1, Ordering::SeqCst);
        clear_anim_queue();
        on_main(Box::new(|| unsafe {
            if LIVE_GEN.load(Ordering::SeqCst) == 0 {
                hide_all_on_main();
            }
        }));
    } else if !had_visible {
        LIVE_GEN.store(0, Ordering::SeqCst);
        FADE_GEN.store(0, Ordering::SeqCst);
        clear_anim_queue();
    } else {
        // Leave LIVE_GEN intact until the animator finishes any queued Move/Pulse for `gen`,
        // then transitions cleanly to FADE_GEN and fades out.
        enqueue_fade(gen);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_policy_respects_prefs_and_env_override() {
        assert_eq!(
            resolve_overlay_policy(true, None),
            OverlayPolicy { cursor_enabled: true }
        );
        assert_eq!(
            resolve_overlay_policy(false, None),
            OverlayPolicy {
                cursor_enabled: false,
            }
        );
        assert_eq!(
            resolve_overlay_policy(true, Some("0")),
            OverlayPolicy {
                cursor_enabled: false,
            }
        );
        assert_eq!(
            resolve_overlay_policy(true, Some("false")),
            OverlayPolicy {
                cursor_enabled: false,
            }
        );
        assert_eq!(
            resolve_overlay_policy(false, Some("1")),
            OverlayPolicy { cursor_enabled: true }
        );
        assert_eq!(
            resolve_overlay_policy(false, Some("garbage")),
            OverlayPolicy {
                cursor_enabled: false,
            }
        );
    }

    #[test]
    fn global_to_cocoa_origin_anchors_pointer_tip_across_displays() {
        // Primary display 1440×900: target (100, 200) -> Cocoa tip must sit at (100, 700).
        let (ox, oy) = global_to_cocoa_cursor_origin(100.0, 200.0, 900.0);
        assert!((ox + CURSOR_HOTSPOT_X - 100.0).abs() < 1e-6);
        assert!((oy + (CURSOR_H - CURSOR_HOTSPOT_Y) - 700.0).abs() < 1e-6);

        // Secondary display to the left & above (negative global coordinates: -500, -120).
        let (ox2, oy2) = global_to_cocoa_cursor_origin(-500.0, -120.0, 900.0);
        assert!((ox2 + CURSOR_HOTSPOT_X - (-500.0)).abs() < 1e-6);
        assert!((oy2 + (CURSOR_H - CURSOR_HOTSPOT_Y) - 1020.0).abs() < 1e-6);
    }

    #[test]
    fn clamp_point_to_displays_handles_multi_display_and_invalid_coords() {
        let ds = vec![
            Rect::new(0.0, 0.0, 1440.0, 900.0),
            Rect::new(1440.0, 0.0, 1920.0, 1080.0),
        ];
        assert_eq!(clamp_point_to_displays(500.0, 400.0, &ds), Some((500.0, 400.0)));
        assert_eq!(clamp_point_to_displays(2000.0, 600.0, &ds), Some((2000.0, 600.0)));
        // Out of bounds left clamps cleanly onto primary display edge.
        assert_eq!(clamp_point_to_displays(-50.0, 400.0, &ds), Some((0.0, 400.0)));
        // NaN / Inf rejected safely.
        assert_eq!(clamp_point_to_displays(f64::NAN, 100.0, &ds), None);
        assert_eq!(clamp_point_to_displays(100.0, f64::INFINITY, &ds), None);
    }

    #[test]
    fn cursor_glide_interpolates_smoothly_and_lands_exactly_on_target() {
        // First move (no prior pos) snaps immediately.
        assert_eq!(plan_cursor_glide(None, (300.0, 400.0), 10), vec![(300.0, 400.0)]);
        // Short hop (< 20pt) snaps immediately.
        assert_eq!(
            plan_cursor_glide(Some((300.0, 400.0)), (310.0, 405.0), 10),
            vec![(310.0, 405.0)]
        );
        // Long hop interpolates smoothly and ends strictly at target.
        let path = plan_cursor_glide(Some((100.0, 100.0)), (700.0, 500.0), 10);
        assert!(path.len() >= 4 && path.len() <= 10);
        assert_eq!(*path.last().unwrap(), (700.0, 500.0));
        // Every waypoint is finite and progresses toward target.
        for &(x, y) in &path {
            assert!(x.is_finite() && y.is_finite());
        }
        // Pulse ring expands monotonically and fades out cleanly.
        let (r0, a0) = pulse_ring_frame(0.0);
        let (r5, a5) = pulse_ring_frame(0.5);
        let (r1, a1) = pulse_ring_frame(1.0);
        assert!(r0 < r5 && r5 < r1);
        assert!(a0 > a5 && a5 > a1 && a1 <= 1e-6);
    }

    #[test]
    fn overlay_state_machine_prevents_stale_hide_race_and_respects_disabled_cursor() {
        let mut sm = OverlayStateMachine::default();
        let on = OverlayPolicy { cursor_enabled: true };
        let g1 = sm.begin(on);
        assert!(sm.active);
        let pts = sm.move_to((200.0, 300.0), on);
        assert_eq!(pts, vec![(200.0, 300.0)]);
        assert!(sm.cursor_visible);
        sm.end();
        assert!(sm.should_hide_for(g1));

        // A second batch starts before the delayed hide of g1 runs -> g1 must NOT hide g2!
        let g2 = sm.begin(on);
        assert_ne!(g1, g2);
        assert!(!sm.should_hide_for(g1));
        assert!(!sm.should_hide_for(g2));

        // Cursor disabled -> move_to produces no waypoints and clears cursor_visible.
        let cursor_off = OverlayPolicy {
            cursor_enabled: false,
        };
        assert!(sm.move_to((400.0, 500.0), cursor_off).is_empty());
        assert!(!sm.cursor_visible);

        sm.end();
        assert!(sm.should_hide_for(g2));
        sm.mark_hidden();
        assert!(!sm.cursor_visible && sm.cursor_pos.is_none());
    }

    #[test]
    fn coregraphics_cursor_sprites_render_non_empty_pixels_for_both_modes_and_pulse() {
        let cur_idle = render_cursor_rgba(UseMode::Background, None);
        let cur_pulse = render_cursor_rgba(UseMode::Front, Some(0.35));
        assert_eq!(cur_idle.len(), CURSOR_PX_W * CURSOR_PX_H * 4);
        assert_eq!(cur_pulse.len(), CURSOR_PX_W * CURSOR_PX_H * 4);
        let alpha_sum = |b: &[u8]| -> u64 { b.iter().skip(3).step_by(4).map(|&a| a as u64).sum() };
        assert!(
            alpha_sum(&cur_idle) > 100_000,
            "cursor sprite should draw visible vector pointer + Axle badge"
        );
        assert!(
            alpha_sum(&cur_pulse) > alpha_sum(&cur_idle),
            "pulse frame should add expanding ring pixels"
        );
    }

    #[test]
    fn generation_guards_block_stale_cursor_and_fade_frames_on_stop_and_new_batch() {
        // Active batch 1: live frames for gen 1 apply; fade frames do not.
        assert!(should_apply_live_frame(1, 1));
        assert!(!should_apply_live_frame(0, 0));
        assert!(!should_apply_fade_frame(1, 1, 0));

        // Batch 1 finishes normally -> LIVE_GEN = 0, FADE_GEN = 1:
        // stale cursor frames for gen 1 are blocked; fade frames for gen 1 apply.
        assert!(!should_apply_live_frame(1, 0));
        assert!(should_apply_fade_frame(1, 0, 1));

        // Batch 2 begins mid-fade of batch 1 -> LIVE_GEN = 2, FADE_GEN = 0:
        // stale fade/hide closures for gen 1 MUST be blocked so batch 2 stays at alpha=1.0!
        assert!(!should_apply_fade_frame(1, 2, 0));
        assert!(!should_apply_fade_frame(1, 2, 1));
        assert!(!should_apply_live_frame(1, 2));
        assert!(should_apply_live_frame(2, 2));

        // Immediate stop (`end_batch(true)` / Esc) -> LIVE_GEN = 0, FADE_GEN = 0:
        // ANY queued cursor `update_cursor_on_main` or fade closure for gen 2 MUST bail out so
        // the Virtual Cursor can never re-appear after `hide_all_on_main()`.
        assert!(!should_apply_live_frame(2, 0));
        assert!(!should_apply_fade_frame(2, 0, 0));

        // Disabled overlay policy (`AXLE_OVERLAY=0`) tracks `has_visible_overlay() == false` so
        // `end_batch(false)` skips FadeOut animation cleanly.
        let mut sm = OverlayStateMachine::default();
        let all_off = OverlayPolicy {
            cursor_enabled: false,
        };
        let g = sm.begin(all_off);
        assert_ne!(g, 0);
        assert!(!sm.has_visible_overlay());
    }

    #[test]
    fn fast_batch_fade_never_clobbers_queued_pulse_and_clear_cancels_both() {
        let mut slots = AnimSlots::default();
        let pulse = CursorCmd::Pulse {
            pt: (500.0, 400.0),
            mode: UseMode::Background,
            gen: 7,
        };
        slots.push_cursor(pulse.clone());
        // Batch ends immediately before animator has popped Pulse -> FadeOut queues behind Pulse.
        slots.push_fade(7);
        assert_eq!(slots.pop_next(), Some(NextAnim::Cursor(pulse)));
        assert_eq!(
            slots.pop_next(),
            Some(NextAnim::FadeOut {
                gen: 7,
                after_cursor: true
            })
        );
        assert_eq!(slots.pop_next(), None);

        // Batch with no cursor move/pulse gets after_cursor = false.
        slots.push_fade(8);
        assert_eq!(
            slots.pop_next(),
            Some(NextAnim::FadeOut {
                gen: 8,
                after_cursor: false
            })
        );

        // Immediate stop / new batch clears both cursor and pending fade.
        slots.push_cursor(CursorCmd::Move {
            pt: (100.0, 200.0),
            mode: UseMode::Front,
            gen: 9,
        });
        slots.push_fade(9);
        slots.clear();
        assert_eq!(slots.pop_next(), None);
    }

    #[test]
    fn sharing_type_defaults_to_none_and_only_enables_recording_on_opt_in() {
        assert_eq!(overlay_sharing_type(None), NS_WINDOW_SHARING_NONE);
        assert_eq!(overlay_sharing_type(Some("0")), NS_WINDOW_SHARING_NONE);
        assert_eq!(overlay_sharing_type(Some("false")), NS_WINDOW_SHARING_NONE);
        assert_eq!(overlay_sharing_type(Some("1")), NS_WINDOW_SHARING_READ_ONLY);
        assert_eq!(overlay_sharing_type(Some("true")), NS_WINDOW_SHARING_READ_ONLY);
    }

    #[test]
    fn format_step_narration_covers_all_ops() {
        assert_eq!(
            format_step_narration("press", Some("Save"), 0, 4),
            "Pressing \"Save\" (1/4)"
        );
        assert_eq!(
            format_step_narration("click", Some("Save"), 1, 4),
            "Clicking \"Save\" (2/4)"
        );
        assert_eq!(
            format_step_narration("type", Some("Email"), 2, 4),
            "Typing into \"Email\" (3/4)"
        );
        assert_eq!(
            format_step_narration("type", None, 2, 4),
            "Typing into focused field (3/4)"
        );
        assert_eq!(
            format_step_narration("paste", Some("Notes"), 0, 2),
            "Pasting into \"Notes\" (1/2)"
        );
        assert_eq!(
            format_step_narration("set_value", Some("Volume"), 0, 1),
            "Setting \"Volume\" (1/1)"
        );
        assert_eq!(
            format_step_narration("select_text", Some("Body"), 0, 1),
            "Selecting text in \"Body\" (1/1)"
        );
        assert_eq!(
            format_step_narration("drag", Some("Layer 1"), 1, 3),
            "Dragging \"Layer 1\" (2/3)"
        );
        assert_eq!(
            format_step_narration("scroll", Some("down"), 0, 2),
            "Scrolling down (1/2)"
        );
        assert_eq!(
            format_step_narration("key", Some("cmd+s"), 1, 2),
            "Pressing key cmd+s (2/2)"
        );
        assert_eq!(
            format_step_narration("menu", Some("File > Export"), 0, 1),
            "Choosing menu \"File > Export\" (1/1)"
        );
        assert_eq!(
            format_step_narration("wait_for", Some("Ready"), 2, 3),
            "Waiting for \"Ready\" (3/3)"
        );
        assert_eq!(
            format_step_narration("wait_for_change", Some("Build done"), 0, 1),
            "Watching for \"Build done\" (1/1)"
        );
        assert_eq!(
            format_step_narration("wait", Some("500 ms"), 0, 1),
            "Waiting 500 ms (1/1)"
        );
        assert_eq!(
            format_step_narration("read", Some("Output"), 0, 1),
            "Reading \"Output\" (1/1)"
        );
        assert_eq!(format_step_narration("raise", None, 0, 1), "Raising window (1/1)");
        assert_eq!(
            format_step_narration("focus", Some("Search"), 0, 0),
            "Focusing \"Search\""
        );
    }

    #[test]
    fn narrate_step_never_leaks_typed_pasted_values_passwords_or_single_keys() {
        use axle_core::Fingerprint;
        use axle_proto::{Button, Caret, Query, TextTarget};

        let canary = "S3cr3tP@ssw0rd!";
        let field = Target::Query(Query {
            text: Some("Username".into()),
            role: Some("textfield".into()),
            ..Default::default()
        });
        let secure_idx = Target::Index {
            index: 5,
            fingerprint: Fingerprint {
                role: "AXSecureTextField".into(),
                subrole: None,
                label: Some("Master Password".into()),
                frame: None,
                ancestry: vec![],
                context: None,
            },
        };

        let steps = [
            Step::Type {
                text: canary.into(),
                target: Some(field.clone()),
            },
            Step::Type {
                text: canary.into(),
                target: None,
            },
            Step::Type {
                text: canary.into(),
                target: Some(secure_idx.clone()),
            },
            Step::Paste {
                text: canary.into(),
                target: Some(field.clone()),
            },
            Step::SetValue {
                target: field.clone(),
                value: canary.into(),
            },
            Step::SelectText {
                target: field.clone(),
                text: canary.into(),
                occurrence: None,
                caret: Caret::Select,
            },
            Step::Key {
                chord: "x".into(),
                repeat: 1,
                front: false,
            },
        ];
        for s in &steps {
            let text = narrate_step(s);
            assert!(
                !text.contains(canary),
                "secret canary leaked into narration: {text}"
            );
            assert!(
                !text.contains("Master Password"),
                "secure field label leaked: {text}"
            );
        }
        assert_eq!(narrate_step(&steps[0]), "Typing into \"Username\"");
        assert_eq!(narrate_step(&steps[1]), "Typing into focused field");
        assert_eq!(narrate_step(&steps[2]), "Typing into \"protected field\"");
        assert_eq!(narrate_step(&steps[3]), "Pasting into \"Username\"");
        assert_eq!(narrate_step(&steps[4]), "Setting \"Username\"");
        assert_eq!(narrate_step(&steps[5]), "Selecting text in \"Username\"");
        assert_eq!(narrate_step(&steps[6]), "Pressing key");

        // Non-secret shortcut & menu & click steps retain helpful labels.
        assert_eq!(
            narrate_step(&Step::Key {
                chord: "cmd+s".into(),
                repeat: 1,
                front: false
            }),
            "Pressing key cmd+s"
        );
        assert_eq!(
            narrate_step(&Step::Menu {
                path: vec!["File".into(), "Save".into()]
            }),
            "Choosing menu \"File > Save\""
        );
        assert_eq!(
            narrate_step(&Step::Click {
                target: Target::Text(TextTarget {
                    text: "Publish".into(),
                    ..Default::default()
                }),
                button: Button::Left,
                count: 1,
                modifiers: vec![],
                hold_ms: 0,
            }),
            "Clicking \"Publish\""
        );

        // WaitForChange MUST use log_safe_description() — never leaking raw watched text strings.
        let watch_canary = "TopSecretWatchNeedle99";
        let appear = Step::WaitForChange {
            watch: axle_proto::WatchKind::TextAppear {
                text: watch_canary.into(),
            },
            timeout_ms: Some(10_000),
        };
        let disappear = Step::WaitForChange {
            watch: axle_proto::WatchKind::TextDisappear {
                text: watch_canary.into(),
            },
            timeout_ms: Some(10_000),
        };
        let idle = Step::WaitForChange {
            watch: axle_proto::WatchKind::PixelsIdle { quiet_ms: 600 },
            timeout_ms: None,
        };
        let changed = Step::WaitForChange {
            watch: axle_proto::WatchKind::PixelsChanged { min_area_ratio: 0.05 },
            timeout_ms: None,
        };
        let ax_chg = Step::WaitForChange {
            watch: axle_proto::WatchKind::AxChanged,
            timeout_ms: None,
        };
        for s in [&appear, &disappear] {
            let text = narrate_step(s);
            assert!(
                !text.contains(watch_canary),
                "raw watched text leaked into narration: {text}"
            );
        }
        assert_eq!(
            narrate_step(&appear),
            format!(
                "Watching for \"text_appear({} chars)\"",
                watch_canary.chars().count()
            )
        );
        assert_eq!(
            narrate_step(&disappear),
            format!(
                "Watching for \"text_disappear({} chars)\"",
                watch_canary.chars().count()
            )
        );
        assert_eq!(narrate_step(&idle), "Watching for \"pixels_idle(600ms)\"");
        assert_eq!(narrate_step(&changed), "Watching for \"pixels_changed(0.0500)\"");
        assert_eq!(narrate_step(&ax_chg), "Watching for \"ax_changed\"");
    }

    #[test]
    fn display_bounds_cache_honors_500ms_ttl_and_refreshes_after_expiry() {
        let mut cache = DisplayBoundsCache::new();
        let mut fetches = 0usize;
        let t0 = Instant::now();
        let d1 = vec![Rect::new(0.0, 0.0, 1440.0, 900.0)];
        let d2 = vec![Rect::new(0.0, 0.0, 1728.0, 1117.0)];

        let r0 = cache.get_or_refresh(t0, DISPLAY_CACHE_TTL, || {
            fetches += 1;
            d1.clone()
        });
        assert_eq!(r0, d1);
        assert_eq!(fetches, 1);

        // Within 500 ms TTL -> returns cached bounds without calling fetch.
        let r1 = cache.get_or_refresh(t0 + Duration::from_millis(250), DISPLAY_CACHE_TTL, || {
            fetches += 1;
            d2.clone()
        });
        assert_eq!(r1, d1);
        assert_eq!(fetches, 1);

        // At/after 500 ms TTL -> refreshes from fetch.
        let r2 = cache.get_or_refresh(t0 + Duration::from_millis(500), DISPLAY_CACHE_TTL, || {
            fetches += 1;
            d2.clone()
        });
        assert_eq!(r2, d2);
        assert_eq!(fetches, 2);

        // Clear forces immediate refresh.
        cache.clear();
        let _ = cache.get_or_refresh(t0 + Duration::from_millis(510), DISPLAY_CACHE_TTL, || {
            fetches += 1;
            d1.clone()
        });
        assert_eq!(fetches, 3);
    }
}
