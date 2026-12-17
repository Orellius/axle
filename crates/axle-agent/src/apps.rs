//! Running apps, their windows (CGWindowList, front to back), displays, and `open`.

use std::process::Command;
use std::time::{Duration, Instant};

use axle_core::Rect;
use axle_proto::{AppEntry, AppInfo, AppWindow, AppsResult, Display, OpenParams, OpenResult};
use core_foundation::array::CFArray;
use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionAll,
    kCGWindowListOptionOnScreenOnly,
};
use objc2::msg_send;
use objc2::runtime::AnyObject;

use crate::ax::{app_info, class, frontmost_pid, resolve_app, CGRect};
use crate::policy;

/// One window from the window server, in front-to-back order.
#[derive(Clone, Debug)]
pub struct CgWin {
    pub id: u32,
    pub pid: i32,
    pub layer: i64,
    pub alpha: f64,
    pub on_screen: bool,
    /// Global points, top-left origin.
    pub frame: Rect,
    pub title: String,
}

fn dict_num(d: &CFDictionary<CFString, CFType>, k: &CFString) -> Option<f64> {
    d.find(k)
        .and_then(|v| v.downcast::<CFNumber>())
        .and_then(|n| n.to_f64())
}

/// All windows the window server knows (front to back). `on_screen_only` skips minimized and
/// other-Space windows.
pub fn window_list(on_screen_only: bool) -> Vec<CgWin> {
    let opt = if on_screen_only {
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements
    } else {
        kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements
    };
    let Some(arr) = copy_window_info(opt, kCGNullWindowID) else {
        return vec![];
    };
    let arr: CFArray<CFDictionary<CFString, CFType>> =
        unsafe { CFArray::wrap_under_get_rule(arr.as_concrete_TypeRef()) };
    let k_bounds = CFString::from_static_string("kCGWindowBounds");
    let k_x = CFString::from_static_string("X");
    let k_y = CFString::from_static_string("Y");
    let k_w = CFString::from_static_string("Width");
    let k_h = CFString::from_static_string("Height");
    let k_num = CFString::from_static_string("kCGWindowNumber");
    let k_pid = CFString::from_static_string("kCGWindowOwnerPID");
    let k_layer = CFString::from_static_string("kCGWindowLayer");
    let k_alpha = CFString::from_static_string("kCGWindowAlpha");
    let k_onscreen = CFString::from_static_string("kCGWindowIsOnscreen");
    let k_name = CFString::from_static_string("kCGWindowName");
    let mut out = Vec::with_capacity(arr.len() as usize);
    for d in arr.iter() {
        let bounds = d.find(&k_bounds).and_then(|v| v.downcast::<CFDictionary>());
        let frame = bounds
            .map(|b| {
                let b: CFDictionary<CFString, CFType> =
                    unsafe { CFDictionary::wrap_under_get_rule(b.as_concrete_TypeRef()) };
                Rect::new(
                    dict_num(&b, &k_x).unwrap_or(0.0),
                    dict_num(&b, &k_y).unwrap_or(0.0),
                    dict_num(&b, &k_w).unwrap_or(0.0),
                    dict_num(&b, &k_h).unwrap_or(0.0),
                )
            })
            .unwrap_or_default();
        out.push(CgWin {
            id: dict_num(&d, &k_num).unwrap_or(0.0) as u32,
            pid: dict_num(&d, &k_pid).unwrap_or(0.0) as i32,
            layer: dict_num(&d, &k_layer).unwrap_or(0.0) as i64,
            alpha: dict_num(&d, &k_alpha).unwrap_or(1.0),
            on_screen: d
                .find(&k_onscreen)
                .and_then(|v| v.downcast::<CFBoolean>())
                .map(bool::from)
                .unwrap_or(false),
            frame,
            title: d
                .find(&k_name)
                .and_then(|v| v.downcast::<CFString>())
                .map(|s| s.to_string())
                .unwrap_or_default(),
        });
    }
    out
}

/// Pure predicate: whether `win_id` is one of Axle's own click-through overlay windows
/// (Activity Pill or Virtual Cursor). Never matches `0` or Axle's Grant Prompt window.
pub(crate) fn is_ignored_overlay_window(win_id: u32, ignore_wins: &[u32]) -> bool {
    win_id != 0 && ignore_wins.contains(&win_id)
}

