//! The grant prompt: when a batch needs more than an app's mode, Axle asks the user in a small
//! native panel. The decision (run, refuse, or ask and for how long) is the pure
//! `axle_core::policy::gate`; this module shows the panel and keeps the cool-downs.
//!
//! The panel is non-activating and answered by mouse only: no default button, no key
//! equivalents, so typing (or a synthetic key) cannot answer it. axle cannot click it either:
//! hit tests treat every Axle window but the overlay as Axle's (refused), and every act is
//! refused while a prompt is on screen. "Always allow" is the only code path that writes the
//! policy file, and only a human click reaches it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axle_core::policy::{self as core, Gate, Mode, PromptState};
use axle_proto::AppInfo;
use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use crate::ax::class;
use crate::logf;
use crate::policy;
use crate::ui::{ns, on_main, CgPoint, CgRect, CgSize};

static SHOWING: AtomicBool = AtomicBool::new(false);
static ANSWER: Mutex<Option<Sender<isize>>> = Mutex::new(None);
static PANEL: AtomicPtr<AnyObject> = AtomicPtr::new(std::ptr::null_mut());
/// When the user last denied an app or left its prompt unanswered, by app key.
static REFUSED: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    Deny,
    Session,
    Always,
    Timeout,
}

const TAG_DENY: isize = 1;
const TAG_SESSION: isize = 2;
const TAG_ALWAYS: isize = 3;

pub fn showing() -> bool {
    SHOWING.load(Ordering::SeqCst)
}

fn key_of(info: &AppInfo) -> String {
    info.bundle_id
        .clone()
        .unwrap_or_else(|| info.name.clone())
        .to_lowercase()
}

fn since_refusal(info: &AppInfo) -> Option<Duration> {
    REFUSED
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(&key_of(info)))
        .map(|t| t.elapsed())
}

fn record_refusal(info: &AppInfo) {
    REFUSED
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(key_of(info), Instant::now());
}

/// Run, refuse, or prompt for a batch that needs `need` in an app whose mode is `mode`.
pub fn gate(info: &AppInfo, mode: Mode, need: Mode, caller_timeout_ms: Option<u64>) -> Gate {
    let (file, _) = policy::file();
    let st = PromptState {
        showing: showing(),
        since_refusal: since_refusal(info),
        caller_timeout_ms,
        file_timeout_s: file.and_then(|f| f.prompt_timeout_s),
    };
    core::gate(mode, need, &st)
}

/// Show the prompt and wait for the answer (or the timeout). Records the outcome: a session
/// grant, a policy file entry, or a cool-down.
pub fn ask(info: &AppInfo, mode: Mode, need: Mode, why: &str, timeout_ms: u64) -> Answer {
    if SHOWING.swap(true, Ordering::SeqCst) {
        return Answer::Deny; // lost a race with another prompt; gate() normally catches this
    }
    let (tx, rx) = channel();
    *ANSWER.lock().unwrap() = Some(tx);
    let (head, detail, warning) =
        core::prompt_text(&info.name, info.bundle_id.as_deref(), mode, need, why);
    let secs = timeout_ms.div_ceil(1000);
    logf!("prompt: {head} [{detail}] waiting up to {timeout_ms} ms");
    on_main(Box::new(move || unsafe {
        show_panel(&head, &detail, warning.as_deref(), secs)
    }));
    let answer = match rx.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(TAG_SESSION) => Answer::Session,
        Ok(TAG_ALWAYS) => Answer::Always,
        Ok(_) => Answer::Deny,
        Err(_) => Answer::Timeout,
    };
    ANSWER.lock().unwrap().take();
    // Acts stay refused until the main thread has taken the panel down.
    let (done_tx, done_rx) = channel();
    on_main(Box::new(move || {
        unsafe { close_panel() };
        let _ = done_tx.send(());
    }));
    let _ = done_rx.recv_timeout(Duration::from_millis(1000));
    // Grant Full on a single approval so capped apps never nag twice (Click then Full).
    let granted = need.max(Mode::Full);
    match answer {
        Answer::Session => policy::grant_session(info, granted),
        Answer::Always => {
            match policy::write_always(info, granted) {
                Ok(p) => logf!(
                    "prompt: wrote {} = {} to {}",
                    key_of(info),
                    granted.as_str(),
                    p.display()
                ),
                Err(e) => {
                    logf!("prompt: could not write the policy file ({e}); granted for this session only")
                }
            }
            policy::grant_session(info, granted);
        }
        Answer::Deny => record_refusal(info),
        // Timeout never triggers refusal cooldown so missing a prompt doesn't lock out the app.
        Answer::Timeout => {}
    }
    logf!("prompt: {} answered {:?}", info.name, answer);
    SHOWING.store(false, Ordering::SeqCst);
    answer
}

// ---------- the panel (main thread) ----------

unsafe extern "C-unwind" fn on_answer(_this: *mut AnyObject, _sel: Sel, sender: *mut AnyObject) {
    let tag: isize = unsafe { msg_send![sender, tag] };
    if let Some(tx) = ANSWER.lock().unwrap().take() {
        let _ = tx.send(tag);
    }
}

