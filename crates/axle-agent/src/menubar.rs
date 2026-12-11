//! Native macOS Menu Bar status item (`NSStatusBar`) inside `Axle.app` (decisions 0007 & 0008).
//!
//! Mounted on the main AppKit thread during `axle-agent serve` (disabled when
//! `AXLE_NO_MENUBAR=1`). Uses only public AppKit and CoreGraphics APIs:
//! - Crisp 18×18 pt `@2x` (36×36 px) template `NSImage` rendering Axle's `Swiss AX` monogram
//!   (`assets/icon/axle.svg`), adapting automatically to Light and Dark menu bars, with a
//!   crisp upper-right activity dot while a batch, script, or recording is active.
//! - Organized live `NSMenu` updated via `NSMenuDelegate::menuNeedsUpdate:` with:
//!   - Live status / step narration header (`Axle · Idle`, `Axle · PAUSED on <App>`, or live step)
//!   - `Pause Action` / `Resume Action` ("Take Over") & `Stop Action (Esc)`
//!   - `Background Use` / `Front Use` radio items, `Smart Background Pointer (S9b)`, and
//!     `Show Cursor & Live Narration` toggles (`prefs.json`)
//!   - `Apps & Trust ▸` dynamic submenu (per-app `Observe` / `Click` / `Full` / `Temp 30m Full` /
//!     `Move to Ghost Display`; `HARD_DENY` apps shown disabled as `Always Denied`)
//!   - `Ghost Display ▸` submenu (`Peek Ghost Display (Live PiP)`, `Pull All Windows to Main`,
//!     `Destroy Ghost Display`)
//!   - `Workflows (Watch Me) ▸` submenu (`Start Recording Workflow…` / `Stop & Save Skill`, saved
//!     recordings list, `Open Recordings Folder…`)
//!   - `Watchers (N active) ▸` submenu (active watchers + `Cancel All Watchers`)
//!   - `Open Policy File…`, `Open Logs Folder…`, and clean `Quit Axle` (`⌘Q`).

use std::ffi::c_void;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axle_core::policy::Mode;
use axle_core::prefs::UseMode;
use axle_proto::{AppEntry, AppInfo};
use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use crate::ax::class;
use crate::ui::{ns, on_main, S};
use crate::{
    apps, bg_input, ghost_display, logf, menubar_hooks, overlay, policy, prefs, shutdown, stop,
    stream_watch,
};

const TAG_STATUS: isize = 10;
const TAG_PAUSE: isize = 11;
const TAG_STOP: isize = 12;
const TAG_MODE_BG: isize = 13;
const TAG_MODE_FRONT: isize = 14;
const TAG_SMART_BG_PTR: isize = 15;
const TAG_OVERLAY_NARRATION: isize = 16;
const TAG_SCREEN_GLOW: isize = 17;
const TAG_SUBMENU_APPS: isize = 20;
const TAG_SUBMENU_GHOST: isize = 21;
const TAG_SUBMENU_WORKFLOWS: isize = 22;
const TAG_SUBMENU_WATCHERS: isize = 23;

const APP_ACTION_TAG_BASE: isize = 10_000;
const RECORDING_TAG_BASE: isize = 20_000;

/// `NSSquareStatusItemLength` (-2.0): constant-width menu bar slot with zero icon jitter.
const NS_VARIABLE_STATUS_ITEM_LENGTH: f64 = -1.0;
const NS_IMAGE_LEFT: isize = 2;
const ICON_PT: f64 = 18.0;
const ICON_PX: usize = 36; // @2x Retina

/// Axle's `Swiss AX` monogram polygons in canonical 1024×1024 icon space
/// (`assets/icon/axle.svg`, bounding box `x ∈ [224, 801]`, `y ∈ [276, 720]`).
const SWISS_AX_POLYS: [&[(f64, f64)]; 4] = [
    // Left A stem + crossbar
    &[
        (454.0, 276.0),
        (570.0, 276.0),
        (438.0, 531.0),
        (552.0, 531.0),
        (498.0, 635.0),
        (384.0, 635.0),
        (340.0, 720.0),
        (224.0, 720.0),
    ],
    // Inner diamond
    &[(584.0, 302.0), (628.0, 387.0), (570.0, 498.0), (526.0, 413.0)],
    // Bottom-right chevron foot
    &[(690.0, 507.0), (801.0, 720.0), (684.0, 720.0), (633.0, 620.0)],
    // Diagonal axle slash
    &[(717.0, 276.0), (786.0, 276.0), (595.0, 635.0), (526.0, 635.0)],
];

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
    fn CGContextSetBlendMode(ctx: *mut c_void, mode: i32);
    fn CGContextBeginPath(ctx: *mut c_void);
    fn CGContextMoveToPoint(ctx: *mut c_void, x: f64, y: f64);
    fn CGContextAddLineToPoint(ctx: *mut c_void, x: f64, y: f64);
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
}

/// `kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big` (standard RGBA8).
const BITMAP_INFO_RGBA: u32 = 1;
const CG_BLEND_NORMAL: i32 = 0;
const CG_BLEND_CLEAR: i32 = 16;

// ---------- pure menu state, trust row helpers & formatting ----------

#[derive(Clone, Debug, Default)]
struct Activity {
    acting_app: Option<String>,
    script_armed: bool,
    paused: bool,
    step_narration: Option<String>,
}

static ACTIVITY: Mutex<Activity> = Mutex::new(Activity {
    acting_app: None,
    script_armed: false,
    paused: false,
    step_narration: None,
});

/// Pure snapshot of Menu Bar display state (unit-tested headlessly).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuStatus {
    pub acting_app: Option<String>,
    pub script_armed: bool,
    pub paused: bool,
    pub step_narration: Option<String>,
    pub ghost_displays: usize,
    pub ghost_windows: usize,
    pub watchers_active: usize,
    pub recording_steps: Option<usize>,
    pub use_mode: UseMode,
    pub cursor_overlay: bool,
    pub live_narration: bool,
    pub smart_bg_pointer: bool,
}

impl MenuStatus {
    pub fn is_active(&self) -> bool {
        self.acting_app.is_some() || self.script_armed
    }

    pub fn has_icon_badge(&self) -> bool {
        self.is_active() || self.recording_steps.is_some() || self.watchers_active > 0
    }

    pub fn can_pause(&self) -> bool {
        self.acting_app.is_some()
    }

