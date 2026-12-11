#![allow(dead_code)]
//! Original Axle Virtual Cursor & Activity Indicator overlay (decision 0007).
//!
//! Two coordinated, non-intrusive AppKit panels built exclusively on public AppKit and
//! CoreGraphics APIs (zero private frameworks):
//!
//! 1. **Activity Pill** (unified with `stop.rs`'s Esc kill-switch banner so there is never
//!    a duplicate banner): floating graphite/steel capsule at top-center of the active
//!    display showing `"Axle · <App> · Background/Front · Esc to stop"` with a mode-colored
//!    status dot (steel-blue `#4fb3ff` in Background Use, warm amber `#ff9f1c` in Front Use).
//! 2. **Virtual Cursor** (respects `prefs::cursor_overlay()` and `AXLE_OVERLAY=0`): crisp
//!    vector pointer using Axle's original 7-vertex cursor polygon (`tools/make-icon.py`) +
//!    compact `"Axle"` tag that glides smoothly on an async non-blocking animator to target
//!    coordinates (`click`, `drag`, `scroll`, `press`, `type`) with an expanding click pulse
//!    ring and smooth fade-out when a batch finishes.
//!
//! Critical safety invariants enforced on EVERY overlay window:
//! - `ignoresMouseEvents = true` (100% click-through; never intercepts user or synthetic input).
//! - `sharingType = NSWindowSharingNone (0)` (excluded from ScreenCaptureKit, Vision OCR, and
//!   screen recordings).
//! - Non-activating borderless `AxleOverlayPanel` subclass (`canBecomeKeyWindow = false`,
//!   `canBecomeMainWindow = false`, `constrainFrameRect:toScreen:` unclamped so the cursor can
//!   reach screen edges).
//! - Both window IDs (`PILL_WINDOW_ID`, `CURSOR_WINDOW_ID`) are registered immediately on
//!   creation and exposed via [`overlay_window_ids`] so `apps::window_owner_at` looks straight
//!   through them while NEVER skipping Axle's level-8 grant prompt (`prompt.rs`).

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
use crate::ui::{ns, on_main, P, R, S};
use crate::{bg_input, prefs};

// ---------- geometry & visual palette (original Axle steel/ice + warm amber) ----------

/// Activity pill dimensions (points).
const PILL_W: f64 = 520.0;
const PILL_H: f64 = 38.0;
const PILL_PX_W: usize = 1040; // @2x Retina
const PILL_PX_H: usize = 76;

/// Low-res backing buffer for the soft inner screen-edge glow (GPU bilinearly upscaled to screen).
const GLOW_PX_W: usize = 640;
const GLOW_PX_H: usize = 360;
const TAG_GLOW_IMG: isize = 301;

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

const TAG_PILL_BG: isize = 101;
const TAG_PILL_LABEL: isize = 102;
const TAG_CURSOR_IMG: isize = 201;
const TAG_CURSOR_TAG_LABEL: isize = 202;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
    fn CGColorSpaceRelease(space: *const c_void);
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGBitmapContextCreateImage(ctx: *mut c_void) -> *const c_void;
    fn CGContextRelease(ctx: *mut c_void);
    fn CGImageRelease(img: *const c_void);
    fn CGContextSetAllowsAntialiasing(ctx: *mut c_void, allow: bool);
    fn CGContextSetShouldAntialias(ctx: *mut c_void, should: bool);
    fn CGContextSetRGBFillColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    fn CGContextSetRGBStrokeColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    fn CGContextSetLineWidth(ctx: *mut c_void, w: f64);
    fn CGContextSetLineJoin(ctx: *mut c_void, join: i32);
    fn CGContextBeginPath(ctx: *mut c_void);
    fn CGContextMoveToPoint(ctx: *mut c_void, x: f64, y: f64);
    fn CGContextAddLineToPoint(ctx: *mut c_void, x: f64, y: f64);
    fn CGContextAddArcToPoint(ctx: *mut c_void, x1: f64, y1: f64, x2: f64, y2: f64, r: f64);
    fn CGContextClosePath(ctx: *mut c_void);
    fn CGContextAddArc(
        ctx: *mut c_void,
        x: f64,
        y: f64,
        radius: f64,
        start: f64,
        end: f64,
        clockwise: i32,
    );
    fn CGContextFillPath(ctx: *mut c_void);
    fn CGContextStrokePath(ctx: *mut c_void);
}

const BITMAP_INFO_RGBA: u32 = 1;
const CG_LINE_JOIN_ROUND: i32 = 1;

// ---------- pure math, state machine, formatting & coordinate helpers (unit-tested) ----------

/// Effective overlay policy resolved from `prefs.json` + `AXLE_OVERLAY` env override.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OverlayPolicy {
    /// Whether the Virtual Cursor & click pulse ring are enabled.
    pub cursor_enabled: bool,
    /// Whether the Activity Pill (Esc kill-switch banner) is enabled.
    /// Remains on even if the user hides the Virtual Cursor, unless `AXLE_OVERLAY=0` explicitly
    /// disables all overlay windows (e.g. headless benchmarks).
    pub pill_enabled: bool,
}

pub fn resolve_overlay_policy(
    pref_cursor_overlay: bool,
    env_axle_overlay: Option<&str>,
) -> OverlayPolicy {
    match env_axle_overlay.and_then(axle_core::prefs::parse_toggle) {
        Some(false) => OverlayPolicy {
            cursor_enabled: false,
            pill_enabled: false,
        },
        Some(true) => OverlayPolicy {
            cursor_enabled: true,
            pill_enabled: true,
        },
        None => OverlayPolicy {
            cursor_enabled: pref_cursor_overlay,
            pill_enabled: true,
        },
    }
}

pub fn current_overlay_policy() -> OverlayPolicy {
    let env_val = std::env::var("AXLE_OVERLAY").ok();
    resolve_overlay_policy(prefs::get().cursor_overlay, env_val.as_deref())
}

/// Whether a main-thread draw/show closure for `gen` is still live (guards against stale
/// `update_cursor_on_main` / `show_pill_on_main` closures queued right before `end_batch(true)`
/// or a newer batch).
pub(crate) fn should_apply_live_frame(gen: u64, live_gen: u64) -> bool {
    gen != 0 && live_gen == gen
}

