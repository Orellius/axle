//! Synthetic input.
//!
//! Primary background delivery uses `bg_input` (`SLEventPostToPid` + `CGEventSetWindowLocation` +
//! `WindowKeyScope` + `ActivationLease::suppress_for_background`, decision 0005).
//! Keystrokes posted via `post_pid` prefer `SLEventPostToPid` with automatic fallback to
//! `CGEventPostToPid`.
//!
//! When background input is unavailable or explicitly overridden (`front: true` / remote sheet),
//! `Foreground` acquires an idle-gated `ActivationLease` (`UserIdleGuard` refuses if the user is
//! actively typing or mousing), activates the target once per batch, and on `Drop` releases any
//! held button/modifier, restores the user's frontmost app, and warps the cursor back. A HID
//! click fires only when the window under the point belongs to the target
//! (`axle_core::input::hid_click_allowed`).

use std::time::{Duration, Instant};

use axle_proto::Button;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint as CgPoint;
use objc2::msg_send;

use crate::apps::window_owner_at;
use crate::ax::{app_element, attr_bool, frontmost_pid, perform, running_app, set_bool, Ax};
use crate::bg_input::{
    ActivationLease, AppKitActivationBackend, BgInputError, SkyLightSymbols, UserIdleGuard,
};
use crate::logf;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventPostToPid(pid: i32, e: *mut std::ffi::c_void);
    fn CGEventSourceFlagsState(state_id: i32) -> u64;
    fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
    fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
}

/// Hardware HID state ID (`kCGEventSourceStateHIDSystemState = 1`): reflects physical user
/// hardware keys/buttons, unaffected by Axle's `CGEventSourceStateID::Private` synthetic posts.
const K_CG_EVENT_SOURCE_STATE_HID: i32 = 1;

/// Query physical hardware HID modifier keys and mouse buttons held by the user.
///
/// Used before modifier-sensitive background actions to detect conflicts and return
/// `physical_modifier_conflict` without ever posting a global key-up to release user input.
pub fn physical_input_state() -> axle_core::input::PhysicalInputState {
    unsafe {
        let flags = CGEventSourceFlagsState(K_CG_EVENT_SOURCE_STATE_HID);
        let shift = (flags & FLAG_SHIFT) != 0
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 56)
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 60);
        let control = (flags & FLAG_CTRL) != 0
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 59)
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 62);
        let option = (flags & FLAG_OPT) != 0
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 58)
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 61);
        let command = (flags & FLAG_CMD) != 0
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 55)
            || CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID, 54);
        let left_button = CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_HID, 0);
        let right_button = CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_HID, 1);
        let other_button = CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_HID, 2);
        axle_core::input::PhysicalInputState {
            shift,
            control,
            option,
            command,
            left_button,
            right_button,
            other_button,
        }
    }
}

fn post_pid(e: &CGEvent, pid: i32) {
    use foreign_types::ForeignType;
    crate::stop::tag_axle_event(e);
    let ptr = e.as_ptr() as *mut std::ffi::c_void;
    let policy = crate::prefs::execution_policy();
    let exp = crate::prefs::experimental_skylight_enabled();
    let backend =
        if axle_core::execution::BackgroundBackend::ExperimentalSkyLight.is_allowed(policy, exp) {
            axle_core::execution::BackgroundBackend::ExperimentalSkyLight
        } else {
            axle_core::execution::BackgroundBackend::PublicPidEvents
        };
    if SkyLightSymbols::load()
        .post_to_pid_with_backend(pid, ptr, backend)
        .is_err()
    {
        unsafe { CGEventPostToPid(pid, ptr) }
    }
}

pub const FLAG_SHIFT: u64 = 0x0002_0000;
pub const FLAG_CTRL: u64 = 0x0004_0000;
pub const FLAG_OPT: u64 = 0x0008_0000;
pub const FLAG_CMD: u64 = 0x0010_0000;

fn src() -> CGEventSource {
    CGEventSource::new(CGEventSourceStateID::Private).expect("CGEventSource")
}

// ---------- keys ----------

pub fn modifier(name: &str) -> Option<(u64, u16)> {
    match name.trim().to_lowercase().as_str() {
        "cmd" | "command" | "super" | "meta" | "⌘" => Some((FLAG_CMD, 55)),
        "shift" | "⇧" => Some((FLAG_SHIFT, 56)),
        "opt" | "option" | "alt" | "⌥" => Some((FLAG_OPT, 58)),
        "ctrl" | "control" | "⌃" => Some((FLAG_CTRL, 59)),
        _ => None,
    }
}

pub fn flags_of(mods: &[String]) -> Result<u64, String> {
    mods.iter().try_fold(0u64, |f, m| {
        modifier(m)
            .map(|(b, _)| f | b)
            .ok_or_else(|| format!("unknown modifier {m:?}"))
    })
}