    pub fn pause_item_title(&self) -> &'static str {
        if self.paused {
            "Resume Action"
        } else {
            "Pause Action"
        }
    }

    /// `NSControlStateValue`: `1` (On) when both cursor & narration are enabled, `0` (Off) when
    /// both are disabled, `-1` (Mixed) when toggled independently via CLI.
    pub fn cursor_narration_state(&self) -> isize {
        match (self.cursor_overlay, self.live_narration) {
            (true, true) => 1,
            (false, false) => 0,
            _ => -1,
        }
    }

    pub fn watchers_submenu_title(&self) -> String {
        format!("Watchers ({} active)", self.watchers_active)
    }

    pub fn status_line(&self) -> String {
        let base = if let Some(app) = &self.acting_app {
            if self.paused {
                let short = axle_core::serialize::clip(app, 28);
                format!("Axle · PAUSED on {short}")
            } else if self.live_narration {
                let short = axle_core::serialize::clip(app, 24);
                if let Some(step) = &self.step_narration {
                    let step_clip = axle_core::serialize::clip(step, 40);
                    format!("Axle · {step_clip} · {short}")
                } else {
                    format!("Axle · Acting on {short}…")
                }
            } else {
                let short = axle_core::serialize::clip(app, 28);
                format!("Axle · Acting on {short}…")
            }
        } else if self.script_armed {
            "Axle · Script Active…".to_string()
        } else if let Some(steps) = self.recording_steps {
            format!("Axle · Recording Workflow ({steps} steps)…")
        } else {
            "Axle · Idle".to_string()
        };
        if self.ghost_displays > 0 {
            if self.ghost_windows > 0 {
                format!("{base} · Ghost ({} win)", self.ghost_windows)
            } else {
                format!("{base} · Ghost Display ({})", self.ghost_displays)
            }
        } else {
            base
        }
    }

    pub fn button_tooltip(&self) -> String {
        if let Some(app) = &self.acting_app {
            if self.paused {
                format!(
                    "Axle — PAUSED on {} (click to Resume)",
                    axle_core::serialize::clip(app, 28)
                )
            } else {
                format!(
                    "Axle — Acting on {} ({})",
                    axle_core::serialize::clip(app, 28),
                    self.use_mode.label()
                )
            }
        } else if self.script_armed {
            format!("Axle — Script Active ({})", self.use_mode.label())
        } else if let Some(steps) = self.recording_steps {
            format!("Axle — Recording Workflow ({steps} steps)")
        } else {
            format!("Axle — {}", self.use_mode.label())
        }
    }

    /// Compact live status text displayed next to the Axle icon in the top Menu Bar / SwiftBar.
    pub fn topbar_title(&self) -> String {
        let mode = if self.use_mode == UseMode::Front {
            "FG"
        } else {
            "BG"
        };
        if let Some(app) = &self.acting_app {
            let app_short = axle_core::serialize::clip(app, 16);
            if self.paused {
                format!(" Paused · {app_short}")
            } else if self.live_narration {
                if let Some(step) = &self.step_narration {
                    let step_short = axle_core::serialize::clip(step, 26);
                    format!(" {app_short} · {step_short}")
                } else {
                    format!(" {app_short}")
                }
            } else {
                format!(" {app_short}")
            }
        } else if self.script_armed {
            " Script".to_string()
        } else if let Some(steps) = self.recording_steps {
            format!(" Rec ({steps})")
        } else if self.watchers_active > 0 {
            format!(" Watch ({})", self.watchers_active)
        } else {
            format!(" {mode}")
        }
    }
}

fn write_status_snapshot(st: &MenuStatus) {
    let dir = axle_proto::paths::support_dir();
    let path = dir.join("status.json");
    let tmp = dir.join(format!("status.tmp.{}", std::process::id()));
    let payload = serde_json::json!({
        "active": st.is_active(),
        "paused": st.paused,
        "app": st.acting_app,
        "step": st.step_narration,
        "mode": st.use_mode.as_str(),
        "topbar": st.topbar_title().trim(),
        "status_line": st.status_line(),
    });
    if let Ok(s) = serde_json::to_string(&payload) {
        if std::fs::write(&tmp, format!("{s}\n")).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

pub(crate) fn mode_display_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Deny => "Denied",
        Mode::Observe => "Observe",
        Mode::Click => "Click",
        Mode::Full => "Full",
    }
}

/// Format an app row in the `Apps & Trust ▸` submenu.
pub(crate) fn format_app_trust_title(
    name: &str,
    mode: Mode,
    hard_denied: bool,
    temp_remaining: Option<Duration>,
) -> String {
    let short = axle_core::serialize::clip(name, 30);
    if hard_denied {
        format!("{short} — Always Denied")
    } else if let Some(rem) = temp_remaining {
        let mins = rem.as_secs().div_ceil(60).max(1);
        format!("{short} — {} (Temp {mins}m)", mode_display_name(mode))
    } else {
        format!("{short} — {}", mode_display_name(mode))
    }
}

/// Pure view-model for one running app in `Apps & Trust ▸`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AppTrustRow {
    pub app: AppInfo,
    pub mode: Mode,
    pub hard_denied: bool,
    pub temp_grant: Option<(Mode, Duration)>,
    pub has_windows: bool,
    pub active: bool,
}

impl AppTrustRow {
    pub fn title(&self) -> String {
        format_app_trust_title(
            &self.app.name,
            self.mode,
            self.hard_denied,
            self.temp_grant.map(|(_, d)| d),
        )
    }

    pub fn can_move_to_ghost(&self) -> bool {
        !self.hard_denied && self.mode >= Mode::Click && self.has_windows
    }
}

/// Pure helper sorting and deduplicating running apps into `Apps & Trust ▸` rows using caller-
/// supplied mode & temp-grant resolvers (hermetic in unit tests without reading host `policy.json`).
pub(crate) fn build_app_trust_rows_with(
    entries: &[AppEntry],
    mode_fn: impl Fn(&AppInfo) -> Mode,
    temp_fn: impl Fn(&AppInfo) -> Option<(Mode, Duration)>,
) -> Vec<AppTrustRow> {
    let mut rows: Vec<AppTrustRow> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.app.name.trim().is_empty() {
            continue;
        }
        if rows.iter().any(|r| r.app.pid == entry.app.pid) {
            continue;
        }
        let hard_denied = policy::is_hard_denied(&entry.app);
        let mode = if hard_denied {
            Mode::Deny
        } else {
            mode_fn(&entry.app)
        };
        let temp_grant = if hard_denied { None } else { temp_fn(&entry.app) };
        rows.push(AppTrustRow {
            app: entry.app.clone(),
            mode,
            hard_denied,
            temp_grant,
            has_windows: !entry.windows.is_empty(),
            active: entry.active,
        });
    }
    rows.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then_with(|| a.hard_denied.cmp(&b.hard_denied))
            .then_with(|| a.app.name.to_lowercase().cmp(&b.app.name.to_lowercase()))
    });
    rows
}

/// Sort and deduplicate running apps into clean `Apps & Trust ▸` rows (active app first, then
/// alphabetical; hard-denied apps flagged so they render disabled as `Always Denied`).
pub(crate) fn build_app_trust_rows(entries: &[AppEntry]) -> Vec<AppTrustRow> {
    build_app_trust_rows_with(entries, policy::mode_for, policy::session_grant_remaining)
}

#[derive(Clone, Debug, PartialEq)]
enum AppMenuAction {
    SetMode { app: AppInfo, mode: Mode },
    TempFull30m { app: AppInfo },
    MoveToGhost { app: AppInfo },
}

static APP_ACTIONS: Mutex<Vec<AppMenuAction>> = Mutex::new(Vec::new());
static RECORDING_PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn current_status() -> MenuStatus {
    let act = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let p = prefs::get();
    let (ghost_displays, ghost_windows) = ghost_display::active_summary();
    let watchers_active = menubar_hooks::active_watcher_count();
    let recording_steps = menubar_hooks::is_recording().then(menubar_hooks::recorded_count);
    let paused = act.acting_app.is_some() && (act.paused || stop::is_paused());
    MenuStatus {
        acting_app: act.acting_app,
        script_armed: act.script_armed,
        paused,
        step_narration: act.step_narration,
        ghost_displays,
        ghost_windows,
        watchers_active,
        recording_steps,
        use_mode: p.use_mode,
        cursor_overlay: p.cursor_overlay,
        live_narration: p.live_narration,
        smart_bg_pointer: p.smart_bg_pointer,
    }
}

/// Whether `AXLE_NO_MENUBAR` explicitly disables the Menu Bar icon.
pub fn menubar_disabled() -> bool {
    bg_input::parse_env_bool(std::env::var("AXLE_NO_MENUBAR").ok().as_deref(), false)
}

// ---------- 18×18 pt @2x template icon renderer ----------

