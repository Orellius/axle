//! The general pasteboard: save every item and type, put our text on it (marked transient and
//! concealed so clipboard managers skip it), and put the user's items back afterwards.
//! axle never returns pasteboard contents to the caller.

use objc2::msg_send;
use objc2::runtime::AnyObject;

use crate::ax::{class, nsstr};
use crate::ui::ns;

fn general() -> *mut AnyObject {
    unsafe { msg_send![class(c"NSPasteboard"), generalPasteboard] }
}

/// What was on the pasteboard: per item, (type, data) pairs. The NSData objects are retained.
pub struct Saved {
    items: Vec<Vec<(String, *mut AnyObject)>>,
    /// changeCount right after our write; restore skips if someone else wrote since.
    ours: isize,
}

impl Drop for Saved {
    fn drop(&mut self) {
        for item in &self.items {
            for (_, d) in item {
                let _: () = unsafe { msg_send![*d, release] };
            }
        }
    }
}

/// (type, byte length) per item, for comparing pasteboard states without reading content out.
fn shape_now() -> Vec<Vec<(String, usize)>> {
    let mut out = Vec::new();
    unsafe {
        let arr: *mut AnyObject = msg_send![general(), pasteboardItems];
        let n: usize = if arr.is_null() { 0 } else { msg_send![arr, count] };
        for i in 0..n {
            let it: *mut AnyObject = msg_send![arr, objectAtIndex: i];
            let types: *mut AnyObject = msg_send![it, types];
            let tn: usize = if types.is_null() {
                0
            } else {
                msg_send![types, count]
            };
            let mut v = Vec::new();
            for j in 0..tn {
                let t: *mut AnyObject = msg_send![types, objectAtIndex: j];
                let d: *mut AnyObject = msg_send![it, dataForType: t];
                let len: usize = if d.is_null() { 0 } else { msg_send![d, length] };
                v.push((nsstr(t).unwrap_or_default(), len));
            }
            out.push(v);
        }
    }
    out
}

/// After `restore`: the pasteboard has the saved items, types and sizes again.
pub fn verify(saved: &Saved) -> Result<String, String> {
    let want: Vec<Vec<(String, usize)>> = saved
        .items
        .iter()
        .map(|it| {
            it.iter()
                .map(|(t, d)| (t.clone(), unsafe { msg_send![*d, length] }))
                .collect()
        })
        .collect();
    let now = shape_now();
    let types: usize = want.iter().map(Vec::len).sum();
    if now == want {
        Ok(format!(
            "{} item(s), {types} type(s) restored and verified",
            want.len()
        ))
    } else {
        Err(format!(
            "pasteboard after restore differs: {} item(s) now, {} saved",
            now.len(),
            want.len()
        ))
    }
}

pub fn change_count() -> isize {
    unsafe { msg_send![general(), changeCount] }
}

pub fn save() -> Saved {
    let mut items = Vec::new();
    unsafe {
        let pb = general();
        let arr: *mut AnyObject = msg_send![pb, pasteboardItems];
        let n: usize = if arr.is_null() { 0 } else { msg_send![arr, count] };
        for i in 0..n {
            let it: *mut AnyObject = msg_send![arr, objectAtIndex: i];
            let types: *mut AnyObject = msg_send![it, types];
            let tn: usize = if types.is_null() {
                0
            } else {
                msg_send![types, count]
            };
            let mut pairs = Vec::new();
            for j in 0..tn {
                let t: *mut AnyObject = msg_send![types, objectAtIndex: j];
                let d: *mut AnyObject = msg_send![it, dataForType: t];
                if !d.is_null() {
                    let _: *mut AnyObject = msg_send![d, retain];
                    pairs.push((nsstr(t).unwrap_or_default(), d));
                }
            }
            items.push(pairs);
        }
    }
    Saved { items, ours: -1 }
}

/// Replace the pasteboard with `text`. Returns the change count after the write.
pub fn put_text(saved: &mut Saved, text: &str) -> isize {
    unsafe {
        let pb = general();
        let _: isize = msg_send![pb, clearContents];
        let _: bool = msg_send![pb, setString: ns(text), forType: ns("public.utf8-plain-text")];
        let empty = ns("");
        let _: bool = msg_send![pb, setString: empty, forType: ns("org.nspasteboard.TransientType")];
        let _: bool = msg_send![pb, setString: empty, forType: ns("org.nspasteboard.ConcealedType")];
    }
    saved.ours = change_count();
    saved.ours
}

/// Put the saved items back, unless someone else changed the pasteboard after our write.
/// Returns false when it skipped.
pub fn restore(saved: &Saved) -> bool {
    if saved.ours >= 0 && change_count() != saved.ours {
        return false;
    }
    unsafe {
        let pb = general();
        let _: isize = msg_send![pb, clearContents];
        if saved.items.is_empty() {
            return true;
        }
        let objs: *mut AnyObject = msg_send![class(c"NSMutableArray"), array];
        for item in &saved.items {
            let it: *mut AnyObject = msg_send![class(c"NSPasteboardItem"), alloc];
            let it: *mut AnyObject = msg_send![it, init];
            for (t, d) in item {
                let _: bool = msg_send![it, setData: *d, forType: ns(t)];
            }
            let _: () = msg_send![objs, addObject: it];
            let _: () = msg_send![it, release];
        }
        let _: bool = msg_send![pb, writeObjects: objs];
    }
    true
}
