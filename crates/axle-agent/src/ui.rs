//! Axle's own windows (the overlay, the grant prompt) live on the main thread, which runs
//! `NSApp`. These helpers hop there and carry the Cocoa geometry types.

use std::ffi::c_void;

use objc2::msg_send;
use objc2::runtime::AnyObject;

use crate::ax::class;

extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

pub fn on_main(f: Box<dyn FnOnce() + Send>) {
    extern "C" fn run(ctx: *mut c_void) {
        let f: Box<Box<dyn FnOnce() + Send>> =
            unsafe { Box::from_raw(ctx as *mut Box<dyn FnOnce() + Send>) };
        f();
    }
    let ctx = Box::into_raw(Box::new(f)) as *mut c_void;
    unsafe { dispatch_async_f(&_dispatch_main_q as *const c_void, ctx, run) };
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CgPoint {
    pub x: f64,
    pub y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CgSize {
    pub w: f64,
    pub h: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CgRect {
    pub o: CgPoint,
    pub s: CgSize,
}

unsafe impl objc2::Encode for CgPoint {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGPoint", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::Encode for CgSize {
    const ENCODING: objc2::Encoding = objc2::Encoding::Struct("CGSize", &[f64::ENCODING, f64::ENCODING]);
}

unsafe impl objc2::Encode for CgRect {
    const ENCODING: objc2::Encoding =
        objc2::Encoding::Struct("CGRect", &[CgPoint::ENCODING, CgSize::ENCODING]);
}

pub fn ns(s: &str) -> *mut AnyObject {
    let c = std::ffi::CString::new(s).unwrap_or_default();
    unsafe { msg_send![class(c"NSString"), stringWithUTF8String: c.as_ptr()] }
}