/// Render Axle's 36×36 px (`18×18 pt @2x`) monochrome RGBA template icon:
/// the geometric `Swiss AX` monogram (`assets/icon/axle.svg`), plus a crisp
/// upper-right activity dot when `acting == true`.
///
/// Pure CoreGraphics bitmap rendering (works headlessly in unit tests without WindowServer).
pub(crate) fn render_menubar_icon_rgba(acting: bool) -> Vec<u8> {
    let mut buf = vec![0u8; ICON_PX * ICON_PX * 4];
    unsafe {
        let space = CGColorSpaceCreateDeviceRGB();
        let ctx = CGBitmapContextCreate(
            buf.as_mut_ptr() as *mut c_void,
            ICON_PX,
            ICON_PX,
            8,
            ICON_PX * 4,
            space,
            BITMAP_INFO_RGBA,
        );
        if !ctx.is_null() {
            CGContextSetAllowsAntialiasing(ctx, true);
            CGContextSetShouldAntialias(ctx, true);

            // 1. Swiss AX monogram scaled to 28.5×21.9 px inside the 36×36 @2x slot
            //    (top-down x ∈ [1.5, 30.0], y ∈ [7.6, 29.5]), leaving clean room in
            //    the upper-right corner for the acting dot with zero position jitter.
            let scale = 28.5 / 577.0;
            let x_off = 1.5;
            let y_top_off = 7.6;
            let map_pt = |(px, py): (f64, f64)| -> (f64, f64) {
                let x = x_off + (px - 224.0) * scale;
                let y_top = y_top_off + (py - 276.0) * scale;
                (x, (ICON_PX as f64) - y_top)
            };

            CGContextSetBlendMode(ctx, CG_BLEND_NORMAL);
            CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
            for poly in SWISS_AX_POLYS {
                CGContextBeginPath(ctx);
                let p0 = map_pt(poly[0]);
                CGContextMoveToPoint(ctx, p0.0, p0.1);
                for &pt in &poly[1..] {
                    let (x, y) = map_pt(pt);
                    CGContextAddLineToPoint(ctx, x, y);
                }
                CGContextClosePath(ctx);
                CGContextFillPath(ctx);
            }

            // 2. Active indicator badge in upper-right corner (bottom-up y = 31.4) while acting.
            if acting {
                let (bx, by) = (32.0, 31.4);
                CGContextSetBlendMode(ctx, CG_BLEND_CLEAR);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, bx, by, 4.2, 0.0, std::f64::consts::TAU, 0);
                CGContextFillPath(ctx);

                CGContextSetBlendMode(ctx, CG_BLEND_NORMAL);
                CGContextSetRGBFillColor(ctx, 0.0, 0.0, 0.0, 1.0);
                CGContextBeginPath(ctx);
                CGContextAddArc(ctx, bx, by, 3.0, 0.0, std::f64::consts::TAU, 0);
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

/// Build an owned (`retain` count 1) 18×18 pt `@2x` template `NSImage` for the Menu Bar button.
unsafe fn build_template_nsimage(acting: bool) -> *mut AnyObject {
    let mut rgba = render_menubar_icon_rgba(acting);
    let space = CGColorSpaceCreateDeviceRGB();
    let ctx = CGBitmapContextCreate(
        rgba.as_mut_ptr() as *mut c_void,
        ICON_PX,
        ICON_PX,
        8,
        ICON_PX * 4,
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
    let img: *mut AnyObject =
        msg_send![img, initWithCGImage: cg_img, size: S { w: ICON_PT, h: ICON_PT }];
    CGImageRelease(cg_img);
    if !img.is_null() {
        let _: () = msg_send![img, setTemplate: true];
    }
    img
}

// ---------- AppKit NSStatusItem + NSMenu state (main thread) ----------

static STATUS_ITEM: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static MENU: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static ICON_IDLE: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
static ICON_ACTING: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());

unsafe fn refresh_button_on_main() {
    let item = STATUS_ITEM.load(Ordering::SeqCst);
    if item.is_null() {
        return;
    }
    let st = current_status();
    write_status_snapshot(&st);
    let btn: *mut AnyObject = msg_send![item, button];
    if !btn.is_null() {
        let icon = if st.has_icon_badge() {
            ICON_ACTING.load(Ordering::SeqCst)
        } else {
            ICON_IDLE.load(Ordering::SeqCst)
        };
        if !icon.is_null() {
            let _: () = msg_send![btn, setImage: icon];
            let _: () = msg_send![btn, setImagePosition: NS_IMAGE_LEFT];
        }
        let topbar = st.topbar_title();
        let _: () = msg_send![btn, setTitle: ns(&topbar)];
        let tip = st.button_tooltip();
        let _: () = msg_send![btn, setToolTip: ns(&tip)];
    }
    // Keep top status header & pause/stop items synced even if the menu is currently open.
    let menu = MENU.load(Ordering::SeqCst);
    if !menu.is_null() {
        let status_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_STATUS];
        if !status_item.is_null() {
            let line = st.status_line();
            let _: () = msg_send![status_item, setTitle: ns(&line)];
        }
        let pause_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_PAUSE];
        if !pause_item.is_null() {
            let _: () = msg_send![pause_item, setTitle: ns(st.pause_item_title())];
            let _: () = msg_send![pause_item, setEnabled: st.can_pause()];
        }
        let stop_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_STOP];
        if !stop_item.is_null() {
            let _: () = msg_send![stop_item, setEnabled: st.is_active()];
        }
    }
}

unsafe fn populate_apps_submenu_on_main(sub: *mut AnyObject, ctrl: *mut AnyObject) {
    let _: () = msg_send![sub, removeAllItems];
    let rows = build_app_trust_rows(&apps::apps().apps);
    let mut actions = Vec::new();
    if rows.is_empty() {
        add_item(sub, "No visible apps detected", None, "", 0, None, ctrl);
    } else {
        for row in rows {
            let title = row.title();
            if row.hard_denied {
                add_item(
                    sub,
                    &title,
                    None,
                    "",
                    0,
                    Some("Always denied by Axle's built-in safety policy"),
                    ctrl,
                );
                continue;
            }
            let app_item = add_item(sub, &title, None, "", 0, None, ctrl);
            let _: () = msg_send![app_item, setEnabled: true];
            let app_sub = alloc_submenu(&row.app.name);

            let is_temp_full = row.temp_grant.is_some_and(|(m, _)| m == Mode::Full);
            let push_action = |actions: &mut Vec<AppMenuAction>, action: AppMenuAction| -> isize {
                let tag = APP_ACTION_TAG_BASE + actions.len() as isize;
                actions.push(action);
                tag
            };

            let tag_obs = push_action(
                &mut actions,
                AppMenuAction::SetMode {
                    app: row.app.clone(),
                    mode: Mode::Observe,
                },
            );
            let it_obs = add_item(
                app_sub,
                "Observe",
                Some(sel!(onAppTrustAction:)),
                "",
                tag_obs,
                Some("Read tree, capture, and OCR only (no clicks or typing)"),
                ctrl,
            );
            let _: () = msg_send![it_obs, setState: if row.mode == Mode::Observe && !is_temp_full { 1isize } else { 0isize }];

            let tag_click = push_action(
                &mut actions,
                AppMenuAction::SetMode {
                    app: row.app.clone(),
                    mode: Mode::Click,
                },
            );
            let it_click = add_item(
                app_sub,
                "Click",
                Some(sel!(onAppTrustAction:)),
                "",
                tag_click,
                Some("Allow clicking, pressing, focusing, and scrolling (no typing)"),
                ctrl,
            );
            let _: () = msg_send![it_click, setState: if row.mode == Mode::Click && !is_temp_full { 1isize } else { 0isize }];

            let tag_full = push_action(
                &mut actions,
                AppMenuAction::SetMode {
                    app: row.app.clone(),
                    mode: Mode::Full,
                },
            );
            let it_full = add_item(
                app_sub,
                "Full",
                Some(sel!(onAppTrustAction:)),
                "",
                tag_full,
                Some("Allow full control (clicking, typing, shortcuts, menus)"),
                ctrl,
            );
            let _: () = msg_send![it_full, setState: if row.mode == Mode::Full && !is_temp_full { 1isize } else { 0isize }];

            let tag_temp =
                push_action(&mut actions, AppMenuAction::TempFull30m { app: row.app.clone() });
            let it_temp = add_item(
                app_sub,
                "Temp 30m Full",
                Some(sel!(onAppTrustAction:)),
                "",
                tag_temp,
                Some("Grant temporary Full mode for 30 minutes (memory only)"),
                ctrl,
            );
            let _: () = msg_send![it_temp, setState: if is_temp_full { 1isize } else { 0isize }];

            add_separator(app_sub);
            let tag_ghost =
                push_action(&mut actions, AppMenuAction::MoveToGhost { app: row.app.clone() });
            let it_ghost = add_item(
                app_sub,
                "Move to Ghost Display",
                Some(sel!(onAppTrustAction:)),
                "",
                tag_ghost,
                Some("Move this app's front window onto Axle's off-screen Ghost Display"),
                ctrl,
            );
            let _: () = msg_send![it_ghost, setEnabled: row.can_move_to_ghost()];

            let _: () = msg_send![app_item, setSubmenu: app_sub];
            let _: () = msg_send![app_sub, release];
        }
    }
    *APP_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()) = actions;
}

