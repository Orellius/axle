//! Unified CoreGraphics C FFI declarations shared across `overlay`, `menubar`, `ghost_pip`,
//! and `capture`.

use std::ffi::c_void;

use core_foundation::base::CFTypeRef;

use crate::ax::CGRect;

pub type CGImageRef = *const c_void;

/// `kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big` (standard RGBA8).
pub const BITMAP_INFO_RGBA: u32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    pub fn CGColorSpaceCreateDeviceRGB() -> *const c_void;
    pub fn CGColorSpaceRelease(space: *const c_void);

    pub fn CGDataProviderCreateWithCFData(data: CFTypeRef) -> *const c_void;
    pub fn CGDataProviderCopyData(provider: *const c_void) -> CFTypeRef;
    pub fn CGDataProviderRelease(provider: *const c_void);

    pub fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    pub fn CGBitmapContextCreateImage(ctx: *mut c_void) -> CGImageRef;
    pub fn CGContextRelease(ctx: *mut c_void);

    pub fn CGImageCreate(
        width: usize,
        height: usize,
        bits_per_component: usize,
        bits_per_pixel: usize,
        bytes_per_row: usize,
        space: *const c_void,
        bitmap_info: u32,
        provider: *const c_void,
        decode: *const f64,
        should_interpolate: bool,
        intent: i32,
    ) -> CGImageRef;
    pub fn CGImageCreateWithImageInRect(image: CGImageRef, rect: CGRect) -> CGImageRef;
    pub fn CGImageGetWidth(image: CGImageRef) -> usize;
    pub fn CGImageGetHeight(image: CGImageRef) -> usize;
    pub fn CGImageGetBytesPerRow(image: CGImageRef) -> usize;
    pub fn CGImageGetBitsPerPixel(image: CGImageRef) -> usize;
    pub fn CGImageGetDataProvider(image: CGImageRef) -> *const c_void;
    pub fn CGImageRelease(image: CGImageRef);

    pub fn CGContextSetAllowsAntialiasing(ctx: *mut c_void, allow: bool);
    pub fn CGContextSetShouldAntialias(ctx: *mut c_void, should: bool);
    pub fn CGContextSetInterpolationQuality(ctx: *mut c_void, quality: i32);
    pub fn CGContextSetBlendMode(ctx: *mut c_void, mode: i32);
    pub fn CGContextSetRGBFillColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    pub fn CGContextSetRGBStrokeColor(ctx: *mut c_void, r: f64, g: f64, b: f64, a: f64);
    pub fn CGContextSetLineWidth(ctx: *mut c_void, width: f64);
    pub fn CGContextSetLineJoin(ctx: *mut c_void, join: i32);

    pub fn CGContextBeginPath(ctx: *mut c_void);
    pub fn CGContextMoveToPoint(ctx: *mut c_void, x: f64, y: f64);
    pub fn CGContextAddLineToPoint(ctx: *mut c_void, x: f64, y: f64);
    pub fn CGContextAddArcToPoint(ctx: *mut c_void, x1: f64, y1: f64, x2: f64, y2: f64, r: f64);
    pub fn CGContextAddArc(
        ctx: *mut c_void,
        x: f64,
        y: f64,
        radius: f64,
        start: f64,
        end: f64,
        clockwise: i32,
    );
    pub fn CGContextClosePath(ctx: *mut c_void);
    pub fn CGContextFillPath(ctx: *mut c_void);
    pub fn CGContextStrokePath(ctx: *mut c_void);

    pub fn CGContextDrawImage(ctx: *mut c_void, rect: CGRect, image: CGImageRef);
    pub fn CGContextStrokeRectWithWidth(ctx: *mut c_void, rect: CGRect, width: f64);
    pub fn CGContextFillRect(ctx: *mut c_void, rect: CGRect);
}