/// Pure predicate: whether an AX `hit_at` result belongs to a click-through Axle overlay that
/// `window_owner_at` must look straight through (while NEVER looking through Axle's level-8
/// Grant Prompt window).
pub(crate) fn should_ignore_ax_hit(hit: (i32, Option<u32>), own_pid: i32, ignore_wins: &[u32]) -> bool {
    hit.1.is_some_and(|id| is_ignored_overlay_window(id, ignore_wins))
        || (hit.0 == own_pid && hit.1.is_none())
}

/// The pid and window under a global point. Axle's own click-through overlays (`ignore_wins`:
/// Activity Pill + Virtual Cursor) are looked through; any other Axle window (the Grant Prompt,
/// or the Menu Bar item) counts as Axle's, so a click on it is refused.
pub fn window_owner_at(x: f64, y: f64, ignore_wins: &[u32]) -> Option<(i32, Option<u32>)> {
    let me = std::process::id() as i32;
    if let Some(hit) = crate::ax::hit_at(x, y) {
        if !should_ignore_ax_hit(hit, me, ignore_wins) {
            return Some(hit);
        }
    }
    let ds = displays();
    window_list(true)
        .into_iter()
        .filter(|w| {
            !is_ignored_overlay_window(w.id, ignore_wins) && w.alpha > 0.01 && !w.frame.is_empty()
        })
        .filter(|w| !(w.layer > 0 && ds.iter().any(|d| w.frame.near(&d.frame, 1.0))))
        .find(|w| {
            x >= w.frame.x && x < w.frame.x + w.frame.w && y >= w.frame.y && y < w.frame.y + w.frame.h
        })
        .map(|w| (w.pid, Some(w.id)))
}

/// Window levels up to this one hold real windows (floating panels at 3, modal panels at 8):
/// the model targets those by window id. Menus and Qt drop-downs sit at 101.
const POPUP_ABOVE_LAYER: i64 = 8;

/// The app's on-screen windows above the panel levels: menus, Qt drop-downs, tooltips. Not
/// floating or modal panels, and not full-screen overlays (a layer-25 window as big as a
/// display is no pop-up). Topmost first.
pub fn popups(pid: i32) -> Vec<CgWin> {
    let ds = displays();
    window_list(true)
        .into_iter()
        .filter(|w| w.pid == pid && w.layer > POPUP_ABOVE_LAYER && w.alpha > 0.01 && !w.frame.is_empty())
        .filter(|w| !ds.iter().any(|d| w.frame.near(&d.frame, 1.0)))
        .filter(|w| w.frame.w >= 8.0 && w.frame.h >= 8.0)
        .collect()
}

/// Is `id` one of the app's pop-ups right now.
pub fn is_popup_of(pid: i32, id: u32) -> bool {
    popups(pid).iter().any(|w| w.id == id)
}

pub fn displays() -> Vec<Display> {
    unsafe {
        let screens: *mut AnyObject = msg_send![class(c"NSScreen"), screens];
        let n: usize = msg_send![screens, count];
        let mut out = Vec::new();
        let mut main_h = 0.0;
        for i in 0..n {
            let s: *mut AnyObject = msg_send![screens, objectAtIndex: i];
            let f: CGRect = msg_send![s, frame];
            if i == 0 {
                main_h = f.size.height;
            }
            let scale: f64 = msg_send![s, backingScaleFactor];
            // Cocoa screens count from the bottom-left of the main screen; convert to top-left.
            let y = main_h - (f.origin.y + f.size.height);
            out.push(Display {
                index: i as u32,
                frame: Rect::new(f.origin.x, y, f.size.width, f.size.height),
                scale,
                main: i == 0,
            });
        }
        out
    }
}

fn display_of(r: &Rect, ds: &[Display]) -> u32 {
    let (cx, cy) = r.center();
    ds.iter()
        .find(|d| {
            cx >= d.frame.x
                && cx < d.frame.x + d.frame.w
                && cy >= d.frame.y
                && cy < d.frame.y + d.frame.h
        })
        .map_or(0, |d| d.index)
}