unsafe fn populate_ghost_submenu_on_main(sub: *mut AnyObject, ctrl: *mut AnyObject, st: &MenuStatus) {
    let _: () = msg_send![sub, removeAllItems];
    let (displays, windows, summary) = if st.ghost_displays > 0 {
        let gs = ghost_display::status();
        let d = gs.displays.len();
        let w = gs.attached.len();
        let text = format!(
            "{d} Ghost Display{} · {w} window{} attached",
            if d == 1 { "" } else { "s" },
            if w == 1 { "" } else { "s" }
        );
        (d, w, text)
    } else {
        (0, 0, "No Ghost Display active".to_string())
    };

    add_item(sub, &summary, None, "", 0, None, ctrl);
    add_separator(sub);

    let pip_avail = menubar_hooks::pip_available();
    let pip_open = menubar_hooks::is_pip_open();
    let pip_item = add_item(
        sub,
        "Peek Ghost Display (Live PiP)",
        Some(sel!(peekGhostPip:)),
        "",
        0,
        Some("Toggle floating Picture-in-Picture live preview of the Ghost Display"),
        ctrl,
    );
    let _: () = msg_send![pip_item, setState: if pip_open { 1isize } else { 0isize }];
    let _: () = msg_send![pip_item, setEnabled: pip_avail];

    let pull_item = add_item(
        sub,
        "Pull All Windows to Main",
        Some(sel!(pullGhostWindows:)),
        "",
        0,
        Some("Restore every window from Ghost Display back to its original monitor"),
        ctrl,
    );
    let _: () = msg_send![pull_item, setEnabled: windows > 0];

    let destroy_item = add_item(
        sub,
        "Destroy Ghost Display",
        Some(sel!(destroyGhostDisplay:)),
        "",
        0,
        Some("Restore all attached windows first, then remove the virtual display"),
        ctrl,
    );
    let _: () = msg_send![destroy_item, setEnabled: displays > 0];
}

unsafe fn populate_workflows_submenu_on_main(sub: *mut AnyObject, ctrl: *mut AnyObject) {
    let _: () = msg_send![sub, removeAllItems];
    let rec_avail = menubar_hooks::recorder_available();
    if menubar_hooks::is_recording() {
        let count = menubar_hooks::recorded_count();
        let label = format!(
            "Stop & Save Skill ({count} step{})",
            if count == 1 { "" } else { "s" }
        );
        add_item(
            sub,
            &label,
            Some(sel!(stopSaveRecording:)),
            "",
            0,
            Some("Stop Watch Me recording and save replay.js + SKILL.md"),
            ctrl,
        );
        add_item(
            sub,
            "Cancel Recording",
            Some(sel!(cancelRecording:)),
            "",
            0,
            Some("Discard current workflow recording without saving"),
            ctrl,
        );
    } else {
        let start_item = add_item(
            sub,
            "Start Recording Workflow…",
            Some(sel!(startRecording:)),
            "",
            0,
            Some("Record clicks and actions passively (never records passwords or raw keystrokes)"),
            ctrl,
        );
        let _: () = msg_send![start_item, setEnabled: rec_avail];
    }

    add_separator(sub);
    let saved = menubar_hooks::list_recordings();
    let mut paths = Vec::with_capacity(saved.len());
    if saved.is_empty() {
        add_item(sub, "No saved recordings yet", None, "", 0, None, ctrl);
    } else {
        for item in saved {
            let tag = RECORDING_TAG_BASE + paths.len() as isize;
            let title = match &item.subtitle {
                Some(s) => format!("{} ({s})", axle_core::serialize::clip(&item.name, 28)),
                None => axle_core::serialize::clip(&item.name, 34),
            };
            paths.push(item.path);
            add_item(
                sub,
                &title,
                Some(sel!(openRecording:)),
                "",
                tag,
                Some("Reveal saved workflow recording in Finder"),
                ctrl,
            );
        }
    }
    *RECORDING_PATHS.lock().unwrap_or_else(|e| e.into_inner()) = paths;

    add_separator(sub);
    add_item(
        sub,
        "Open Recordings Folder…",
        Some(sel!(openRecordingsDir:)),
        "",
        0,
        Some("Reveal ~/Library/Application Support/axle/recordings in Finder"),
        ctrl,
    );
}

unsafe fn populate_watchers_submenu_on_main(sub: *mut AnyObject, ctrl: *mut AnyObject) -> usize {
    let _: () = msg_send![sub, removeAllItems];
    let watchers = menubar_hooks::active_watchers();
    let count = watchers.len();
    if watchers.is_empty() {
        add_item(sub, "No active watchers", None, "", 0, None, ctrl);
    } else {
        for w in &watchers {
            let line = axle_core::serialize::clip(&w.label, 48);
            add_item(sub, &line, None, "", 0, None, ctrl);
        }
    }
    add_separator(sub);
    let cancel_item = add_item(
        sub,
        "Cancel All Watchers",
        Some(sel!(cancelAllWatchers:)),
        "",
        0,
        Some("Cancel every active reactive watcher immediately"),
        ctrl,
    );
    let _: () = msg_send![cancel_item, setEnabled: count > 0];
    count
}