/// Whether a main-thread fade/hide closure for `gen` still owns the fade-out (guards against
/// stale `FadeOut` alpha/hide closures dimming or hiding a newly started batch).
pub(crate) fn should_apply_fade_frame(gen: u64, live_gen: u64, fade_gen: u64) -> bool {
    gen != 0 && live_gen == 0 && fade_gen == gen
}

/// Resolve RGBA color `(r, g, b, a)` for the Screen Edge Glow border based on mode & pause state.
pub fn glow_border_rgba(mode: UseMode, paused: bool) -> (f64, f64, f64, f64) {
    if paused {
        (0.98, 0.45, 0.09, 0.92) // warm orange while paused
    } else {
        match mode {
            UseMode::Background => (0.22, 0.74, 0.97, 0.90), // gentle sky-blue in background mode
            UseMode::Front => (0.96, 0.62, 0.04, 0.92),      // crisp amber in front mode
        }
    }
}

/// Smooth flash-in (`0..220 ms`) followed by a breathing pulse in `[0.48, 0.92]` over a 1200 ms cycle.
pub fn glow_pulse_alpha(elapsed_ms: u64) -> f64 {
    const FLASH_MS: u64 = 220;
    const PERIOD_MS: f64 = 1200.0;
    const MIN_ALPHA: f64 = 0.48;
    const MAX_ALPHA: f64 = 0.92;
    if elapsed_ms < FLASH_MS {
        let t = elapsed_ms as f64 / FLASH_MS as f64;
        return 1.0 - 0.12 * t;
    }
    let phase = (((elapsed_ms - FLASH_MS) as f64) % PERIOD_MS) / PERIOD_MS * std::f64::consts::TAU;
    let wave = 0.5 + 0.5 * phase.cos(); // starts high right after flash-in, breathes smoothly
    MIN_ALPHA + (MAX_ALPHA - MIN_ALPHA) * wave
}

