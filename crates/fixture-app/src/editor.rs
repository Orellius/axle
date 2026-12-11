//! `--editor`: a fourth window, "Axle Editor", for the trial-1 fixes. Its parts behave like a
//! document editor where a background app goes wrong:
//! - a text view (`doc`, "hello world") and a segment "Upper" (`fmt`) whose action,
//!   `uppercaseWord:`, has no target: it goes to the key window's first responder, so it only
//!   reaches the text view while the app is active (a format bar's bold button, trial 1 problem 1);
//! - a "Format > Uppercase Word" menu item (⌘U, no target) that is disabled while the app is in
//!   the background (TextEdit's ⌘B, problem 3);
//! - "New Window" (`new-window`): opens "Axle New N", main but not key (problem 4);
//! - "Ask" (`ask`): an in-process sheet with a prefilled field (`ask-path`, "/prefilled/path")
//!   and an OK button: its fields show in the diff, and keys posted to the pid reach them;
//! - a read-only text view (`notes`) that takes the focus but ignores keys: `type` must report
//!   that the text did not change (problem 2, "ok" when nothing arrived);
//! - "Save…" (`save-panel`): the system save panel as a sheet. On macOS 26 it runs out of
//!   process, so keys posted to the fixture's pid never reach its fields (problem 2, the Go To
//!   field in TextEdit's Save sheet).
//!
//! The editor opens as the app's main window (a document window, as TextEdit's in the trial).
//! Events go to stderr as `editor …`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Sel};
use objc2::{msg_send, sel};

use super::{class, menu, menu_item, ns, nsarray, rect, CGRect, Ptr};

pub const EW: f64 = 520.0;
pub const EH: f64 = 260.0;

static EDITOR: Mutex<Ptr> = Mutex::new(Ptr(std::ptr::null_mut()));
static SHEET: Mutex<Ptr> = Mutex::new(Ptr(std::ptr::null_mut()));
static FIELD: Mutex<Ptr> = Mutex::new(Ptr(std::ptr::null_mut()));
static NEW: AtomicUsize = AtomicUsize::new(0);

fn top(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    rect(x, EH - y - h, w, h)
}

fn get(slot: &Mutex<Ptr>) -> *mut AnyObject {
    slot.lock().unwrap().0
}

unsafe extern "C-unwind" fn on_new_window(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let n = NEW.fetch_add(1, Ordering::SeqCst) + 1;
    let ed = get(&EDITOR);
    let f: CGRect = unsafe { msg_send![ed, frame] };
    let off = 30.0 * n as f64;
    let win = unsafe {
        super::window(
            &format!("Axle New {n}"),
            rect(f.origin.x + off, f.origin.y - off - 140.0, 300.0, 120.0),
        )
    };
    unsafe {
        let v: *mut AnyObject = msg_send![win, contentView];
        let l: *mut AnyObject =
            msg_send![class(c"NSTextField"), labelWithString: ns(&format!("New window {n}"))];
        super::add(v, l, "new-label", rect(20.0, 50.0, 200.0, 20.0));
        // Main but not key, as a document TextEdit opens while in the background.
        let _: () = msg_send![win, orderFront: std::ptr::null_mut::<AnyObject>()];
        let _: () = msg_send![win, makeMainWindow];
    }
    eprintln!("editor new window {n}");
}

unsafe extern "C-unwind" fn on_ask(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let ed = get(&EDITOR);
    let sheet = get(&SHEET);
    let field = get(&FIELD);
    unsafe {
        let _: () = msg_send![field, setStringValue: ns("/prefilled/path")];
        let blk = block2::RcBlock::new(|_r: isize| {});
        let _: () = msg_send![ed, beginSheet: sheet, completionHandler: &*blk];
        let _: bool = msg_send![sheet, makeFirstResponder: field];
    }
    eprintln!("editor ask opened");
}

unsafe extern "C-unwind" fn on_ask_ok(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let ed = get(&EDITOR);
    let sheet = get(&SHEET);
    let field = get(&FIELD);
    unsafe {
        let s: *mut AnyObject = msg_send![field, stringValue];
        let n: usize = msg_send![s, length];
        eprintln!("editor ask ok {n} chars");
        let _: () = msg_send![ed, endSheet: sheet];
    }
}

unsafe extern "C-unwind" fn on_save_panel(_this: *mut AnyObject, _sel: Sel, _sender: *mut AnyObject) {
    let ed = get(&EDITOR);
    unsafe {
        let p: *mut AnyObject = msg_send![class(c"NSSavePanel"), savePanel];
        let _: () = msg_send![p, setNameFieldStringValue: ns("axle-editor-note")];
        let blk = block2::RcBlock::new(|r: isize| eprintln!("editor save panel closed {r}"));
        let _: () = msg_send![p, beginSheetModalForWindow: ed, completionHandler: &*blk];
    }
    eprintln!("editor save panel opened");
}