unsafe fn sync_menu_on_main(menu: *mut AnyObject) {
    if menu.is_null() || menu != MENU.load(Ordering::SeqCst) {
        return;
    }
    let ctrl = controller();
    let mut st = current_status();

    let status_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_STATUS];
    if !status_item.is_null() {
        let line = st.status_line();
        let _: () = msg_send![status_item, setTitle: ns(&line)];
        let _: () = msg_send![status_item, setEnabled: false];
    }

    let pause_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_PAUSE];
    if !pause_item.is_null() {
        let _: () = msg_send![pause_item, setTitle: ns(st.pause_item_title())];
        let _: () = msg_send![pause_item, setEnabled: st.can_pause()];
    }

    let stop_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_STOP];
    if !stop_item.is_null() {
        let _: () = msg_send![stop_item, setEnabled: st.is_active()];
    }

    let bg_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_MODE_BG];
    if !bg_item.is_null() {
        let state: isize = if st.use_mode == UseMode::Background { 1 } else { 0 };
        let _: () = msg_send![bg_item, setState: state];
    }

    let front_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_MODE_FRONT];
    if !front_item.is_null() {
        let state: isize = if st.use_mode == UseMode::Front { 1 } else { 0 };
        let _: () = msg_send![front_item, setState: state];
    }

    let smart_ptr_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SMART_BG_PTR];
    if !smart_ptr_item.is_null() {
        let state: isize = if st.smart_bg_pointer { 1 } else { 0 };
        let _: () = msg_send![smart_ptr_item, setState: state];
    }

    let ov_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_OVERLAY_NARRATION];
    if !ov_item.is_null() {
        let _: () = msg_send![ov_item, setState: st.cursor_narration_state()];
    }

    let glow_item: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SCREEN_GLOW];
    if !glow_item.is_null() {
        let state: isize = if prefs::get().screen_glow { 1 } else { 0 };
        let _: () = msg_send![glow_item, setState: state];
    }

    // Dynamic submenus populated fresh on menu open.
    let apps_parent: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SUBMENU_APPS];
    if !apps_parent.is_null() {
        let sub: *mut AnyObject = msg_send![apps_parent, submenu];
        if !sub.is_null() {
            populate_apps_submenu_on_main(sub, ctrl);
        }
    }

    let ghost_parent: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SUBMENU_GHOST];
    if !ghost_parent.is_null() {
        let sub: *mut AnyObject = msg_send![ghost_parent, submenu];
        if !sub.is_null() {
            populate_ghost_submenu_on_main(sub, ctrl, &st);
        }
    }

    let wf_parent: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SUBMENU_WORKFLOWS];
    if !wf_parent.is_null() {
        let sub: *mut AnyObject = msg_send![wf_parent, submenu];
        if !sub.is_null() {
            populate_workflows_submenu_on_main(sub, ctrl);
        }
    }

    let watchers_parent: *mut AnyObject = msg_send![menu, itemWithTag: TAG_SUBMENU_WATCHERS];
    if !watchers_parent.is_null() {
        let sub: *mut AnyObject = msg_send![watchers_parent, submenu];
        if !sub.is_null() {
            st.watchers_active = populate_watchers_submenu_on_main(sub, ctrl);
        }
        let title = st.watchers_submenu_title();
        let _: () = msg_send![watchers_parent, setTitle: ns(&title)];
    }

    refresh_button_on_main();
}

// ---------- Objective-C delegate & action handlers ----------

unsafe extern "C-unwind" fn on_menu_needs_update(
    _this: *mut AnyObject,
    _sel: Sel,
    menu: *mut AnyObject,
) {
    unsafe { sync_menu_on_main(menu) };
}