fn target() -> *mut AnyObject {
    static TARGET: OnceLock<usize> = OnceLock::new();
    *TARGET.get_or_init(|| {
        let cls: &'static AnyClass = match ClassBuilder::new(c"AxlePromptTarget", class(c"NSObject")) {
            Some(mut b) => {
                unsafe {
                    b.add_method(
                        sel!(answer:),
                        on_answer as unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject),
                    )
                };
                b.register()
            }
            None => class(c"AxlePromptTarget"),
        };
        let obj: *mut AnyObject = unsafe { msg_send![cls, new] };
        obj as usize
    }) as *mut AnyObject
}

unsafe fn label(
    parent: *mut AnyObject,
    text: &str,
    frame: CgRect,
    size: f64,
    bold: bool,
    color: *mut AnyObject,
) {
    let l: *mut AnyObject = msg_send![class(c"NSTextField"), labelWithString: ns(text)];
    let font: *mut AnyObject = if bold {
        msg_send![class(c"NSFont"), boldSystemFontOfSize: size]
    } else {
        msg_send![class(c"NSFont"), systemFontOfSize: size]
    };
    let _: () = msg_send![l, setFont: font];
    let _: () = msg_send![l, setTextColor: color];
    let _: () = msg_send![l, setLineBreakMode: 4isize]; // truncate tail
    let _: () = msg_send![l, setFrame: frame];
    let _: () = msg_send![parent, addSubview: l];
}

unsafe fn button(parent: *mut AnyObject, title: &str, tag: isize, frame: CgRect) {
    let b: *mut AnyObject = msg_send![class(c"NSButton"), buttonWithTitle: ns(title), target: target(), action: sel!(answer:)];
    // No key equivalents: Return, Esc or any typed key must not answer the prompt.
    let _: () = msg_send![b, setKeyEquivalent: ns("")];
    let _: () = msg_send![b, setTag: tag];
    let _: () = msg_send![b, setFrame: frame];
    let _: () = msg_send![parent, addSubview: b];
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> CgRect {
    CgRect {
        o: CgPoint { x, y },
        s: CgSize { w, h },
    }
}

unsafe fn show_panel(head: &str, detail: &str, warning: Option<&str>, secs: u64) {
    close_panel();
    let (w, h) = (500.0, 178.0);
    let panel: *mut AnyObject = msg_send![class(c"NSPanel"), alloc];
    // titled (1) | utility (1 << 4) | non-activating (1 << 7)
    let panel: *mut AnyObject = msg_send![panel, initWithContentRect: rect(0.0, 0.0, w, h), styleMask: (1usize | 1 << 4 | 1 << 7), backing: 2usize, defer: false];
    let _: () = msg_send![panel, setTitle: ns("Axle")];
    let _: () = msg_send![panel, setFloatingPanel: true]; // sets the floating level: set ours after
    let _: () = msg_send![panel, setLevel: 8isize]; // modal panel level
    let _: () = msg_send![panel, setAnimationBehavior: 2isize]; // none: gone the moment it closes
    let _: () = msg_send![panel, setHidesOnDeactivate: false]; // Axle is never the active app
    let _: () = msg_send![panel, setBecomesKeyOnlyIfNeeded: true];
    let _: () = msg_send![panel, setReleasedWhenClosed: true];
    // canJoinAllSpaces | fullScreenAuxiliary
    let _: () = msg_send![panel, setCollectionBehavior: (1usize | 1 << 8)];
    let content: *mut AnyObject = msg_send![panel, contentView];
    let text: *mut AnyObject = msg_send![class(c"NSColor"), labelColor];
    let grey: *mut AnyObject = msg_send![class(c"NSColor"), secondaryLabelColor];
    let red: *mut AnyObject = msg_send![class(c"NSColor"), systemRedColor];
    label(content, head, rect(20.0, 136.0, w - 40.0, 22.0), 14.0, true, text);
    label(
        content,
        detail,
        rect(20.0, 112.0, w - 40.0, 18.0),
        12.0,
        false,
        grey,
    );
    if let Some(warn) = warning {
        label(content, warn, rect(20.0, 90.0, w - 40.0, 18.0), 12.0, false, red);
    }
    label(
        content,
        &format!("Answer with the mouse. No answer in {secs} s counts as Deny."),
        rect(20.0, 64.0, w - 40.0, 16.0),
        11.0,
        false,
        grey,
    );
    button(content, "Deny", TAG_DENY, rect(16.0, 14.0, 96.0, 32.0));
    button(
        content,
        "Allow for this session",
        TAG_SESSION,
        rect(w - 16.0 - 112.0 - 8.0 - 176.0, 14.0, 176.0, 32.0),
    );
    button(
        content,
        "Always allow",
        TAG_ALWAYS,
        rect(w - 16.0 - 112.0, 14.0, 112.0, 32.0),
    );
    let _: () = msg_send![panel, center];
    let _: () = msg_send![panel, orderFrontRegardless];
    PANEL.store(panel, Ordering::SeqCst);
}

unsafe fn close_panel() {
    let panel = PANEL.swap(std::ptr::null_mut(), Ordering::SeqCst);
    if !panel.is_null() {
        let _: () = msg_send![panel, orderOut: std::ptr::null_mut::<AnyObject>()];
        let _: () = msg_send![panel, close];
    }
}