/// US-layout virtual key code for a key name or a single character; `true` if it needs shift.
pub fn keycode(name: &str) -> Option<(u16, bool)> {
    let lower = name.to_lowercase();
    let named = match lower.as_str() {
        "return" | "enter" | "ret" => 36,
        "tab" => 48,
        "space" => 49,
        "backspace" | "delete" | "back_space" => 51,
        "escape" | "esc" => 53,
        "forwarddelete" | "forward_delete" | "del" => 117,
        "home" => 115,
        "end" => 119,
        "pageup" | "page_up" | "prior" => 116,
        "pagedown" | "page_down" | "next" => 121,
        "left" => 123,
        "right" => 124,
        "down" => 125,
        "up" => 126,
        "help" | "insert" => 114,
        "f1" => 122,
        "f2" => 120,
        "f3" => 99,
        "f4" => 118,
        "f5" => 96,
        "f6" => 97,
        "f7" => 98,
        "f8" => 100,
        "f9" => 101,
        "f10" => 109,
        "f11" => 103,
        "f12" => 111,
        "f13" => 105,
        "f14" => 107,
        "f15" => 113,
        "kp_0" => 82,
        "kp_1" => 83,
        "kp_2" => 84,
        "kp_3" => 85,
        "kp_4" => 86,
        "kp_5" => 87,
        "kp_6" => 88,
        "kp_7" => 89,
        "kp_8" => 91,
        "kp_9" => 92,
        "kp_enter" => 76,
        "kp_add" | "kp_plus" => 69,
        "kp_subtract" | "kp_minus" => 78,
        "kp_multiply" => 67,
        "kp_divide" => 75,
        "kp_decimal" => 65,
        "kp_equal" | "kp_equals" => 81,
        "kp_clear" => 71,
        "minus" => 27,
        "equal" | "equals" | "plus" => 24,
        "comma" => 43,
        "period" => 47,
        "slash" => 44,
        "backslash" => 42,
        "semicolon" => 41,
        "apostrophe" | "quote" => 39,
        "grave" | "backtick" => 50,
        "bracketleft" => 33,
        "bracketright" => 30,
        _ => u16::MAX,
    };
    if named != u16::MAX {
        return Some((named, false));
    }
    let mut chars = name.chars();
    let c = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    let shifted = c.is_ascii_uppercase();
    let code = match c.to_ascii_lowercase() {
        'a' => 0,
        's' => 1,
        'd' => 2,
        'f' => 3,
        'h' => 4,
        'g' => 5,
        'z' => 6,
        'x' => 7,
        'c' => 8,
        'v' => 9,
        'b' => 11,
        'q' => 12,
        'w' => 13,
        'e' => 14,
        'r' => 15,
        'y' => 16,
        't' => 17,
        '1' => 18,
        '2' => 19,
        '3' => 20,
        '4' => 21,
        '6' => 22,
        '5' => 23,
        '=' => 24,
        '9' => 25,
        '7' => 26,
        '-' => 27,
        '8' => 28,
        '0' => 29,
        ']' => 30,
        'o' => 31,
        'u' => 32,
        '[' => 33,
        'i' => 34,
        'p' => 35,
        'l' => 37,
        'j' => 38,
        '\'' => 39,
        'k' => 40,
        ';' => 41,
        '\\' => 42,
        ',' => 43,
        '/' => 44,
        'n' => 45,
        'm' => 46,
        '.' => 47,
        '`' => 50,
        ' ' => 49,
        _ => return None,
    };
    Some((code, shifted))
}

/// `cmd+shift+s` → (flags, keycode, modifier keycodes in press order).
pub fn parse_chord(chord: &str) -> Result<(u64, u16, Vec<u16>), String> {
    let parts: Vec<&str> = if chord == "+" {
        vec!["+"]
    } else {
        chord.split('+').filter(|p| !p.is_empty()).collect()
    };
    let (key, mods) = parts.split_last().ok_or("empty chord")?;
    let mut flags = 0;
    let mut codes = Vec::new();
    for m in mods {
        let (f, c) = modifier(m).ok_or_else(|| format!("unknown modifier {m:?} in {chord:?}"))?;
        flags |= f;
        codes.push(c);
    }
    let (code, shifted) = keycode(key).ok_or_else(|| format!("unknown key {key:?} in {chord:?}"))?;
    if shifted && flags & FLAG_SHIFT == 0 {
        flags |= FLAG_SHIFT;
        codes.push(56);
    }
    Ok((flags, code, codes))
}