unsafe extern "C-unwind" fn on_toggle_pause(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let _ = stop::toggle_pause();
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_stop_action(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    stop::request("menubar stop");
    // Run potentially blocking Ghost Display / stream / watcher cleanup off the main thread.
    std::thread::spawn(|| {
        let _ = ghost_display::restore_all_on_stop("menubar stop");
        stream_watch::stop_all();
        let _ = menubar_hooks::cancel_all_watchers();
    });
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_select_background(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    if let Err(e) = prefs::set_use_mode(UseMode::Background) {
        logf!("menubar: failed to save Background Use mode: {e}");
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_select_front(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    if let Err(e) = prefs::set_use_mode(UseMode::Front) {
        logf!("menubar: failed to save Front Use mode: {e}");
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_toggle_smart_bg_pointer(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    let next = !prefs::get().smart_bg_pointer;
    if let Err(e) = prefs::set_smart_bg_pointer(next) {
        logf!("menubar: failed to save smart_bg_pointer={next}: {e}");
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_toggle_overlay_narration(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    let p = prefs::get();
    let next = !(p.cursor_overlay && p.live_narration);
    if let Err(e) = prefs::set_cursor_and_narration(next) {
        logf!("menubar: failed to save cursor/narration={next}: {e}");
    }
    if !next {
        overlay::hide_cursor_on_main();
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_toggle_screen_glow(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    let next = !prefs::get().screen_glow;
    if let Err(e) = prefs::set_screen_glow(next) {
        logf!("menubar: failed to save screen_glow={next}: {e}");
    }
    if !next {
        overlay::hide_glow_on_main();
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_app_trust_action(
    _this: *mut AnyObject,
    _sel: Sel,
    sender: *mut AnyObject,
) {
    let tag: isize = unsafe { msg_send![sender, tag] };
    if tag < APP_ACTION_TAG_BASE {
        return;
    }
    let idx = (tag - APP_ACTION_TAG_BASE) as usize;
    let action = {
        let g = APP_ACTIONS.lock().unwrap_or_else(|e| e.into_inner());
        g.get(idx).cloned()
    };
    let Some(action) = action else { return };
    match action {
        AppMenuAction::SetMode { app, mode } => {
            if let Err(e) = policy::set_app_mode_human(&app, mode) {
                logf!("menubar: failed to set {} to {}: {e}", app.name, mode.as_str());
            }
        }
        AppMenuAction::TempFull30m { app } => {
            if policy::grant_session_with_ttl(&app, Mode::Full, policy::SESSION_GRANT) {
                logf!("menubar: granted {} Temp 30m Full", app.name);
            } else {
                logf!("menubar: refused Temp 30m Full for {}", app.name);
            }
        }
        AppMenuAction::MoveToGhost { app } => {
            std::thread::spawn(move || {
                match menubar_hooks::move_app_to_ghost(app) {
                    Ok(msg) => logf!("menubar: {msg}"),
                    Err(e) => logf!("menubar: Move to Ghost Display failed: {e}"),
                }
                if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
                    on_main(Box::new(|| unsafe { refresh_button_on_main() }));
                }
            });
        }
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_peek_ghost_pip(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    menubar_hooks::toggle_pip();
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_pull_ghost_windows(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    std::thread::spawn(|| {
        let _ = menubar_hooks::pull_all_to_main();
        if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
            on_main(Box::new(|| unsafe { refresh_button_on_main() }));
        }
    });
}

unsafe extern "C-unwind" fn on_destroy_ghost(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    std::thread::spawn(|| {
        let _ = menubar_hooks::destroy_all_ghost();
        if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
            on_main(Box::new(|| unsafe { refresh_button_on_main() }));
        }
    });
}

unsafe extern "C-unwind" fn on_start_recording(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    if let Err(e) = menubar_hooks::start_recording() {
        logf!("menubar: start recording failed: {e}");
    }
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_stop_save_recording(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    std::thread::spawn(|| {
        match menubar_hooks::stop_and_save_recording() {
            Ok(name) => logf!("menubar: saved workflow recording {name}"),
            Err(e) => logf!("menubar: stop & save recording failed: {e}"),
        }
        if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
            on_main(Box::new(|| unsafe { refresh_button_on_main() }));
        }
    });
}

unsafe extern "C-unwind" fn on_cancel_recording(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    menubar_hooks::cancel_recording();
    unsafe { refresh_button_on_main() };
}

unsafe extern "C-unwind" fn on_open_recording(_this: *mut AnyObject, _sel: Sel, sender: *mut AnyObject) {
    let tag: isize = unsafe { msg_send![sender, tag] };
    if tag < RECORDING_TAG_BASE {
        return;
    }
    let idx = (tag - RECORDING_TAG_BASE) as usize;
    let path = {
        let g = RECORDING_PATHS.lock().unwrap_or_else(|e| e.into_inner());
        g.get(idx).cloned()
    };
    if let Some(p) = path {
        let _ = Command::new("/usr/bin/open").arg(p).spawn();
    }
}

unsafe extern "C-unwind" fn on_open_recordings_dir(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    let dir = menubar_hooks::recordings_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = Command::new("/usr/bin/open").arg(dir).spawn();
}

unsafe extern "C-unwind" fn on_cancel_all_watchers(
    _this: *mut AnyObject,
    _sel: Sel,
    _sender: *mut AnyObject,
) {
    std::thread::spawn(|| {
        let n = menubar_hooks::cancel_all_watchers();
        logf!("menubar: cancelled {n} watcher(s)");
        if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
            on_main(Box::new(|| unsafe { refresh_button_on_main() }));
        }
    });
}

unsafe extern "C-unwind" fn on_open_policy(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let p = policy::path();
    let target = if p.exists() {
        p
    } else {
        let dir = axle_proto::paths::support_dir();
        let _ = std::fs::create_dir_all(&dir);
        dir
    };
    let _ = Command::new("/usr/bin/open").arg(target).spawn();
}

unsafe extern "C-unwind" fn on_open_logs(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let dir = axle_proto::paths::log_dir();
    let _ = std::fs::create_dir_all(&dir);
    let _ = Command::new("/usr/bin/open").arg(dir).spawn();
}

unsafe extern "C-unwind" fn on_quit_axle(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    shutdown::spawn_clean_shutdown("menubar quit");
}

fn controller() -> *mut AnyObject {
    static CTRL: OnceLock<usize> = OnceLock::new();
    *CTRL.get_or_init(|| {
        let cls: &'static AnyClass =
            match ClassBuilder::new(c"AxleMenuBarController", class(c"NSObject")) {
                Some(mut b) => {
                    type ActionFn = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject);
                    unsafe {
                        b.add_method(sel!(menuNeedsUpdate:), on_menu_needs_update as ActionFn);
                        b.add_method(sel!(togglePause:), on_toggle_pause as ActionFn);
                        b.add_method(sel!(stopAction:), on_stop_action as ActionFn);
                        b.add_method(sel!(selectBackground:), on_select_background as ActionFn);
                        b.add_method(sel!(selectFront:), on_select_front as ActionFn);
                        b.add_method(
                            sel!(toggleSmartBgPointer:),
                            on_toggle_smart_bg_pointer as ActionFn,
                        );
                        b.add_method(
                            sel!(toggleOverlayNarration:),
                            on_toggle_overlay_narration as ActionFn,
                        );
                        b.add_method(sel!(toggleScreenGlow:), on_toggle_screen_glow as ActionFn);
                        b.add_method(sel!(onAppTrustAction:), on_app_trust_action as ActionFn);
                        b.add_method(sel!(peekGhostPip:), on_peek_ghost_pip as ActionFn);
                        b.add_method(sel!(pullGhostWindows:), on_pull_ghost_windows as ActionFn);
                        b.add_method(sel!(destroyGhostDisplay:), on_destroy_ghost as ActionFn);
                        b.add_method(sel!(startRecording:), on_start_recording as ActionFn);
                        b.add_method(sel!(stopSaveRecording:), on_stop_save_recording as ActionFn);
                        b.add_method(sel!(cancelRecording:), on_cancel_recording as ActionFn);
                        b.add_method(sel!(openRecording:), on_open_recording as ActionFn);
                        b.add_method(sel!(openRecordingsDir:), on_open_recordings_dir as ActionFn);
                        b.add_method(sel!(cancelAllWatchers:), on_cancel_all_watchers as ActionFn);
                        b.add_method(sel!(openPolicy:), on_open_policy as ActionFn);
                        b.add_method(sel!(openLogs:), on_open_logs as ActionFn);
                        b.add_method(sel!(quitAxle:), on_quit_axle as ActionFn);
                    }
                    b.register()
                }
                None => class(c"AxleMenuBarController"),
            };
        let obj: *mut AnyObject = unsafe { msg_send![cls, new] };
        obj as usize
    }) as *mut AnyObject
}

unsafe fn alloc_submenu(title: &str) -> *mut AnyObject {
    let sub: *mut AnyObject = msg_send![class(c"NSMenu"), alloc];
    let sub: *mut AnyObject = msg_send![sub, initWithTitle: ns(title)];
    let _: () = msg_send![sub, setAutoenablesItems: false];
    sub
}

unsafe fn add_submenu_holder(menu: *mut AnyObject, title: &str, tag: isize, ctrl: *mut AnyObject) {
    let item = add_item(menu, title, None, "", tag, None, ctrl);
    let _: () = msg_send![item, setEnabled: true];
    let sub = alloc_submenu(title);
    let _: () = msg_send![item, setSubmenu: sub];
    let _: () = msg_send![sub, release];
}

unsafe fn add_item(
    menu: *mut AnyObject,
    title: &str,
    action: Option<Sel>,
    key_equiv: &str,
    tag: isize,
    tooltip: Option<&str>,
    target: *mut AnyObject,
) -> *mut AnyObject {
    let item: *mut AnyObject = msg_send![class(c"NSMenuItem"), alloc];
    let item: *mut AnyObject =
        msg_send![item, initWithTitle: ns(title), action: action, keyEquivalent: ns(key_equiv)];
    if action.is_some() {
        let _: () = msg_send![item, setTarget: target];
    } else {
        let _: () = msg_send![item, setEnabled: false];
    }
    if tag != 0 {
        let _: () = msg_send![item, setTag: tag];
    }
    if let Some(tip) = tooltip {
        let _: () = msg_send![item, setToolTip: ns(tip)];
    }
    let _: () = msg_send![menu, addItem: item];
    let _: () = msg_send![item, release];
    item
}

unsafe fn add_separator(menu: *mut AnyObject) {
    let sep: *mut AnyObject = msg_send![class(c"NSMenuItem"), separatorItem];
    let _: () = msg_send![menu, addItem: sep];
}

// ---------- public lifecycle & activity hooks ----------

/// Mount the native `NSStatusBar` icon and organized dropdown `NSMenu` (must be called on main thread).
pub fn install_on_main() {
    if menubar_disabled() {
        logf!("menubar: disabled via AXLE_NO_MENUBAR");
        return;
    }
    if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
        return;
    }
    unsafe {
        let bar: *mut AnyObject = msg_send![class(c"NSStatusBar"), systemStatusBar];
        if bar.is_null() {
            return;
        }
        let item: *mut AnyObject = msg_send![bar, statusItemWithLength: NS_VARIABLE_STATUS_ITEM_LENGTH];
        if item.is_null() {
            return;
        }
        let _: *mut AnyObject = msg_send![item, retain];

        let idle_img = build_template_nsimage(false);
        let acting_img = build_template_nsimage(true);
        ICON_IDLE.store(idle_img, Ordering::SeqCst);
        ICON_ACTING.store(acting_img, Ordering::SeqCst);

        let ctrl = controller();
        let menu: *mut AnyObject = msg_send![class(c"NSMenu"), alloc];
        let menu: *mut AnyObject = msg_send![menu, initWithTitle: ns("Axle")];
        let _: () = msg_send![menu, setAutoenablesItems: false];
        let _: () = msg_send![menu, setDelegate: ctrl];

        // 1. Live status & action controls
        add_item(menu, "Axle · Idle", None, "", TAG_STATUS, None, ctrl);
        let pause_item = add_item(
            menu,
            "Pause Action",
            Some(sel!(togglePause:)),
            "",
            TAG_PAUSE,
            Some("Pause or resume the running action batch so you can take over"),
            ctrl,
        );
        let _: () = msg_send![pause_item, setEnabled: false];
        let stop_item = add_item(
            menu,
            "Stop Action (Esc)",
            Some(sel!(stopAction:)),
            "",
            TAG_STOP,
            Some("Stop the running batch or script immediately"),
            ctrl,
        );
        let _: () = msg_send![stop_item, setEnabled: false];

        // 2. Mode & visual/pointer toggles
        add_separator(menu);
        add_item(
            menu,
            UseMode::Background.label(),
            Some(sel!(selectBackground:)),
            "",
            TAG_MODE_BG,
            Some("Keep focus on your work; idle-guarded fallback"),
            ctrl,
        );
        add_item(
            menu,
            UseMode::Front.label(),
            Some(sel!(selectFront:)),
            "",
            TAG_MODE_FRONT,
            Some("Let Axle bring target apps forward directly"),
            ctrl,
        );
        add_item(
            menu,
            "Smart Background Pointer (S9b)",
            Some(sel!(toggleSmartBgPointer:)),
            "",
            TAG_SMART_BG_PTR,
            Some("Opt-in signed background clicks and Ghost Display pointer routing"),
            ctrl,
        );
        add_item(
            menu,
            "Show Cursor & Live Narration",
            Some(sel!(toggleOverlayNarration:)),
            "",
            TAG_OVERLAY_NARRATION,
            Some("Show Axle's virtual cursor and live step narration while acting"),
            ctrl,
        );
        add_item(
            menu,
            "Screen Edge Glow",
            Some(sel!(toggleScreenGlow:)),
            "",
            TAG_SCREEN_GLOW,
            Some("Pulse a subtle colored border around the screen while Axle is acting"),
            ctrl,
        );

        // 3. Organized dynamic submenus
        add_separator(menu);
        add_submenu_holder(menu, "Apps & Trust", TAG_SUBMENU_APPS, ctrl);
        add_submenu_holder(menu, "Ghost Display", TAG_SUBMENU_GHOST, ctrl);
        add_submenu_holder(menu, "Workflows (Watch Me)", TAG_SUBMENU_WORKFLOWS, ctrl);
        add_submenu_holder(menu, "Watchers (0 active)", TAG_SUBMENU_WATCHERS, ctrl);

        // 4. Policy, logs & clean quit
        add_separator(menu);
        add_item(
            menu,
            "Open Policy File…",
            Some(sel!(openPolicy:)),
            "",
            0,
            Some("Open Axle's policy.json allowlist file"),
            ctrl,
        );
        add_item(
            menu,
            "Open Logs Folder…",
            Some(sel!(openLogs:)),
            "",
            0,
            Some("Reveal ~/Library/Logs/axle in Finder"),
            ctrl,
        );
        add_separator(menu);
        add_item(
            menu,
            "Quit Axle",
            Some(sel!(quitAxle:)),
            "q",
            0,
            Some("Cleanly stop Axle.app (restores Ghost Displays and active leases)"),
            ctrl,
        );

        let _: () = msg_send![item, setMenu: menu];
        STATUS_ITEM.store(item, Ordering::SeqCst);
        MENU.store(menu, Ordering::SeqCst);
        sync_menu_on_main(menu);
        logf!("menubar: NSStatusBar icon mounted");
    }
}

/// Remove the `NSStatusItem` cleanly on shutdown (must be called on main thread).
pub fn teardown_on_main() {
    APP_ACTIONS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    RECORDING_PATHS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let item = STATUS_ITEM.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let menu = MENU.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let idle = ICON_IDLE.swap(std::ptr::null_mut(), Ordering::SeqCst);
    let acting = ICON_ACTING.swap(std::ptr::null_mut(), Ordering::SeqCst);
    unsafe {
        if !item.is_null() {
            let bar: *mut AnyObject = msg_send![class(c"NSStatusBar"), systemStatusBar];
            if !bar.is_null() {
                let _: () = msg_send![bar, removeStatusItem: item];
            }
            let _: () = msg_send![item, release];
        }
        if !menu.is_null() {
            let _: () = msg_send![menu, release];
        }
        if !idle.is_null() {
            let _: () = msg_send![idle, release];
        }
        if !acting.is_null() {
            let _: () = msg_send![acting, release];
        }
    }
}

/// Update active batch app name (`Some("TextEdit")` on batch begin, `None` on batch end).
pub fn set_acting(app: Option<&str>) {
    {
        let mut a = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
        a.acting_app = app.map(str::to_string);
        if app.is_none() {
            a.step_narration = None;
            a.paused = false;
        }
    }
    if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
        on_main(Box::new(|| unsafe { refresh_button_on_main() }));
    }
}

/// Update script-armed state (`true` on `script_begin`, `false` on `script_end` / lease lapse).
pub fn set_script_armed(armed: bool) {
    {
        let mut a = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
        a.script_armed = armed;
    }
    if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
        on_main(Box::new(|| unsafe { refresh_button_on_main() }));
    }
}

/// Update paused state reflected in the Menu Bar header and Pause/Resume toggle item.
/// Never latches `paused = true` while idle (`acting_app.is_none()`).
pub fn set_paused(paused: bool) {
    {
        let mut a = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
        a.paused = paused && a.acting_app.is_some();
    }
    if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
        on_main(Box::new(|| unsafe { refresh_button_on_main() }));
    }
}

/// Update live current step narration shown in the Menu Bar status header.
pub fn set_step_narration(narration: Option<&str>) {
    {
        let mut a = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
        a.step_narration = narration.map(str::to_string);
    }
    refresh_status();
}

/// Refresh the Menu Bar icon badge, tooltip, and top status header from any thread
/// (instant no-op when the Menu Bar status item is not installed, e.g. in headless tests).
pub fn refresh_status() {
    if !STATUS_ITEM.load(Ordering::SeqCst).is_null() {
        on_main(Box::new(|| unsafe { refresh_button_on_main() }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axle_core::Rect;
    use axle_proto::AppWindow;

    fn base_status() -> MenuStatus {
        MenuStatus {
            acting_app: None,
            script_armed: false,
            paused: false,
            step_narration: None,
            ghost_displays: 0,
            ghost_windows: 0,
            watchers_active: 0,
            recording_steps: None,
            use_mode: UseMode::Background,
            cursor_overlay: true,
            live_narration: true,
            smart_bg_pointer: false,
        }
    }

    #[test]
    fn menu_status_formats_idle_acting_narration_paused_recording_and_ghost() {
        let idle = base_status();
        assert!(!idle.is_active());
        assert!(!idle.can_pause());
        assert_eq!(idle.pause_item_title(), "Pause Action");
        assert_eq!(idle.cursor_narration_state(), 1);
        assert_eq!(idle.status_line(), "Axle · Idle");
        assert_eq!(idle.button_tooltip(), "Axle — Background Use");
        assert_eq!(idle.watchers_submenu_title(), "Watchers (0 active)");

        let acting = MenuStatus {
            acting_app: Some("TextEdit".into()),
            use_mode: UseMode::Front,
            ..base_status()
        };
        assert!(acting.is_active());
        assert!(acting.can_pause());
        assert_eq!(acting.status_line(), "Axle · Acting on TextEdit…");
        assert_eq!(acting.button_tooltip(), "Axle — Acting on TextEdit (Front Use)");

        let narrated = MenuStatus {
            acting_app: Some("TextEdit".into()),
            step_narration: Some("Clicking \"Save\" (2/4)".into()),
            ..base_status()
        };
        assert_eq!(
            narrated.status_line(),
            "Axle · Clicking \"Save\" (2/4) · TextEdit"
        );

        // When live_narration is disabled, Menu Bar header suppresses step narration too.
        let narration_off = MenuStatus {
            acting_app: Some("TextEdit".into()),
            step_narration: Some("Clicking \"Save\" (2/4)".into()),
            live_narration: false,
            ..base_status()
        };
        assert_eq!(narration_off.status_line(), "Axle · Acting on TextEdit…");

        // Even if a stale paused bit were set while idle, idle status never sticks on PAUSED.
        let idle_stale_pause = MenuStatus {
            paused: true,
            ..base_status()
        };
        assert_eq!(idle_stale_pause.status_line(), "Axle · Idle");
        assert_eq!(idle_stale_pause.button_tooltip(), "Axle — Background Use");

        let paused = MenuStatus {
            acting_app: Some("TextEdit".into()),
            paused: true,
            step_narration: Some("Clicking \"Save\" (2/4)".into()),
            ..base_status()
        };
        assert_eq!(paused.pause_item_title(), "Resume Action");
        assert_eq!(paused.status_line(), "Axle · PAUSED on TextEdit");
        assert!(paused.button_tooltip().contains("PAUSED on TextEdit"));

        let ghost = MenuStatus {
            acting_app: Some("Finder".into()),
            ghost_displays: 1,
            ghost_windows: 2,
            cursor_overlay: false,
            live_narration: true,
            ..base_status()
        };
        assert_eq!(ghost.cursor_narration_state(), -1);
        assert_eq!(ghost.status_line(), "Axle · Acting on Finder… · Ghost (2 win)");

        let script = MenuStatus {
            script_armed: true,
            ghost_displays: 1,
            watchers_active: 3,
            cursor_overlay: false,
            live_narration: false,
            ..base_status()
        };
        assert!(script.is_active());
        assert_eq!(script.cursor_narration_state(), 0);
        assert_eq!(script.watchers_submenu_title(), "Watchers (3 active)");
        assert_eq!(script.status_line(), "Axle · Script Active… · Ghost Display (1)");

        let rec = MenuStatus {
            recording_steps: Some(4),
            ..base_status()
        };
        assert!(rec.has_icon_badge());
        assert_eq!(rec.status_line(), "Axle · Recording Workflow (4 steps)…");
    }

    #[test]
    fn app_trust_rows_format_hard_deny_temp_grants_and_ghost_eligibility() {
        assert_eq!(
            format_app_trust_title("System Settings", Mode::Deny, true, None),
            "System Settings — Always Denied"
        );
        assert_eq!(
            format_app_trust_title("TextEdit", Mode::Full, false, None),
            "TextEdit — Full"
        );
        assert_eq!(
            format_app_trust_title("TextEdit", Mode::Full, false, Some(Duration::from_secs(1700))),
            "TextEdit — Full (Temp 29m)"
        );

        let win = AppWindow {
            cg_window_id: 42,
            title: "Doc".into(),
            frame: Rect::new(0.0, 0.0, 800.0, 600.0),
            on_screen: true,
            display: 0,
        };
        let entries = vec![
            AppEntry {
                app: AppInfo {
                    name: "System Settings".into(),
                    pid: 10,
                    bundle_id: Some("com.apple.systempreferences".into()),
                },
                active: false,
                hidden: false,
                windows: vec![win.clone()],
                mode: "deny".into(),
            },
            AppEntry {
                app: AppInfo {
                    name: "Terminal".into(),
                    pid: 20,
                    bundle_id: Some("com.apple.Terminal".into()),
                },
                active: true,
                hidden: false,
                windows: vec![win.clone()],
                mode: "click".into(),
            },
            AppEntry {
                app: AppInfo {
                    name: "Safari".into(),
                    pid: 30,
                    bundle_id: Some("com.apple.Safari".into()),
                },
                active: false,
                hidden: false,
                windows: vec![win],
                mode: "observe".into(),
            },
        ];

        // Pure/hermetic resolver (never reads host policy.json or AXLE_POLICY).
        let rows = build_app_trust_rows_with(
            &entries,
            |info| axle_core::policy::decide(&policy::keys_of(info), None, &[]).0,
            |_| None,
        );
        assert_eq!(rows.len(), 3);
        // Active app sorted first; hard-denied sorted after normal apps.
        assert_eq!(rows[0].app.name, "Terminal");
        assert!(!rows[0].hard_denied);
        assert!(rows[0].can_move_to_ghost());
        assert_eq!(rows[1].app.name, "Safari");
        assert!(!rows[1].hard_denied);
        assert!(
            !rows[1].can_move_to_ghost(),
            "observe-only app cannot move to Ghost Display"
        );
        assert_eq!(rows[2].app.name, "System Settings");
        assert!(rows[2].hard_denied);
        assert_eq!(rows[2].mode, Mode::Deny);
        assert!(!rows[2].can_move_to_ghost());
        assert_eq!(rows[2].title(), "System Settings — Always Denied");
    }

    #[test]
    fn template_icon_renders_valid_36px_rgba_with_distinct_active_badge() {
        let idle = render_menubar_icon_rgba(false);
        let active = render_menubar_icon_rgba(true);
        assert_eq!(idle.len(), ICON_PX * ICON_PX * 4);
        assert_eq!(active.len(), ICON_PX * ICON_PX * 4);

        let alpha_sum = |buf: &[u8]| -> u64 { buf.iter().skip(3).step_by(4).map(|&a| a as u64).sum() };
        assert!(
            alpha_sum(&idle) > 20_000,
            "idle Swiss AX icon must have visible pixels"
        );
        assert!(
            alpha_sum(&active) > alpha_sum(&idle),
            "active icon should draw additional badge dot"
        );

        let diff_pixels: usize = idle
            .as_chunks::<4>()
            .0
            .iter()
            .zip(active.as_chunks::<4>().0.iter())
            .filter(|(a, b)| a[3] != b[3])
            .count();
        assert!(
            diff_pixels >= 25,
            "active badge must differ distinctly from idle icon ({diff_pixels} px)"
        );

        // Idle Swiss AX glyph must keep clean margin around all 4 canvas edges (no clipping).
        let alpha_at = |buf: &[u8], x: usize, y: usize| -> u8 { buf[(y * ICON_PX + x) * 4 + 3] };
        for i in 0..ICON_PX {
            assert_eq!(alpha_at(&idle, i, 0), 0, "top edge clipped at x={i}");
            assert_eq!(alpha_at(&idle, i, ICON_PX - 1), 0, "bottom edge clipped at x={i}");
            assert_eq!(alpha_at(&idle, 0, i), 0, "left edge clipped at y={i}");
            assert_eq!(alpha_at(&idle, ICON_PX - 1, i), 0, "right edge clipped at y={i}");
        }
        // Active dot sits in upper-right corner (top-down y ~ 4..5, x ~ 32).
        assert!(
            alpha_at(&active, 32, 4) > 200,
            "active badge center should be opaque in upper-right"
        );
        assert_eq!(
            alpha_at(&idle, 32, 4),
            0,
            "idle upper-right badge slot should stay clear"
        );
    }

    #[test]
    fn topbar_title_formats_idle_acting_paused_and_recording_states() {
        let mut st = MenuStatus {
            acting_app: None,
            script_armed: false,
            paused: false,
            step_narration: None,
            ghost_displays: 0,
            ghost_windows: 0,
            watchers_active: 0,
            recording_steps: None,
            use_mode: UseMode::Background,
            cursor_overlay: true,
            live_narration: true,
            smart_bg_pointer: true,
        };
        assert_eq!(st.topbar_title(), " BG");
        st.use_mode = UseMode::Front;
        assert_eq!(st.topbar_title(), " FG");
        st.acting_app = Some("TextEdit".into());
        st.step_narration = Some("Press Save (1/2)".into());
        assert_eq!(st.topbar_title(), " TextEdit · Press Save (1/2)");
        st.paused = true;
        assert_eq!(st.topbar_title(), " Paused · TextEdit");
        st.acting_app = None;
        st.paused = false;
        st.recording_steps = Some(4);
        assert_eq!(st.topbar_title(), " Rec (4)");
    }
}