/// Pure predicate: skip off-screen windows of visible apps that are confirmed non-minimized and
/// belong to zero macOS Spaces (never-ordered-in AppKit backing windows). Fails open whenever
/// `minimized` or `space_count` is `None`.
pub(crate) fn is_ghost_unplaced_window(
    on_screen: bool,
    app_hidden: bool,
    minimized: Option<bool>,
    space_count: Option<usize>,
) -> bool {
    !on_screen && !app_hidden && minimized == Some(false) && space_count == Some(0)
}

/// Regular (Dock) apps with their layer-0 windows, filtering confirmed zero-Space ghost windows
/// via a lazy short-timeout AX check for non-denied apps.
pub fn apps() -> AppsResult {
    apps_with_options(true)
}

/// Like [`apps`], without issuing any Accessibility IPCs (safe to call on the AppKit main thread).
pub fn apps_without_ax() -> AppsResult {
    apps_with_options(false)
}

fn apps_with_options(probe_ax: bool) -> AppsResult {
    let ds = displays();
    let wins = window_list(false);
    let own_pid = std::process::id() as i32;
    let mut out = Vec::new();
    unsafe {
        let ws: *mut AnyObject = msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let list: *mut AnyObject = msg_send![ws, runningApplications];
        let n: usize = msg_send![list, count];
        for i in 0..n {
            let a: *mut AnyObject = msg_send![list, objectAtIndex: i];
            let policy_kind: isize = msg_send![a, activationPolicy];
            if policy_kind != 0 {
                continue;
            }
            let info = app_info(a);
            let active: bool = msg_send![a, isActive];
            let hidden: bool = msg_send![a, isHidden];
            let mode_val = policy::mode_for(&info);
            let allow_probe =
                probe_ax && mode_val != axle_core::policy::Mode::Deny && info.pid != own_pid;
            let mut minimized_cache: Option<std::collections::HashMap<u32, bool>> = None;
            let windows = wins
                .iter()
                .filter(|w| w.pid == info.pid && w.layer == 0 && w.frame.w >= 40.0 && w.frame.h >= 40.0)
                .filter(|w| {
                    if !allow_probe || w.on_screen || hidden {
                        return true;
                    }
                    let spaces = crate::bg_input::SkyLightSymbols::load().window_space_count(w.id);
                    if spaces != Some(0) {
                        return true;
                    }
                    let map =
                        minimized_cache.get_or_insert_with(|| crate::ax::minimized_windows(info.pid));
                    let minimized = map.get(&w.id).copied();
                    !is_ghost_unplaced_window(w.on_screen, hidden, minimized, spaces)
                })
                .map(|w| AppWindow {
                    cg_window_id: w.id,
                    title: w.title.clone(),
                    frame: w.frame,
                    on_screen: w.on_screen,
                    display: display_of(&w.frame, &ds),
                })
                .collect();
            let mode = mode_val.as_str().to_string();
            out.push(AppEntry {
                app: info,
                active,
                hidden,
                windows,
                mode,
            });
        }
    }
    AppsResult {
        apps: out,
        displays: ds,
        frontmost_pid: frontmost_pid(),
    }
}

/// Launch or reveal with LaunchServices (`open`), in the background unless `activate`.
/// The app LaunchServices would open `path` with (name and bundle id), if any.
pub fn default_handler(path: &str) -> Option<AppInfo> {
    unsafe {
        let url: *mut AnyObject = msg_send![class(c"NSURL"), fileURLWithPath: crate::ui::ns(path)];
        let ws: *mut AnyObject = msg_send![class(c"NSWorkspace"), sharedWorkspace];
        let app_url: *mut AnyObject = msg_send![ws, URLForApplicationToOpenURL: url];
        if app_url.is_null() {
            return None;
        }
        let bundle: *mut AnyObject = msg_send![class(c"NSBundle"), bundleWithURL: app_url];
        let bundle_id = if bundle.is_null() {
            None
        } else {
            crate::ax::nsstr(msg_send![bundle, bundleIdentifier])
        };
        let name = crate::ax::nsstr(msg_send![app_url, lastPathComponent]).unwrap_or_default();
        Some(AppInfo {
            name: name.trim_end_matches(".app").to_string(),
            pid: 0,
            bundle_id,
        })
    }
}