/// The modifiers in CG flags, for `axle_core::input::system_chord`.
pub fn mods_of(flags: u64) -> axle_core::input::Mods {
    axle_core::input::Mods {
        cmd: flags & FLAG_CMD != 0,
        shift: flags & FLAG_SHIFT != 0,
        opt: flags & FLAG_OPT != 0,
        ctrl: flags & FLAG_CTRL != 0,
    }
}

/// Reverse lookup from a US-layout macOS virtual key code (`kVK_*`) to its canonical Axle key
/// name (inverse of [`keycode`]). Used by `watch_me` to format shortcut chords without reading
/// raw Unicode text streams.
#[allow(dead_code)]
pub fn keycode_name(code: u16) -> Option<&'static str> {
    Some(match code {
        0 => "a",
        1 => "s",
        2 => "d",
        3 => "f",
        4 => "h",
        5 => "g",
        6 => "z",
        7 => "x",
        8 => "c",
        9 => "v",
        11 => "b",
        12 => "q",
        13 => "w",
        14 => "e",
        15 => "r",
        16 => "y",
        17 => "t",
        18 => "1",
        19 => "2",
        20 => "3",
        21 => "4",
        22 => "6",
        23 => "5",
        24 => "equal",
        25 => "9",
        26 => "7",
        27 => "minus",
        28 => "8",
        29 => "0",
        30 => "bracketright",
        31 => "o",
        32 => "u",
        33 => "bracketleft",
        34 => "i",
        35 => "p",
        36 => "return",
        37 => "l",
        38 => "j",
        39 => "apostrophe",
        40 => "k",
        41 => "semicolon",
        42 => "backslash",
        43 => "comma",
        44 => "slash",
        45 => "n",
        46 => "m",
        47 => "period",
        48 => "tab",
        49 => "space",
        50 => "grave",
        51 => "backspace",
        53 => "escape",
        65 => "kp_decimal",
        67 => "kp_multiply",
        69 => "kp_add",
        71 => "kp_clear",
        75 => "kp_divide",
        76 => "kp_enter",
        78 => "kp_subtract",
        81 => "kp_equal",
        82 => "kp_0",
        83 => "kp_1",
        84 => "kp_2",
        85 => "kp_3",
        86 => "kp_4",
        87 => "kp_5",
        88 => "kp_6",
        89 => "kp_7",
        91 => "kp_8",
        92 => "kp_9",
        96 => "f5",
        97 => "f6",
        98 => "f7",
        99 => "f3",
        100 => "f8",
        101 => "f9",
        103 => "f11",
        105 => "f13",
        107 => "f14",
        109 => "f10",
        111 => "f12",
        113 => "f15",
        114 => "help",
        115 => "home",
        116 => "page_up",
        117 => "forward_delete",
        118 => "f4",
        119 => "end",
        120 => "f2",
        121 => "page_down",
        122 => "f1",
        123 => "left",
        124 => "right",
        125 => "down",
        126 => "up",
        _ => return None,
    })
}

/// Whether `code` is a non-text navigation, function, or editing control key (safe to record as
/// a `KeyChord` without modifiers; all other unmodified keys are treated as anonymous typing).
#[allow(dead_code)]
pub fn is_navigation_or_action_keycode(code: u16) -> bool {
    matches!(
        code,
        36 | 48 | 51 | 53 | 76 | 96..=101 | 103 | 105 | 107 | 109 | 111 | 113..=126
    )
}

/// Format CG modifier flags + virtual key code into a canonical Axle chord (e.g. `cmd+shift+s`).
#[allow(dead_code)]
pub fn format_chord(flags: u64, code: u16) -> Option<String> {
    let key = keycode_name(code)?;
    let mut parts: Vec<&str> = Vec::with_capacity(5);
    if flags & FLAG_CMD != 0 {
        parts.push("cmd");
    }
    if flags & FLAG_SHIFT != 0 {
        parts.push("shift");
    }
    if flags & FLAG_OPT != 0 {
        parts.push("opt");
    }
    if flags & FLAG_CTRL != 0 {
        parts.push("ctrl");
    }
    parts.push(key);
    Some(parts.join("+"))
}

fn post_key_event(pid: i32, code: u16, down: bool, flags: u64) {
    if let Ok(e) = CGEvent::new_keyboard_event(src(), code, down) {
        e.set_flags(CGEventFlags::from_bits_retain(flags));
        post_pid(&e, pid);
    }
}

/// Press a chord in the target process: modifiers down, key down/up, modifiers up.
pub fn chord_to_pid(pid: i32, chord: &str, repeat: u32) -> Result<(), String> {
    let (flags, code, mods) = parse_chord(chord)?;
    for _ in 0..repeat.max(1) {
        if crate::stop::stopped() {
            return Err(crate::stop::STOPPED_MSG.into());
        }
        let mut held = 0u64;
        for &m in &mods {
            held |= mod_flag(m);
            post_key_event(pid, m, true, held);
        }
        post_key_event(pid, code, true, flags);
        std::thread::sleep(Duration::from_millis(4));
        post_key_event(pid, code, false, flags);
        for &m in mods.iter().rev() {
            held &= !mod_flag(m);
            post_key_event(pid, m, false, held);
        }
        std::thread::sleep(Duration::from_millis(12));
    }
    Ok(())
}