/// Render a soft inner edge-glow vignette (`GLOW_PX_W × GLOW_PX_H` RGBA) with a crisp outer rim
/// and quadratic inner falloff so the user immediately notices Axle is in control.
pub(crate) fn render_screen_glow_rgba(mode: UseMode, paused: bool) -> Vec<u8> {
    let (r, g, b, _) = glow_border_rgba(mode, paused);
    let mut buf = vec![0u8; GLOW_PX_W * GLOW_PX_H * 4];
    let rim_x = 2.0f64;
    let rim_y = 2.0f64;
    let glow_x = 22.0f64; // ~88pt on 2560px width -> ~35pt visible glow band
    let glow_y = 14.0f64;
    for y in 0..GLOW_PX_H {
        let dy = y.min(GLOW_PX_H - 1 - y) as f64;
        let fy = if dy < rim_y {
            1.0
        } else if dy < glow_y {
            let t = 1.0 - (dy - rim_y) / (glow_y - rim_y);
            t * t * 0.46
        } else {
            0.0
        };
        for x in 0..GLOW_PX_W {
            let dx = x.min(GLOW_PX_W - 1 - x) as f64;
            let fx = if dx < rim_x {
                1.0
            } else if dx < glow_x {
                let t = 1.0 - (dx - rim_x) / (glow_x - rim_x);
                t * t * 0.46
            } else {
                0.0
            };
            let a = fx.max(fy);
            if a > 0.002 {
                let idx = (y * GLOW_PX_W + x) * 4;
                // Premultiplied RGBA for CoreGraphics / NSImage compositing.
                buf[idx] = (r * a * 255.0).round().clamp(0.0, 255.0) as u8;
                buf[idx + 1] = (g * a * 255.0).round().clamp(0.0, 255.0) as u8;
                buf[idx + 2] = (b * a * 255.0).round().clamp(0.0, 255.0) as u8;
                buf[idx + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    buf
}

/// Format the unified Activity Pill label.
pub fn format_pill_text(app_name: &str, mode: UseMode, esc_available: bool, is_script: bool) -> String {
    let name = axle_core::serialize::clip(app_name, 32);
    let prefix = if is_script { "Axle Script" } else { "Axle" };
    let stop_hint = if esc_available {
        "Esc to stop"
    } else {
        "`axle stop` to stop"
    };
    format!("{prefix} · {name} · {} · {stop_hint}", mode.short_label())
}

/// Format the Activity Pill label when paused ("Take Over" mode).
pub fn format_paused_pill_text(app_name: &str, esc_available: bool, is_script: bool) -> String {
    let name = axle_core::serialize::clip(app_name, 28);
    let prefix = if is_script { "Axle Script" } else { "Axle" };
    let stop_hint = if esc_available {
        "Esc to stop"
    } else {
        "`axle stop` to stop"
    };
    format!("{prefix} · PAUSED on {name} · Resume in Menu Bar · {stop_hint}")
}

/// Format the Activity Pill label with live semantic step narration (`step_idx` is 0-based).
pub fn format_narrated_pill_text(
    app_name: &str,
    step_text: &str,
    step_idx: usize,
    total: usize,
    esc_available: bool,
    is_script: bool,
) -> String {
    let name = axle_core::serialize::clip(app_name, 24);
    let action = axle_core::serialize::clip(step_text, 44);
    let prefix = if is_script { "Axle Script" } else { "Axle" };
    let stop_hint = if esc_available {
        "Esc to stop"
    } else {
        "`axle stop` to stop"
    };
    if total > 0 {
        let step_num = step_idx.saturating_add(1).min(total);
        let counter = format!("({step_num}/{total})");
        if action.contains(&counter) {
            format!("{prefix} · {action} in {name} · {stop_hint}")
        } else {
            format!("{prefix} · {action} in {name} {counter} · {stop_hint}")
        }
    } else {
        format!("{prefix} · {action} in {name} · {stop_hint}")
    }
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
#[derive(Clone, Debug, PartialEq)]
pub struct OverlayStateMachine {
    pub generation: u64,
    pub active: bool,
    pub is_script: bool,
    pub esc_available: bool,
    pub paused: bool,
    pub app_name: String,
    pub mode: UseMode,
    pub step_idx: usize,
    pub step_total: usize,
    pub step_text: Option<String>,
    pub cursor_pos: Option<(f64, f64)>,
    pub cursor_visible: bool,
    pub pill_visible: bool,
}

impl Default for OverlayStateMachine {
    fn default() -> Self {
        Self {
            generation: 0,
            active: false,
            is_script: false,
            esc_available: true,
            paused: false,
            app_name: String::new(),
            mode: UseMode::Background,
            step_idx: 0,
            step_total: 0,
            step_text: None,
            cursor_pos: None,
            cursor_visible: false,
            pill_visible: false,
        }
    }
}

impl OverlayStateMachine {
    pub fn begin(
        &mut self,
        app_name: &str,
        mode: UseMode,
        is_script: bool,
        policy: OverlayPolicy,
    ) -> u64 {
        self.generation = match self.generation.wrapping_add(1) {
            0 => 1,
            g => g,
        };
        self.active = true;
        self.is_script = is_script;
        self.paused = false;
        self.app_name = app_name.to_string();
        self.mode = mode;
        self.step_idx = 0;
        self.step_total = 0;
        self.step_text = None;
        self.pill_visible = policy.pill_enabled;
        if !policy.cursor_enabled {
            self.cursor_visible = false;
            self.cursor_pos = None;
        }
        self.generation
    }

    pub fn current_pill_text(&self, live_narration: bool) -> String {
        if self.paused {
            format_paused_pill_text(&self.app_name, self.esc_available, self.is_script)
        } else if live_narration {
            if let Some(txt) = &self.step_text {
                format_narrated_pill_text(
                    &self.app_name,
                    txt,
                    self.step_idx,
                    self.step_total,
                    self.esc_available,
                    self.is_script,
                )
            } else {
                format_pill_text(&self.app_name, self.mode, self.esc_available, self.is_script)
            }
        } else {
            format_pill_text(&self.app_name, self.mode, self.esc_available, self.is_script)
        }
    }

    pub fn has_visible_overlay(&self) -> bool {
        self.pill_visible || self.cursor_visible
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
        self.paused = false;
        self.step_text = None;
        self.step_idx = 0;
        self.step_total = 0;
        self.generation
    }

    /// True if a delayed hide for `gen` should hide the overlays now (no newer batch began).
    pub fn should_hide_for(&self, gen: u64) -> bool {
        !self.active && self.generation == gen
    }

    pub fn mark_hidden(&mut self) {
        self.pill_visible = false;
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

/// Render the Activity Pill capsule background (`@2x` 960×60 px RGBA): dark steel-graphite
/// rounded pill, subtle ice rim, and mode-colored indicator dot on the left (or warm amber
/// paused styling with a pause bars glyph when `paused == true`).
pub(crate) fn render_pill_bg_rgba_styled(mode: UseMode, paused: bool) -> Vec<u8> {
    let mut buf = vec![0u8; PILL_PX_W * PILL_PX_H * 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            PILL_PX_W,
            PILL_PX_H,
            8,
            PILL_PX_W * 4,
            space,
            BITMAP_INFO_RGBA,
        );
        if !ctx.is_null() {
            CGContextSetAllowsAntialiasing(ctx, true);
            CGContextSetShouldAntialias(ctx, true);
            let w = PILL_PX_W as f64;
            let h = PILL_PX_H as f64;
            let pad = 2.0;
            let r = (h - pad * 2.0) * 0.5;

            if paused {
                // Warm amber-charcoal body (#2d1e0a @ 0.94) so PAUSED reads unmistakably at a glance.
                CGContextSetRGBFillColor(ctx, 0.176, 0.118, 0.039, 0.94);
                add_rounded_rect(ctx, pad, pad, w - pad * 2.0, h - pad * 2.0, r);
                CGContextFillPath(ctx);

                // Bright amber border (#ffb01f)
                let (ar, ag, ab) = (1.000, 0.690, 0.122);
                CGContextSetRGBStrokeColor(ctx, ar, ag, ab, 0.88);
                CGContextSetLineWidth(ctx, 2.5);
                add_rounded_rect(
                    ctx,
                    pad + 1.25,
                    pad + 1.25,
                    w - (pad + 1.25) * 2.0,
                    h - (pad + 1.25) * 2.0,
                    r - 1.25,
                );
                CGContextStrokePath(ctx);

                // Pause glyph (two vertical amber bars inside a soft amber glow circle)
                let (dx, dy) = (30.0, h * 0.5);
                CGContextSetRGBFillColor(ctx, ar, ag, ab, 0.24);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 13.0, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);

                CGContextSetRGBFillColor(ctx, ar, ag, ab, 1.0);
                add_rounded_rect(ctx, dx - 6.0, dy - 7.5, 4.2, 15.0, 1.5);
                CGContextFillPath(ctx);
                add_rounded_rect(ctx, dx + 1.8, dy - 7.5, 4.2, 15.0, 1.5);
                CGContextFillPath(ctx);
            } else {
                // Deep tinted charcoal body so the top-center strip stands out cleanly in Dark/Light mode
                let (ar, ag, ab) = mode_accent_rgb(mode);
                CGContextSetRGBFillColor(
                    ctx,
                    0.055 + ar * 0.07,
                    0.075 + ag * 0.07,
                    0.115 + ab * 0.07,
                    0.94,
                );
                add_rounded_rect(ctx, pad, pad, w - pad * 2.0, h - pad * 2.0, r);
                CGContextFillPath(ctx);

                // Vivid mode-colored border rim
                CGContextSetRGBStrokeColor(ctx, ar, ag, ab, 0.95);
                CGContextSetLineWidth(ctx, 4.0);
                add_rounded_rect(
                    ctx,
                    pad + 2.0,
                    pad + 2.0,
                    w - (pad + 2.0) * 2.0,
                    h - (pad + 2.0) * 2.0,
                    r - 2.0,
                );
                CGContextStrokePath(ctx);

                // Mode indicator dot on the left (soft outer glow + solid core)
                let (dx, dy) = (36.0, h * 0.5);
                CGContextSetRGBFillColor(ctx, ar, ag, ab, 0.38);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 15.0, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);

                CGContextSetRGBFillColor(ctx, ar, ag, ab, 1.0);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, dx, dy, 7.0, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);
            }

            CGContextRelease(ctx);
        }
        if !space.is_null() {
            CGColorSpaceRelease(space);
        }
    }
    buf
}

/// Render the Activity Pill capsule background (`@2x` RGBA) for normal active mode.
pub(crate) fn render_pill_bg_rgba(mode: UseMode) -> Vec<u8> {
    render_pill_bg_rgba_styled(mode, false)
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
    let img: *mut AnyObject = msg_send![img, initWithCGImage: cg_img, size: S { w: pt_w, h: pt_h }];
    CGImageRelease(cg_img);
    img
}

// ---------- custom non-activating unclamped NSPanel subclass ----------

unsafe extern "C-unwind" fn panel_constrain_frame(
    _this: *mut AnyObject,
    _sel: Sel,
    frame: R,
    _screen: *mut AnyObject,
) -> R {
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
                            as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, R, *mut AnyObject) -> R,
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

unsafe fn configure_overlay_panel(rect: R) -> *mut AnyObject {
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

// ---------- main-thread panels & window ID registry ----------

static PILL_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CURSOR_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static GLOW_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static HALO_PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// Cached static `@2x` `NSImage` sprites (main thread only; released in `teardown_on_main`).
static PILL_IMG_BG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static PILL_IMG_FRONT: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static PILL_IMG_PAUSED: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static GLOW_IMG_BG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static GLOW_IMG_FRONT: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static GLOW_IMG_PAUSED: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CURSOR_IMG_BG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static CURSOR_IMG_FRONT: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static LAST_CURSOR_IMG: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static PILL_WINDOW_ID: AtomicU32 = AtomicU32::new(0);
static CURSOR_WINDOW_ID: AtomicU32 = AtomicU32::new(0);
static GLOW_WINDOW_ID: AtomicU32 = AtomicU32::new(0);
static HALO_WINDOW_ID: AtomicU32 = AtomicU32::new(0);
static OVERLAY_ENABLED_MAIN: AtomicBool = AtomicBool::new(true);
static GLOW_ENABLED_MAIN: AtomicBool = AtomicBool::new(true);
/// Generation currently permitted to show/update live overlay panels (0 when inactive/stopped).
static LIVE_GEN: AtomicU64 = AtomicU64::new(0);
/// Generation currently permitted to animate fade-out / final hide (0 when live or stopped).
static FADE_GEN: AtomicU64 = AtomicU64::new(0);

unsafe fn cached_pill_image_on_main(mode: UseMode, paused: bool) -> *mut AnyObject {
    let slot = if paused {
        &PILL_IMG_PAUSED
    } else {
        match mode {
            UseMode::Background => &PILL_IMG_BG,
            UseMode::Front => &PILL_IMG_FRONT,
        }
    };
    let existing = slot.load(Ordering::Relaxed);
    if !existing.is_null() {
        return existing;
    }
    let rgba = if paused {
        render_pill_bg_rgba_styled(mode, true)
    } else {
        render_pill_bg_rgba(mode)
    };
    let img = rgba_to_nsimage(rgba, PILL_PX_W, PILL_PX_H, PILL_W, PILL_H);
    if !img.is_null() {
        slot.store(img, Ordering::Relaxed);
    }
    img
}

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

/// All currently allocated Axle click-through overlay window IDs
/// (Activity Pill + Virtual Cursor + Screen Edge Glow + Target Window Halo).
///
/// Passed to `apps::window_owner_at` so Axle's hit tests and occlusion checks look straight
/// through all overlay panels while NEVER skipping Axle's level-8 Grant Prompt (`prompt.rs`).
pub fn overlay_window_ids() -> [u32; 4] {
    [
        PILL_WINDOW_ID.load(Ordering::SeqCst),
        CURSOR_WINDOW_ID.load(Ordering::SeqCst),
        GLOW_WINDOW_ID.load(Ordering::SeqCst),
        HALO_WINDOW_ID.load(Ordering::SeqCst),
    ]
}

unsafe fn cached_glow_image_on_main(mode: UseMode, paused: bool) -> *mut AnyObject {
    let slot = if paused {
        &GLOW_IMG_PAUSED
    } else {
        match mode {
            UseMode::Background => &GLOW_IMG_BG,
            UseMode::Front => &GLOW_IMG_FRONT,
        }
    };
    let existing = slot.load(Ordering::Relaxed);
    if !existing.is_null() {
        return existing;
    }
    let rgba = render_screen_glow_rgba(mode, paused);
    let img = rgba_to_nsimage(rgba, GLOW_PX_W, GLOW_PX_H, GLOW_PX_W as f64, GLOW_PX_H as f64);
    if !img.is_null() {
        slot.store(img, Ordering::Relaxed);
    }
    img
}

unsafe fn ensure_glow_panel_on_main() -> *mut AnyObject {
    let existing = GLOW_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let screen: *mut AnyObject = msg_send![class(c"NSScreen"), mainScreen];
    let frame = if !screen.is_null() {
        let f: R = msg_send![screen, visibleFrame];
        f
    } else {
        R {
            o: P { x: 0.0, y: 0.0 },
            s: S { w: 1440.0, h: 900.0 },
        }
    };
    let panel = configure_overlay_panel(frame);
    let content: *mut AnyObject = msg_send![panel, contentView];
    let iv: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let iv: *mut AnyObject = msg_send![iv, initWithFrame: R { o: P { x: 0.0, y: 0.0 }, s: frame.s }];
    let _: () = msg_send![iv, setImageScaling: 1isize]; // NSImageScaleAxesIndependently (fills visibleFrame)
    let _: () = msg_send![iv, setAutoresizingMask: 18usize]; // width + height sizable
    let _: () = msg_send![iv, setTag: TAG_GLOW_IMG];
    let _: () = msg_send![content, addSubview: iv];
    let _: () = msg_send![iv, release];

    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        GLOW_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
    GLOW_PANEL.store(panel, Ordering::SeqCst);
    panel
}

unsafe fn show_glow_on_main(gen: u64, mode: UseMode, paused: bool, alpha: f64) {
    if !GLOW_ENABLED_MAIN.load(Ordering::Relaxed)
        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
    {
        return;
    }
    let panel = ensure_glow_panel_on_main();
    let screen: *mut AnyObject = msg_send![class(c"NSScreen"), mainScreen];
    if !screen.is_null() {
        let f: R = msg_send![screen, visibleFrame];
        let _: () = msg_send![panel, setFrame: f, display: false];
        let content: *mut AnyObject = msg_send![panel, contentView];
        let iv: *mut AnyObject = msg_send![content, viewWithTag: TAG_GLOW_IMG];
        if !iv.is_null() {
            let _: () = msg_send![iv, setFrame: R { o: P { x: 0.0, y: 0.0 }, s: f.s }];
            let img = cached_glow_image_on_main(mode, paused);
            if !img.is_null() {
                let _: () = msg_send![iv, setImage: img];
            }
        }
    }
    let _: () = msg_send![panel, setAlphaValue: alpha.clamp(0.0, 1.0)];
    let _: () = msg_send![panel, orderFrontRegardless];
    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        GLOW_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
}

unsafe fn ensure_halo_panel_on_main() -> *mut AnyObject {
    let existing = HALO_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let panel = configure_overlay_panel(R {
        o: P { x: 0.0, y: 0.0 },
        s: S { w: 100.0, h: 100.0 },
    });
    let content: *mut AnyObject = msg_send![panel, contentView];
    let _: () = msg_send![content, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![content, layer];
    if !layer.is_null() {
        let _: () = msg_send![layer, setBorderWidth: 4.0f64];
        let _: () = msg_send![layer, setCornerRadius: 12.0f64];
    }
    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        HALO_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
    HALO_PANEL.store(panel, Ordering::SeqCst);
    panel
}

unsafe fn show_halo_on_main(gen: u64, rect: Rect, mode: UseMode, paused: bool) {
    if !GLOW_ENABLED_MAIN.load(Ordering::Relaxed)
        || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
        || rect.is_empty()
    {
        return;
    }
    let panel = ensure_halo_panel_on_main();
    let displays = cached_display_bounds_on_main();
    let main_h = main_display_height_on_main(&displays);
    let pad = 3.0;
    let cocoa_y = main_h - (rect.y + rect.h) - pad;
    let f = R {
        o: P {
            x: rect.x - pad,
            y: cocoa_y,
        },
        s: S {
            w: rect.w + pad * 2.0,
            h: rect.h + pad * 2.0,
        },
    };
    let _: () = msg_send![panel, setFrame: f, display: false];
    let content: *mut AnyObject = msg_send![panel, contentView];
    let layer: *mut AnyObject = msg_send![content, layer];
    if !layer.is_null() {
        let (r, g, b, a) = glow_border_rgba(mode, paused);
        let color: *mut AnyObject = msg_send![
            class(c"NSColor"),
            colorWithSRGBRed: r,
            green: g,
            blue: b,
            alpha: a
        ];
        if !color.is_null() {
            let cg: *mut c_void = msg_send![color, CGColor];
            if !cg.is_null() {
                let _: () = msg_send![layer, setBorderColor: cg];
            }
        }
    }
    let _: () = msg_send![panel, setAlphaValue: 0.90f64];
    let _: () = msg_send![panel, orderFrontRegardless];
    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        HALO_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
}

/// Target Window Halo is only shown in `Front` mode; in `Background` mode it would float above
/// the user's active frontmost window and cause visual overlap.
pub(crate) fn should_show_target_halo(mode: UseMode, glow_enabled: bool) -> bool {
    glow_enabled && mode == UseMode::Front
}

/// Highlight the specific target window Axle is acting on (Front mode only).
pub fn set_target_window_frame(frame: Option<Rect>) {
    let Some(rect) = frame.filter(|r| !r.is_empty()) else {
        return;
    };
    let glow_enabled = GLOW_ENABLED_MAIN.load(Ordering::Relaxed);
    let (gen, mode, paused) = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active {
            return;
        }
        (st.generation, st.mode, st.paused)
    };
    if !should_show_target_halo(mode, glow_enabled) {
        on_main(Box::new(|| unsafe {
            let halo = HALO_PANEL.load(Ordering::SeqCst);
            if !halo.is_null() {
                let _: () = msg_send![halo, orderOut: std::ptr::null_mut::<AnyObject>()];
            }
        }));
        return;
    }
    if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
        return;
    }
    on_main(Box::new(move || unsafe {
        show_halo_on_main(gen, rect, mode, paused);
    }));
}

/// Immediately hide the Screen Edge Glow & Target Window Halo panels on the main thread.
pub fn hide_glow_on_main() {
    GLOW_ENABLED_MAIN.store(false, Ordering::Relaxed);
    let panel = GLOW_PANEL.load(Ordering::SeqCst);
    if !panel.is_null() {
        unsafe {
            let _: () = msg_send![panel, orderOut: std::ptr::null_mut::<AnyObject>()];
        }
    }
    let halo = HALO_PANEL.load(Ordering::SeqCst);
    if !halo.is_null() {
        unsafe {
            let _: () = msg_send![halo, orderOut: std::ptr::null_mut::<AnyObject>()];
        }
    }
}

fn spawn_glow_pulse(gen: u64) {
    std::thread::spawn(move || {
        let start = Instant::now();
        while GLOW_ENABLED_MAIN.load(Ordering::Relaxed)
            && should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
        {
            let alpha = glow_pulse_alpha(start.elapsed().as_millis() as u64);
            on_main(Box::new(move || unsafe {
                if !GLOW_ENABLED_MAIN.load(Ordering::Relaxed)
                    || !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst))
                {
                    return;
                }
                let panel = GLOW_PANEL.load(Ordering::SeqCst);
                if !panel.is_null() {
                    let _: () = msg_send![panel, setAlphaValue: alpha];
                }
            }));
            std::thread::sleep(Duration::from_millis(33));
        }
    });
}

unsafe fn ensure_pill_panel_on_main() -> *mut AnyObject {
    let existing = PILL_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let panel = configure_overlay_panel(R {
        o: P { x: 0.0, y: 0.0 },
        s: S { w: PILL_W, h: PILL_H },
    });
    let content: *mut AnyObject = msg_send![panel, contentView];

    let bg_view: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let bg_view: *mut AnyObject =
        msg_send![bg_view, initWithFrame: R { o: P { x: 0.0, y: 0.0 }, s: S { w: PILL_W, h: PILL_H } }];
    let _: () = msg_send![bg_view, setTag: TAG_PILL_BG];
    let _: () = msg_send![content, addSubview: bg_view];
    let _: () = msg_send![bg_view, release];

    let label: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns("")];
    let white: *mut AnyObject = msg_send![class(c"NSColor"), whiteColor];
    let _: () = msg_send![label, setTextColor: white];
    let font: *mut AnyObject = msg_send![class(c"NSFont"), systemFontOfSize: 13.5f64, weight: 0.30f64];
    let _: () = msg_send![label, setFont: font];
    let _: () = msg_send![label, setAlignment: 0isize]; // left (after status dot)
    let _: () = msg_send![label, setLineBreakMode: 4isize]; // truncate tail
    let _: () =
        msg_send![label, setFrame: R { o: P { x: 32.0, y: 9.0 }, s: S { w: PILL_W - 46.0, h: 20.0 } }];
    let _: () = msg_send![label, setTag: TAG_PILL_LABEL];
    let _: () = msg_send![content, addSubview: label];

    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        PILL_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
    PILL_PANEL.store(panel, Ordering::SeqCst);
    panel
}