fn target_class() -> &'static AnyClass {
    type Imp = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut AnyObject);
    let mut b =
        ClassBuilder::new(c"AxleEditorTarget", class(c"NSObject")).expect("class already defined");
    unsafe {
        b.add_method(sel!(newWindow:), on_new_window as Imp);
        b.add_method(sel!(ask:), on_ask as Imp);
        b.add_method(sel!(askOK:), on_ask_ok as Imp);
        b.add_method(sel!(savePanel:), on_save_panel as Imp);
    }
    b.register()
}

/// The "Format" menu for the menu bar (⌘U Uppercase Word, no target).
pub unsafe fn format_menu() -> *mut AnyObject {
    unsafe {
        menu(
            "Format",
            &[menu_item(
                "Uppercase Word",
                Some(sel!(uppercaseWord:)),
                "u",
                std::ptr::null_mut(),
            )],
        )
    }
}

/// Open the editor window, its bottom-left at `at` (Cocoa points).
pub unsafe fn open(at: (f64, f64)) {
    unsafe {
        let target: *mut AnyObject = msg_send![target_class(), new];
        let win = super::window("Axle Editor", rect(at.0, at.1, EW, EH));
        EDITOR.lock().unwrap().0 = win;
        let view: *mut AnyObject = msg_send![win, contentView];

        let fmt: *mut AnyObject = msg_send![class(c"NSSegmentedControl"), segmentedControlWithLabels: nsarray(&[ns("Upper")]), trackingMode: 1usize, target: std::ptr::null_mut::<AnyObject>(), action: sel!(uppercaseWord:)];
        super::add(view, fmt, "fmt", top(20.0, 16.0, 80.0, 28.0));

        let new_btn: *mut AnyObject = msg_send![class(c"NSButton"), buttonWithTitle: ns("New Window"), target: target, action: sel!(newWindow:)];
        super::add(view, new_btn, "new-window", top(120.0, 16.0, 120.0, 28.0));
        let ask_btn: *mut AnyObject = msg_send![class(c"NSButton"), buttonWithTitle: ns("Ask"), target: target, action: sel!(ask:)];
        super::add(view, ask_btn, "ask", top(250.0, 16.0, 80.0, 28.0));
        let save_btn: *mut AnyObject = msg_send![class(c"NSButton"), buttonWithTitle: ns("Save…"), target: target, action: sel!(savePanel:)];
        super::add(view, save_btn, "save-panel", top(340.0, 16.0, 100.0, 28.0));

        let scroll: *mut AnyObject = msg_send![class(c"NSTextView"), scrollableTextView];
        let doc: *mut AnyObject = msg_send![scroll, documentView];
        let _: () = msg_send![doc, setIdentifier: ns("doc")];
        let _: () = msg_send![doc, setString: ns("hello world")];
        super::add(view, scroll, "doc-scroll", top(20.0, 60.0, 480.0, 110.0));

        let nscroll: *mut AnyObject = msg_send![class(c"NSTextView"), scrollableTextView];
        let notes: *mut AnyObject = msg_send![nscroll, documentView];
        let _: () = msg_send![notes, setIdentifier: ns("notes")];
        let _: () = msg_send![notes, setString: ns("read only")];
        let _: () = msg_send![notes, setEditable: false];
        super::add(view, nscroll, "notes-scroll", top(20.0, 180.0, 480.0, 50.0));

        // The sheet "Ask": a prefilled field and OK.
        let sheet = super::window("Ask", rect(0.0, 0.0, 360.0, 110.0));
        let sv: *mut AnyObject = msg_send![sheet, contentView];
        let field: *mut AnyObject =
            msg_send![class(c"NSTextField"), textFieldWithString: ns("/prefilled/path")];
        super::add(sv, field, "ask-path", rect(20.0, 60.0, 320.0, 24.0));
        let ok: *mut AnyObject = msg_send![class(c"NSButton"), buttonWithTitle: ns("OK"), target: target, action: sel!(askOK:)];
        super::add(sv, ok, "ask-ok", rect(250.0, 14.0, 90.0, 28.0));
        SHEET.lock().unwrap().0 = sheet;
        FIELD.lock().unwrap().0 = field;

        let _: () = msg_send![win, orderFront: std::ptr::null_mut::<AnyObject>()];
        let _: bool = msg_send![win, makeFirstResponder: doc];
    }
}

/// Make the editor the app's key and main window (after the other windows are ordered in).
pub unsafe fn make_main() {
    let ed = get(&EDITOR);
    let _: () = unsafe { msg_send![ed, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()] };
}