fn mod_flag(code: u16) -> u64 {
    match code {
        55 => FLAG_CMD,
        56 => FLAG_SHIFT,
        58 => FLAG_OPT,
        59 => FLAG_CTRL,
        _ => 0,
    }
}

/// Type text into the target process, one character per event pair. Newlines and tabs are
/// sent as Return and Tab keys. Returns the number of characters typed (fewer on a stop).
pub fn type_to_pid(pid: i32, text: &str) -> usize {
    let mut typed = 0;
    for ch in text.chars() {
        if crate::stop::stopped() {
            return typed;
        }
        typed += 1;
        match ch {
            '\n' | '\r' => {
                post_key_event(pid, 36, true, 0);
                post_key_event(pid, 36, false, 0);
            }
            '\t' => {
                post_key_event(pid, 48, true, 0);
                post_key_event(pid, 48, false, 0);
            }
            _ => {
                let mut buf = [0u16; 2];
                let units = ch.encode_utf16(&mut buf);
                for down in [true, false] {
                    if let Ok(e) = CGEvent::new_keyboard_event(src(), 0, down) {
                        e.set_string_from_utf16_unchecked(units);
                        post_pid(&e, pid);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(6));
    }
    typed
}

// ---------- foreground mouse ----------

fn cursor() -> CgPoint {
    CGEvent::new(src())
        .map(|e| e.location())
        .unwrap_or(CgPoint::new(0.0, 0.0))
}

/// Current global cursor position (top-left screen points), for `ActivationLease`.
pub fn cursor_pos() -> (f64, f64) {
    let p = cursor();
    (p.x, p.y)
}

/// Phase 2 Host invariant: Axle never warps or disassociates the physical cursor on the Host.
#[allow(dead_code)]
pub fn restore_cursor(_pos: (f64, f64)) {}

/// Restore a previously frontmost app (`AXFrontmost`, then `NSRunningApplication`).
#[allow(dead_code)]
pub fn restore_frontmost(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    if frontmost_pid() == pid {
        return true;
    }
    let prev = app_element(pid);
    set_bool(prev.0, "AXFrontmost", true);
    let t = Instant::now();
    while frontmost_pid() != pid && t.elapsed() < Duration::from_millis(300) {
        std::thread::sleep(Duration::from_millis(5));
    }
    if frontmost_pid() != pid {
        let ra = running_app(pid);
        if !ra.is_null() {
            let _: bool = unsafe { msg_send![ra, activateWithOptions: 2usize] };
        }
    }
    frontmost_pid() == pid
}

/// Bring `pid` to the front: AX `AXFrontmost` first (works from a background agent), then
/// NSRunningApplication activation. True when it is frontmost.
pub fn activate(pid: i32) -> bool {
    if frontmost_pid() == pid {
        return true;
    }
    let app = app_element(pid);
    set_bool(app.0, "AXFrontmost", true);
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(400) {
        if frontmost_pid() == pid {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let ra = running_app(pid);
    if !ra.is_null() {
        let _: bool = unsafe { msg_send![ra, activateWithOptions: 2usize] };
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_millis(600) {
        if frontmost_pid() == pid {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    frontmost_pid() == pid
}

fn button_event(b: Button, down: bool) -> (CGEventType, CGMouseButton) {
    match (b, down) {
        (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
    }
}

/// Refuse when another non-popup window of the same app covers global point `(x, y)`
/// (e.g. a floating utility panel overlapping `win_id`, matching the M3 occlusion contract).
pub fn check_same_app_occlusion(pid: i32, win_id: u32, x: f64, y: f64) -> Result<(), String> {
    let hit = window_owner_at(x, y, &crate::stop::overlay_window_ids());
    let own_popup = hit
        .and_then(|(owner, u)| (owner == pid).then_some(u).flatten())
        .is_some_and(|u| u != win_id && crate::apps::is_popup_of(pid, u));
    if let Some(under) = axle_core::input::same_app_occlusion_window(pid, win_id, hit, own_popup) {
        return Err(format!(
            "refused: window {under} of the same app covers {x:.0},{y:.0}, not the target window {win_id}; act on that window instead"
        ));
    }
    Ok(())
}

/// Whether `Foreground::enter_guarded` should explicitly assert `AXMain` + `AXRaise` on `win`.
///
/// - Always raise when `AXMain != Some(true)` (another window of the app is main).
/// - On a fresh foreground entry, also raise when `AXFocused != Some(true)`: on macOS 26 a newly
///   activated app can report `AXMain == Some(true)` while its window has not yet become key
///   (`AXFocused != Some(true)`), leaving first-responder menu items disabled.
pub(crate) fn should_raise_window(fresh: bool, is_main: Option<bool>, is_focused: Option<bool>) -> bool {
    is_main != Some(true) || (fresh && is_focused != Some(true))
}

/// Release the modifiers and the button a previous agent recorded holding (`stop.rs`). A held
/// left button goes back to where it went down first, so a half-done drag drops nowhere new.
pub fn release_held(flags: u64, button: Option<(Button, f64, f64)>) {
    if let Some((b, x, y)) = button {
        let at = CgPoint::new(x, y);
        if b == Button::Left {
            if let Ok(e) =
                CGEvent::new_mouse_event(src(), CGEventType::LeftMouseDragged, at, CGMouseButton::Left)
            {
                crate::stop::tag_axle_event(&e);
                e.post(CGEventTapLocation::HID);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let (ty, cg) = button_event(b, false);
        if let Ok(e) = CGEvent::new_mouse_event(src(), ty, at, cg) {
            crate::stop::tag_axle_event(&e);
            e.post(CGEventTapLocation::HID);
        }
    }
    let mut held = flags;
    for (bit, code) in [
        (FLAG_CTRL, 59u16),
        (FLAG_OPT, 58),
        (FLAG_SHIFT, 56),
        (FLAG_CMD, 55),
    ] {
        if flags & bit != 0 {
            held &= !bit;
            if let Ok(e) = CGEvent::new_keyboard_event(src(), code, false) {
                e.set_flags(CGEventFlags::from_bits_retain(held));
                crate::stop::tag_axle_event(&e);
                e.post(CGEventTapLocation::HID);
            }
        }
    }
}

/// Holds the target in front for a batch under an idle-gated `ActivationLease`; restores
/// everything (held button/modifiers, previous frontmost app, cursor) on drop.
pub struct Foreground {
    pid: i32,
    lease: Option<ActivationLease<'static, AppKitActivationBackend>>,
    held_flags: u64,
    /// A button the guard holds down, and where it went down (a drag or a long click).
    held_button: Option<(Button, f64, f64)>,
    /// The window the batch acts on (set by `enter`); points over another window are refused.
    win_id: u32,
    /// Leave the target in front on drop (a `raise` step asked for it).
    pub keep_front: bool,
    pub away_ms: u64,
}

impl Foreground {
    pub fn new(pid: i32) -> Foreground {
        Foreground {
            pid,
            lease: None,
            held_flags: 0,
            held_button: None,
            win_id: 0,
            keep_front: false,
            away_ms: 0,
        }
    }

    /// True once this guard holds an active [`ActivationLease`].
    pub fn is_active(&self) -> bool {
        self.lease.is_some()
    }

    /// Activate the target (once) under `idle_guard` + `ActivationLease` and raise `win` in it.
    /// Refuses with [`BgInputError::UserActive`] before activating if the user is active.
    pub fn enter_guarded(&mut self, win: &Ax, idle_guard: &UserIdleGuard) -> Result<(), BgInputError> {
        let fresh = self.lease.is_none();
        if fresh {
            let lease = ActivationLease::acquire_foreground_system(
                self.pid,
                idle_guard,
                self.keep_front,
                "foreground fallback",
            )?;
            self.lease = Some(lease);
        }
        self.win_id = crate::ax::window_id(win);
        let raised =
            should_raise_window(fresh, attr_bool(win.0, "AXMain"), attr_bool(win.0, "AXFocused"));
        if raised {
            set_bool(win.0, "AXMain", true);
            perform(win, "AXRaise", None);
            std::thread::sleep(Duration::from_millis(40));
        }
        if fresh || raised {
            self.wait_on_top(win);
        }
        Ok(())
    }

    /// The window server reorders windows a moment after the app becomes frontmost: wait (at
    /// most 400 ms) until the target window owns the point at its center. If something else
    /// stays there (another app's floating panel), go on: `check_hit` decides per point.
    fn wait_on_top(&self, win: &Ax) {
        let Some(f) = crate::ax::screen_frame(win.0) else {
            return;
        };
        let (cx, cy) = (f.x + f.w / 2.0, f.y + f.h / 2.0);
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(400) {
            match window_owner_at(cx, cy, &crate::stop::overlay_window_ids()) {
                Some((pid, w))
                    if pid == self.pid && (self.win_id == 0 || w.is_none_or(|w| w == self.win_id)) =>
                {
                    return
                }
                _ => std::thread::sleep(Duration::from_millis(15)),
            }
        }
        logf!(
            "foreground: window {} of pid {} not on top at its center after 400 ms",
            self.win_id,
            self.pid
        );
    }

    /// Refuse unless what is under the global point is the target window (or a menu of the
    /// target app, which sits in no window).
    pub fn check_hit(&self, x: f64, y: f64) -> Result<(), String> {
        let hit = window_owner_at(x, y, &crate::stop::overlay_window_ids());
        let owner = hit.map(|h| h.0);
        if !axle_core::input::hid_click_allowed(self.pid, frontmost_pid(), owner) {
            return Err(format!("refused: what is under {x:.0},{y:.0} belongs to pid {owner:?}, not the target {} (front app {})", self.pid, frontmost_pid()));
        }
        let under = hit.and_then(|h| h.1);
        // The target app's own pop-up (a menu, a Qt drop-down it opened) is part of the target.
        let own_popup = under.is_some_and(|u| u != self.win_id && crate::apps::is_popup_of(self.pid, u));
        if let Some(u) =
            axle_core::input::same_app_occlusion_window(self.pid, self.win_id, hit, own_popup)
        {
            return Err(format!(
                "refused: window {u} of the same app covers {x:.0},{y:.0}, not the target window {}; act on that window instead",
                self.win_id
            ));
        }
        Ok(())
    }

    fn mouse(
        &self,
        ty: CGEventType,
        x: f64,
        y: f64,
        button: CGMouseButton,
        flags: u64,
        click_state: i64,
    ) {
        if let Ok(e) = CGEvent::new_mouse_event(src(), ty, CgPoint::new(x, y), button) {
            e.set_flags(CGEventFlags::from_bits_retain(flags));
            if click_state > 0 {
                e.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
            }
            crate::stop::tag_axle_event(&e);
            e.post(CGEventTapLocation::HID);
        }
    }

    fn hover(&self, x: f64, y: f64, flags: u64) {
        crate::overlay::move_to(x, y);
        // Two moves: 3D viewports pick on mouse-move, not on the press alone (spike S2).
        for dx in [-2.0, 0.0] {
            self.mouse(CGEventType::MouseMoved, x + dx, y, CGMouseButton::Left, flags, 0);
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn hold_modifiers(&mut self, flags: u64) {
        for (bit, code) in [
            (FLAG_CMD, 55u16),
            (FLAG_SHIFT, 56),
            (FLAG_OPT, 58),
            (FLAG_CTRL, 59),
        ] {
            if flags & bit != 0 && self.held_flags & bit == 0 {
                self.held_flags |= bit;
                crate::stop::mark_held(self.held_flags, self.held_button);
                if let Ok(e) = CGEvent::new_keyboard_event(src(), code, true) {
                    e.set_flags(CGEventFlags::from_bits_retain(self.held_flags));
                    crate::stop::tag_axle_event(&e);
                    e.post(CGEventTapLocation::HID);
                }
            }
        }
    }

    fn release_modifiers(&mut self) {
        let had = self.held_flags;
        for (bit, code) in [
            (FLAG_CTRL, 59u16),
            (FLAG_OPT, 58),
            (FLAG_SHIFT, 56),
            (FLAG_CMD, 55),
        ] {
            if self.held_flags & bit != 0 {
                self.held_flags &= !bit;
                if let Ok(e) = CGEvent::new_keyboard_event(src(), code, false) {
                    e.set_flags(CGEventFlags::from_bits_retain(self.held_flags));
                    crate::stop::tag_axle_event(&e);
                    e.post(CGEventTapLocation::HID);
                }
            }
        }
        if had != 0 {
            crate::stop::mark_held(0, self.held_button);
        }
    }

    /// A button down or up, recorded (with where it went down) in the held-input marker while
    /// it is down.
    fn button(&mut self, b: Button, down: bool, x: f64, y: f64, flags: u64, click_state: i64) {
        let (ty, cg) = button_event(b, down);
        if down {
            self.held_button = Some((b, x, y));
            crate::stop::mark_held(self.held_flags, self.held_button);
        }
        self.mouse(ty, x, y, cg, flags, click_state);
        if !down {
            self.held_button = None;
            crate::stop::mark_held(self.held_flags, None);
        }
    }

    /// Press a chord with the target in front (HID). The caller has called `enter`. Refuses if
    /// another app is in front at the moment of sending: the keys would go there.
    pub fn keys(&mut self, chord: &str, repeat: u32) -> Result<(), String> {
        let (flags, code, _) = parse_chord(chord)?;
        for _ in 0..repeat.max(1) {
            if crate::stop::stopped() {
                return Err(crate::stop::STOPPED_MSG.into());
            }
            if frontmost_pid() != self.pid {
                return Err(format!(
                    "refused: pid {} is in front, not the target {}",
                    frontmost_pid(),
                    self.pid
                ));
            }
            self.hold_modifiers(flags);
            for down in [true, false] {
                if let Ok(e) = CGEvent::new_keyboard_event(src(), code, down) {
                    e.set_flags(CGEventFlags::from_bits_retain(flags));
                    crate::stop::tag_axle_event(&e);
                    e.post(CGEventTapLocation::HID);
                }
                std::thread::sleep(Duration::from_millis(12));
            }
            self.release_modifiers();
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    /// Type text with the target in front, through the HID tap: for a field in an
    /// out-of-process panel (the save panel), which keys posted to the pid never reach.
    /// Returns the characters typed (fewer on a stop); refuses if another app is in front.
    pub fn type_text(&mut self, text: &str) -> Result<usize, String> {
        let mut typed = 0;
        for ch in text.chars() {
            if crate::stop::stopped() {
                return Ok(typed);
            }
            if frontmost_pid() != self.pid {
                return Err(format!(
                    "refused: pid {} is in front, not the target {} (typed {typed} chars)",
                    frontmost_pid(),
                    self.pid
                ));
            }
            let code = match ch {
                '\n' | '\r' => Some(36u16),
                '\t' => Some(48),
                _ => None,
            };
            for down in [true, false] {
                if let Ok(e) = CGEvent::new_keyboard_event(src(), code.unwrap_or(0), down) {
                    if code.is_none() {
                        let mut buf = [0u16; 2];
                        e.set_string_from_utf16_unchecked(ch.encode_utf16(&mut buf));
                    }
                    e.set_flags(CGEventFlags::from_bits_retain(0));
                    crate::stop::tag_axle_event(&e);
                    e.post(CGEventTapLocation::HID);
                }
            }
            typed += 1;
            std::thread::sleep(Duration::from_millis(8));
        }
        Ok(typed)
    }

    /// A click at a global point. The caller has called `enter`.
    pub fn click(
        &mut self,
        x: f64,
        y: f64,
        button: Button,
        count: u32,
        flags: u64,
        hold_ms: u64,
    ) -> Result<(), String> {
        self.check_hit(x, y)?;
        self.hold_modifiers(flags);
        self.hover(x, y, flags);
        crate::overlay::pulse_click(x, y);
        let mut stopped = false;
        for k in 1..=count.max(1) {
            if crate::stop::stopped() {
                stopped = true;
                break;
            }
            self.button(button, true, x, y, flags, k as i64);
            // The button always comes back up, stop or not.
            stopped |= !crate::stop::sleep(Duration::from_millis(hold_ms.max(20)));
            self.button(button, false, x, y, flags, k as i64);
            std::thread::sleep(Duration::from_millis(30));
            if stopped {
                break;
            }
        }
        self.release_modifiers();
        if stopped {
            return Err(crate::stop::STOPPED_MSG.into());
        }
        Ok(())
    }

    /// Press at the first global point, move along the path, release at the last.
    pub fn drag(&mut self, pts: &[(f64, f64)], flags: u64, duration_ms: u64) -> Result<(), String> {
        let (&first, &last) = (pts.first().ok_or("empty path")?, pts.last().ok_or("empty path")?);
        self.check_hit(first.0, first.1)?;
        self.hold_modifiers(flags);
        self.hover(first.0, first.1, flags);
        self.button(Button::Left, true, first.0, first.1, flags, 1);
        // Interpolate so each segment gets ~8 pt steps; spread over the duration.
        let mut samples = Vec::new();
        for w in pts.windows(2) {
            let (a, b) = (w[0], w[1]);
            let n = (((b.0 - a.0).hypot(b.1 - a.1)) / 8.0).ceil().max(1.0) as usize;
            for i in 1..=n {
                let t = i as f64 / n as f64;
                samples.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
            }
        }
        let per = Duration::from_millis((duration_ms / samples.len().max(1) as u64).clamp(4, 40));
        let mut at = first;
        let mut stopped = false;
        for (idx, (x, y)) in samples.iter().enumerate() {
            if crate::stop::stopped() {
                stopped = true;
                break;
            }
            if idx % 3 == 0 || idx + 1 == samples.len() {
                crate::overlay::move_to(*x, *y);
            }
            self.mouse(
                CGEventType::LeftMouseDragged,
                *x,
                *y,
                CGMouseButton::Left,
                flags,
                1,
            );
            at = (*x, *y);
            std::thread::sleep(per);
        }
        // On a stop, drag back to the start (checked to be the target window) and release
        // there: releasing where the drag got to would drop onto whatever is under it.
        let end = if stopped {
            for (x, y) in [at, first] {
                self.mouse(CGEventType::LeftMouseDragged, x, y, CGMouseButton::Left, flags, 1);
                std::thread::sleep(Duration::from_millis(15));
            }
            first
        } else {
            last
        };
        self.button(Button::Left, false, end.0, end.1, flags, 1);
        std::thread::sleep(Duration::from_millis(30));
        self.release_modifiers();
        if stopped {
            return Err(crate::stop::STOPPED_MSG.into());
        }
        Ok(())
    }

    /// Scroll wheel at a global point, in pixels (positive `dy` shows content above, as a
    /// wheel turned up does). Sent in steps of at most 60 px.
    pub fn wheel(&mut self, x: f64, y: f64, dy: i32, dx: i32) -> Result<(), String> {
        self.check_hit(x, y)?;
        self.hover(x, y, 0);
        let (mut ry, mut rx) = (dy, dx);
        while ry != 0 || rx != 0 {
            if crate::stop::stopped() {
                return Err(crate::stop::STOPPED_MSG.into());
            }
            let sy = ry.clamp(-60, 60);
            let sx = rx.clamp(-60, 60);
            if let Ok(e) = CGEvent::new_scroll_event(src(), ScrollEventUnit::PIXEL, 2, sy, sx, 0) {
                e.set_location(CgPoint::new(x, y));
                crate::stop::tag_axle_event(&e);
                e.post(CGEventTapLocation::HID);
            }
            ry -= sy;
            rx -= sx;
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        if let Some((b, x, y)) = self.held_button {
            self.button(b, false, x, y, 0, 1);
        }
        self.release_modifiers();
        if let Some(mut lease) = self.lease.take() {
            lease.set_keep_front(self.keep_front);
            self.away_ms = lease.away_ms();
            lease.release();
        } else {
            crate::stop::set_front_held(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Refused, or not sendable at all (an unknown key never reaches the system).
    fn refused(chord: &str) -> bool {
        match parse_chord(chord) {
            Ok((flags, code, _)) => axle_core::input::system_chord(mods_of(flags), code).is_some(),
            Err(_) => true,
        }
    }

    #[test]
    fn system_chord_aliases_cannot_slip_through() {
        for c in [
            "cmd+tab",
            "command+tab",
            "⌘+tab",
            "super+Tab",
            "cmd+ ",
            "cmd+space",
            "ctrl+space",
            "cmd+$",
            "cmd+shift+4",
            "control+command+q",
            "alt+cmd+escape",
            "ctrl+up",
            "f11",
            "cmd+f5",
        ] {
            assert!(refused(c), "{c:?} should be refused");
        }
        for c in [
            "cmd+s",
            "cmd+q",
            "opt+left",
            "return",
            "cmd+shift+s",
            "a",
            "cmd+shift+a",
        ] {
            assert!(!refused(c), "{c:?} should pass");
        }
    }

    #[test]
    fn should_raise_window_raises_fresh_unfocused_window() {
        // Fresh foreground entry raises even if AXMain is already true when AXFocused != true.
        assert!(should_raise_window(true, Some(true), Some(false)));
        assert!(should_raise_window(true, Some(true), None));
        // Already main AND focused on fresh entry -> no redundant raise needed.
        assert!(!should_raise_window(true, Some(true), Some(true)));
        // Not main -> always raise whether fresh or subsequent step.
        assert!(should_raise_window(true, Some(false), Some(false)));
        assert!(should_raise_window(false, Some(false), Some(false)));
        assert!(should_raise_window(false, None, Some(true)));
        // Subsequent step inside an existing foreground lease where window is main -> don't re-raise.
        assert!(!should_raise_window(false, Some(true), Some(false)));
        assert!(!should_raise_window(false, Some(true), Some(true)));
    }

    #[test]
    fn keycode_name_and_format_chord_round_trip() {
        for code in [
            0u16, 1, 8, 9, 18, 36, 48, 49, 51, 53, 115, 116, 117, 119, 121, 122, 123, 124, 125, 126,
        ] {
            let name = keycode_name(code).expect("known keycode");
            assert_eq!(
                keycode(name),
                Some((code, false)),
                "round-trip failed for {code} -> {name}"
            );
        }
        assert_eq!(
            format_chord(FLAG_CMD | FLAG_SHIFT, 1).as_deref(),
            Some("cmd+shift+s")
        );
        assert_eq!(format_chord(0, 36).as_deref(), Some("return"));
        assert_eq!(format_chord(FLAG_OPT, 123).as_deref(), Some("opt+left"));
        assert!(is_navigation_or_action_keycode(36));
        assert!(is_navigation_or_action_keycode(48));
        assert!(is_navigation_or_action_keycode(125));
        assert!(!is_navigation_or_action_keycode(0)); // 'a' is printable text, not nav/action
        assert!(!is_navigation_or_action_keycode(49)); // space is printable text
    }
}