unsafe fn ensure_cursor_panel_on_main() -> *mut AnyObject {
    let existing = CURSOR_PANEL.load(Ordering::SeqCst);
    if !existing.is_null() {
        return existing;
    }
    let panel = configure_overlay_panel(R {
        o: P { x: 0.0, y: 0.0 },
        s: S {
            w: CURSOR_W,
            h: CURSOR_H,
        },
    });
    let content: *mut AnyObject = msg_send![panel, contentView];

    let img_view: *mut AnyObject = msg_send![class(c"NSImageView"), alloc];
    let img_view: *mut AnyObject = msg_send![img_view, initWithFrame: R { o: P { x: 0.0, y: 0.0 }, s: S { w: CURSOR_W, h: CURSOR_H } }];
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
    let _: () = msg_send![badge, setFrame: R { o: P { x: 46.0, y: 14.0 }, s: S { w: 46.0, h: 14.0 } }];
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
        let f: R = msg_send![s0, frame];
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

unsafe fn show_pill_on_main(gen: u64, text: &str, mode: UseMode, paused: bool) {
    if !should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
        return;
    }
    let panel = ensure_pill_panel_on_main();
    let content: *mut AnyObject = msg_send![panel, contentView];
    let bg_view: *mut AnyObject = msg_send![content, viewWithTag: TAG_PILL_BG];
    if !bg_view.is_null() {
        let img = cached_pill_image_on_main(mode, paused);
        if !img.is_null() {
            let _: () = msg_send![bg_view, setImage: img];
        }
    }
    let label: *mut AnyObject = msg_send![content, viewWithTag: TAG_PILL_LABEL];
    if !label.is_null() {
        let _: () = msg_send![label, setStringValue: ns(text)];
    }
    let screen: *mut AnyObject = msg_send![class(c"NSScreen"), mainScreen];
    if !screen.is_null() {
        let vf: R = msg_send![screen, visibleFrame];
        let origin = P {
            x: vf.o.x + (vf.s.w - PILL_W) / 2.0,
            y: vf.o.y + vf.s.h - PILL_H - 6.0,
        };
        let _: () = msg_send![panel, setFrameOrigin: origin];
    }
    let _: () = msg_send![panel, setAlphaValue: 1.0f64];
    let _: () = msg_send![panel, orderFrontRegardless];
    let wid: isize = msg_send![panel, windowNumber];
    if wid > 0 {
        PILL_WINDOW_ID.store(wid as u32, Ordering::SeqCst);
    }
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
    let _: () = msg_send![panel, setFrameOrigin: P { x: cx, y: cy }];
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
    let pill = PILL_PANEL.load(Ordering::SeqCst);
    if !pill.is_null() {
        let _: () = msg_send![pill, orderOut: std::ptr::null_mut::<AnyObject>()];
    }
    let cur = CURSOR_PANEL.load(Ordering::SeqCst);
    if !cur.is_null() {
        let _: () = msg_send![cur, orderOut: std::ptr::null_mut::<AnyObject>()];
    }
    let glow = GLOW_PANEL.load(Ordering::SeqCst);
    if !glow.is_null() {
        let _: () = msg_send![glow, orderOut: std::ptr::null_mut::<AnyObject>()];
    }
    let halo = HALO_PANEL.load(Ordering::SeqCst);
    if !halo.is_null() {
        let _: () = msg_send![halo, orderOut: std::ptr::null_mut::<AnyObject>()];
    }
}