pub fn open(p: &OpenParams) -> Result<OpenResult, String> {
    let before = resolve_app(p.with.as_deref().unwrap_or(&p.what));
    let mut cmd = Command::new("/usr/bin/open");
    if !p.activate {
        cmd.arg("-g");
    }
    let looks_like_path = p.what.starts_with('/') || p.what.starts_with('~');
    let what = if let Some(rest) = p.what.strip_prefix("~/") {
        format!("{}/{}", std::env::var("HOME").unwrap_or_default(), rest)
    } else {
        p.what.clone()
    };
    if let Some(app) = &p.with {
        if app.contains('.') && !app.contains(' ') && !app.ends_with(".app") {
            cmd.args(["-b", app]);
        } else {
            cmd.args(["-a", app]);
        }
        cmd.arg(&what);
    } else if looks_like_path {
        cmd.arg(&what);
    } else if p.what.contains('.') && !p.what.contains(' ') && !p.what.ends_with(".app") {
        cmd.args(["-b", &p.what]);
    } else {
        cmd.args(["-a", &p.what]);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "open failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // Which app to wait for: `with`, an .app path's name, or an app name/bundle id. A document
    // or folder opened with its default app names none; LaunchServices picks it.
    let key = match &p.with {
        Some(w) => Some(w.clone()),
        None if p.what.trim_end_matches('/').ends_with(".app") => Some(
            p.what
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(&p.what)
                .trim_end_matches(".app")
                .to_string(),
        ),
        None if looks_like_path => None,
        None => Some(p.what.clone()),
    };
    let Some(key) = key else {
        std::thread::sleep(Duration::from_millis(300));
        return Ok(OpenResult {
            launched: false,
            app: AppInfo {
                name: String::new(),
                pid: 0,
                bundle_id: None,
            },
        });
    };
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(8) {
        if let Some(app) = resolve_app(&key) {
            return Ok(OpenResult {
                launched: before.is_none(),
                app,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("{key:?} did not appear within 8 s"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_windows_are_click_through_while_grant_prompt_stays_protected() {
        let own_pid = 4242;
        let pill_id = 7001;
        let cursor_id = 7002;
        let prompt_id = 7003;
        let target_pid = 9001;
        let target_win = 8001;
        let overlays = [pill_id, cursor_id];

        // Both Activity Pill and Virtual Cursor are ignored (zero self-occlusion).
        assert!(is_ignored_overlay_window(pill_id, &overlays));
        assert!(is_ignored_overlay_window(cursor_id, &overlays));
        assert!(should_ignore_ax_hit((own_pid, Some(pill_id)), own_pid, &overlays));
        assert!(should_ignore_ax_hit(
            (own_pid, Some(cursor_id)),
            own_pid,
            &overlays
        ));

        // Zero ID never matches (uninitialized window ID slot).
        assert!(!is_ignored_overlay_window(0, &[0, 0]));

        // Axle's Grant Prompt is NOT in `overlays` -> MUST NOT be ignored (M4 safety invariant!).
        assert!(!is_ignored_overlay_window(prompt_id, &overlays));
        assert!(!should_ignore_ax_hit(
            (own_pid, Some(prompt_id)),
            own_pid,
            &overlays
        ));

        // Target app window is never ignored.
        assert!(!is_ignored_overlay_window(target_win, &overlays));
        assert!(!should_ignore_ax_hit(
            (target_pid, Some(target_win)),
            own_pid,
            &overlays
        ));
    }

    #[test]
    fn ghost_unplaced_window_filter_skips_only_confirmed_zero_space_windows_and_fails_open() {
        assert!(is_ghost_unplaced_window(false, false, Some(false), Some(0)));
        assert!(!is_ghost_unplaced_window(true, false, Some(false), Some(0)));
        assert!(!is_ghost_unplaced_window(false, true, Some(false), Some(0)));
        assert!(!is_ghost_unplaced_window(false, false, Some(true), Some(0)));
        assert!(!is_ghost_unplaced_window(false, false, None, Some(0)));
        assert!(!is_ghost_unplaced_window(false, false, Some(false), None));
        assert!(!is_ghost_unplaced_window(false, false, Some(false), Some(1)));
    }
}