/// Permanently close and release overlay panels during clean agent shutdown (main thread).
pub fn teardown_on_main() {
    LIVE_GEN.store(0, Ordering::SeqCst);
    FADE_GEN.store(0, Ordering::SeqCst);
    ANIM_SEQ.fetch_add(1, Ordering::SeqCst);
    clear_anim_queue();
    OVERLAY_ENABLED_MAIN.store(false, Ordering::SeqCst);
    GLOW_ENABLED_MAIN.store(false, Ordering::SeqCst);
    let pill = PILL_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let cur = CURSOR_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let glow = GLOW_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let halo = HALO_PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    LAST_CURSOR_IMG.store(std::ptr::null_mut(), Ordering::SeqCst);
    DISPLAY_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let imgs = [
        PILL_IMG_BG.swap(std::ptr::null_mut(), Ordering::SeqCst),
        PILL_IMG_FRONT.swap(std::ptr::null_mut(), Ordering::SeqCst),
        PILL_IMG_PAUSED.swap(std::ptr::null_mut(), Ordering::SeqCst),
        GLOW_IMG_BG.swap(std::ptr::null_mut(), Ordering::SeqCst),
        GLOW_IMG_FRONT.swap(std::ptr::null_mut(), Ordering::SeqCst),
        GLOW_IMG_PAUSED.swap(std::ptr::null_mut(), Ordering::SeqCst),
        CURSOR_IMG_BG.swap(std::ptr::null_mut(), Ordering::SeqCst),
        CURSOR_IMG_FRONT.swap(std::ptr::null_mut(), Ordering::SeqCst),
    ];
    PILL_WINDOW_ID.store(0, Ordering::SeqCst);
    CURSOR_WINDOW_ID.store(0, Ordering::SeqCst);
    GLOW_WINDOW_ID.store(0, Ordering::SeqCst);
    HALO_WINDOW_ID.store(0, Ordering::SeqCst);
    unsafe {
        if !pill.is_null() {
            let _: () = msg_send![pill, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![pill, close];
            let _: () = msg_send![pill, release];
        }
        if !cur.is_null() {
            let _: () = msg_send![cur, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![cur, close];
            let _: () = msg_send![cur, release];
        }
        if !glow.is_null() {
            let _: () = msg_send![glow, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![glow, close];
            let _: () = msg_send![glow, release];
        }
        if !halo.is_null() {
            let _: () = msg_send![halo, orderOut: std::ptr::null_mut::<AnyObject>()];
            let _: () = msg_send![halo, close];
            let _: () = msg_send![halo, release];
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
    is_script: false,
    esc_available: true,
    paused: false,
    app_name: String::new(),
    mode: UseMode::Background,
    step_idx: 0,
    step_total: 0,
    step_text: None,
    cursor_pos: None,
    cursor_visible: false,
    pill_visible: false,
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
                // Hold briefly (~140 ms after cursor pulse, ~220 ms for pill-only) then fade ~100 ms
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
                        let pill = PILL_PANEL.load(Ordering::SeqCst);
                        if !pill.is_null() {
                            let _: () = msg_send![pill, setAlphaValue: alpha];
                        }
                        let cur = CURSOR_PANEL.load(Ordering::SeqCst);
                        if !cur.is_null() {
                            let _: () = msg_send![cur, setAlphaValue: alpha];
                        }
                        let glow = GLOW_PANEL.load(Ordering::SeqCst);
                        if !glow.is_null() {
                            let _: () = msg_send![glow, setAlphaValue: alpha * 0.6];
                        }
                        let halo = HALO_PANEL.load(Ordering::SeqCst);
                        if !halo.is_null() {
                            let _: () = msg_send![halo, setAlphaValue: alpha * 0.8];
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

// ---------- public hooks wired into stop.rs / act.rs / input.rs / bg_input.rs ----------

/// Show the unified Activity Pill (and arm the Virtual Cursor if enabled) for a batch or script.
/// Waits briefly (≤ 300 ms) so overlay window IDs are registered before any hit test runs.
pub fn begin_batch(app_name: &str, mode: UseMode, esc_available: bool, is_script: bool) {
    let policy = current_overlay_policy();
    // Full-screen edge glow and floating pill chip are disabled in favor of the topbar status line.
    let glow_enabled = false;
    OVERLAY_ENABLED_MAIN.store(policy.cursor_enabled, Ordering::Relaxed);
    GLOW_ENABLED_MAIN.store(false, Ordering::Relaxed);
    let gen = {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let g = st.begin(app_name, mode, is_script, policy);
        st.esc_available = esc_available;
        g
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
    let _ = (
        glow_enabled,
        format_pill_text(app_name, mode, esc_available, is_script),
    );
    let (tx, rx) = mpsc::channel();
    on_main(Box::new(move || {
        unsafe {
            if should_apply_live_frame(gen, LIVE_GEN.load(Ordering::SeqCst)) {
                hide_glow_on_main();
                if policy.cursor_enabled {
                    // Pre-create the cursor panel so its windowNumber is registered in
                    // CURSOR_WINDOW_ID before any `check_hit` / `window_owner_at` runs.
                    let _ = ensure_cursor_panel_on_main();
                } else {
                    hide_cursor_on_main();
                }
            }
        }
        let _ = tx.send(());
    }));
    let _ = rx.recv_timeout(Duration::from_millis(300));
}

/// Update the Activity Pill and Menu Bar header with live semantic step narration (`step_idx` is
/// 0-based). Respects `prefs::live_narration()` and never overrides PAUSED styling while paused.
pub fn set_step_narration(step_idx: usize, total: usize, text: &str) {
    let live_narration = prefs::live_narration();
    if live_narration {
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

    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.step_idx = step_idx;
        st.step_total = total;
        st.step_text = Some(text.to_string());
    }
}

/// Record paused state (status is surfaced in the top Menu Bar / SwiftBar, not a floating pill).
pub fn set_paused(paused: bool) {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    st.paused = paused;
}

/// Glide the Virtual Cursor smoothly to global top-left screen coordinate `(gx, gy)`.
pub fn move_to(gx: f64, gy: f64) {
    if !prefs::cursor_overlay() || !gx.is_finite() || !gy.is_finite() {
        return;
    }
    let (mode, gen) = {
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active {
            return;
        }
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
        let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if !st.active {
            return;
        }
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

/// End the active batch/script and fade out both overlay windows (`immediate = true` on Esc/stop).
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
            OverlayPolicy {
                cursor_enabled: true,
                pill_enabled: true
            }
        );
        assert_eq!(
            resolve_overlay_policy(false, None),
            OverlayPolicy {
                cursor_enabled: false,
                pill_enabled: true
            }
        );
        assert_eq!(
            resolve_overlay_policy(true, Some("0")),
            OverlayPolicy {
                cursor_enabled: false,
                pill_enabled: false
            }
        );
        assert_eq!(
            resolve_overlay_policy(true, Some("false")),
            OverlayPolicy {
                cursor_enabled: false,
                pill_enabled: false
            }
        );
        assert_eq!(
            resolve_overlay_policy(false, Some("1")),
            OverlayPolicy {
                cursor_enabled: true,
                pill_enabled: true
            }
        );
        assert_eq!(
            resolve_overlay_policy(false, Some("garbage")),
            OverlayPolicy {
                cursor_enabled: false,
                pill_enabled: true
            }
        );
    }

    #[test]
    fn screen_glow_color_and_pulse_bounds() {
        let bg = glow_border_rgba(UseMode::Background, false);
        let fg = glow_border_rgba(UseMode::Front, false);
        let paused = glow_border_rgba(UseMode::Background, true);
        assert_ne!(bg, fg);
        assert_ne!(bg, paused);
        // Flash-in starts at 1.0, then breathes between 0.48 and 0.92.
        assert!((glow_pulse_alpha(0) - 1.0).abs() < 1e-6);
        assert!((glow_pulse_alpha(220) - 0.92).abs() < 1e-6);
        assert!((glow_pulse_alpha(820) - 0.48).abs() < 1e-6);
        let rgba = render_screen_glow_rgba(UseMode::Background, false);
        assert_eq!(rgba.len(), GLOW_PX_W * GLOW_PX_H * 4);
        assert!(rgba[3] > 200, "outer rim must be opaque");
        let center_a = rgba[((GLOW_PX_H / 2) * GLOW_PX_W + (GLOW_PX_W / 2)) * 4 + 3];
        assert_eq!(center_a, 0, "screen center must stay completely clear");
        assert!(!should_show_target_halo(UseMode::Background, true));
        assert!(should_show_target_halo(UseMode::Front, true));
        assert!(!should_show_target_halo(UseMode::Front, false));
    }

    #[test]
    fn pill_text_formats_app_mode_and_stop_hint() {
        assert_eq!(
            format_pill_text("TextEdit", UseMode::Background, true, false),
            "Axle · TextEdit · Background · Esc to stop"
        );
        assert_eq!(
            format_pill_text("Finder", UseMode::Front, true, false),
            "Axle · Finder · Front · Esc to stop"
        );
        assert_eq!(
            format_pill_text("Roblox Studio", UseMode::Background, false, true),
            "Axle Script · Roblox Studio · Background · `axle stop` to stop"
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
        let on = OverlayPolicy {
            cursor_enabled: true,
            pill_enabled: true,
        };
        let g1 = sm.begin("TextEdit", UseMode::Background, false, on);
        assert!(sm.active && sm.pill_visible);
        let pts = sm.move_to((200.0, 300.0), on);
        assert_eq!(pts, vec![(200.0, 300.0)]);
        assert!(sm.cursor_visible);
        sm.end();
        assert!(sm.should_hide_for(g1));

        // A second batch starts before the delayed hide of g1 runs -> g1 must NOT hide g2!
        let g2 = sm.begin("Finder", UseMode::Front, false, on);
        assert_ne!(g1, g2);
        assert!(!sm.should_hide_for(g1));
        assert!(!sm.should_hide_for(g2));

        // Cursor disabled -> move_to produces no waypoints and clears cursor_visible.
        let cursor_off = OverlayPolicy {
            cursor_enabled: false,
            pill_enabled: true,
        };
        assert!(sm.move_to((400.0, 500.0), cursor_off).is_empty());
        assert!(!sm.cursor_visible);

        sm.end();
        assert!(sm.should_hide_for(g2));
        sm.mark_hidden();
        assert!(!sm.pill_visible && !sm.cursor_visible && sm.cursor_pos.is_none());
    }

    #[test]
    fn coregraphics_sprites_render_non_empty_pixels_for_both_modes_and_pulse() {
        let pill_bg = render_pill_bg_rgba(UseMode::Background);
        let pill_fg = render_pill_bg_rgba(UseMode::Front);
        assert_eq!(pill_bg.len(), PILL_PX_W * PILL_PX_H * 4);
        assert_eq!(pill_fg.len(), PILL_PX_W * PILL_PX_H * 4);
        assert_ne!(
            pill_bg, pill_fg,
            "Background (steel-blue) and Front (amber) pills should visually differ"
        );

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
            pill_enabled: false,
        };
        let g = sm.begin("TextEdit", UseMode::Background, false, all_off);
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

        // Pill-only batch (no cursor move/pulse) gets after_cursor = false.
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
    fn format_step_narration_covers_all_ops_and_paused_pill_text() {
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

        assert_eq!(
            format_narrated_pill_text("TextEdit", "Clicking \"Save\"", 1, 4, true, false),
            "Axle · Clicking \"Save\" in TextEdit (2/4) · Esc to stop"
        );
        assert_eq!(
            format_paused_pill_text("TextEdit", true, false),
            "Axle · PAUSED on TextEdit · Resume in Menu Bar · Esc to stop"
        );
        assert_eq!(
            format_paused_pill_text("Finder", false, true),
            "Axle Script · PAUSED on Finder · Resume in Menu Bar · `axle stop` to stop"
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
    fn paused_pill_renders_distinct_amber_styling_and_state_machine_switches_cleanly() {
        let bg = render_pill_bg_rgba_styled(UseMode::Background, false);
        let front = render_pill_bg_rgba_styled(UseMode::Front, false);
        let paused = render_pill_bg_rgba_styled(UseMode::Background, true);
        assert_eq!(paused.len(), PILL_PX_W * PILL_PX_H * 4);
        assert_ne!(
            paused, bg,
            "paused pill must differ visually from background pill"
        );
        assert_ne!(paused, front, "paused pill must differ visually from front pill");

        let mut sm = OverlayStateMachine::default();
        let on = OverlayPolicy {
            cursor_enabled: true,
            pill_enabled: true,
        };
        sm.begin("TextEdit", UseMode::Background, false, on);
        sm.step_idx = 1;
        sm.step_total = 4;
        sm.step_text = Some("Clicking \"Save\"".into());
        assert_eq!(
            sm.current_pill_text(true),
            "Axle · Clicking \"Save\" in TextEdit (2/4) · Esc to stop"
        );
        assert_eq!(
            sm.current_pill_text(false),
            "Axle · TextEdit · Background · Esc to stop"
        );
        sm.paused = true;
        assert_eq!(
            sm.current_pill_text(true),
            "Axle · PAUSED on TextEdit · Resume in Menu Bar · Esc to stop"
        );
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
