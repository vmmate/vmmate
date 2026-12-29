//! Real-pixel capture of an app's macOS window (CoreGraphics), for content that never
//! reaches the Win32 window surface: OpenGL/Vulkan/Metal-backed swap chains (games, Qt
//! Quick, Chromium GPU). In-process BitBlt/PrintWindow sees those as an empty surface.
//! Needs the Screen Recording permission of the process that runs VMMate (the terminal
//! or IDE hosting Claude Code); without it macOS returns no image and we say so.

use std::ffi::{c_char, c_void};

use crate::error::{Error, Result};

type CFTypeRef = *const c_void;
type CFArrayRef = CFTypeRef;
type CFDictionaryRef = CFTypeRef;
type CFStringRef = CFTypeRef;
type CGImageRef = CFTypeRef;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(a: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFArrayRef, i: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(d: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(n: CFTypeRef, kind: isize, out: *mut c_void) -> bool;
    fn CFStringGetCString(s: CFStringRef, buf: *mut c_char, len: isize, enc: u32) -> bool;
    fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
    fn CFDataGetLength(d: CFTypeRef) -> isize;
    fn CFBooleanGetValue(b: CFTypeRef) -> bool;
    fn CFRelease(t: CFTypeRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGWindowNumber: CFStringRef;
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowName: CFStringRef;
    static kCGWindowLayer: CFStringRef;
    static kCGWindowBounds: CFStringRef;
    static kCGWindowIsOnscreen: CFStringRef;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CFArrayRef;
    fn CGWindowListCreateImage(bounds: CGRect, option: u32, window: u32, image: u32) -> CGImageRef;
    fn CGRectMakeWithDictionaryRepresentation(d: CFDictionaryRef, out: *mut CGRect) -> bool;
    fn CGImageGetWidth(i: CGImageRef) -> usize;
    fn CGImageGetHeight(i: CGImageRef) -> usize;
    fn CGImageGetBytesPerRow(i: CGImageRef) -> usize;
    fn CGImageGetBitsPerPixel(i: CGImageRef) -> usize;
    fn CGImageGetBitmapInfo(i: CGImageRef) -> u32;
    fn CGImageGetDataProvider(i: CGImageRef) -> CFTypeRef;
    fn CGDataProviderCopyData(p: CFTypeRef) -> CFTypeRef;
    fn CGPreflightScreenCaptureAccess() -> bool;
}

const LIST_ALL: u32 = 0;
const LIST_INCLUDING_WINDOW: u32 = 1 << 3;
const IMAGE_IGNORE_FRAMING: u32 = 1 << 0;
const IMAGE_NOMINAL_RESOLUTION: u32 = 1 << 4;
const NUMBER_SINT64: isize = 4;
const UTF8: u32 = 0x0800_0100;

#[derive(Debug, Clone)]
pub struct HostWindow {
    pub id: u32,
    pub pid: i32,
    pub title: String,
    pub layer: i64,
    pub width: f64,
    pub height: f64,
    pub onscreen: bool,
}

/// Whether macOS will hand this process window pixels (Screen Recording permission).
pub fn allowed() -> bool {
    // SAFETY: no arguments; only reads TCC state.
    unsafe { CGPreflightScreenCaptureAccess() }
}

fn num(d: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
    // SAFETY: d is a live CFDictionary; the value, if any, is borrowed (get rule).
    let v = unsafe { CFDictionaryGetValue(d, key) };
    if v.is_null() {
        return None;
    }
    let mut out = 0i64;
    // SAFETY: v is a CFNumber per the CGWindow key contract; out is a valid i64.
    unsafe { CFNumberGetValue(v, NUMBER_SINT64, (&raw mut out).cast()) }.then_some(out)
}

fn string(d: CFDictionaryRef, key: CFStringRef) -> String {
    // SAFETY: as in `num`; the value is a CFString when present.
    let v = unsafe { CFDictionaryGetValue(d, key) };
    if v.is_null() {
        return String::new();
    }
    let mut buf = [0 as c_char; 1024];
    // SAFETY: buf is writable for its length; CFStringGetCString NUL-terminates on success.
    if unsafe { CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, UTF8) } {
        // SAFETY: NUL-terminated by the successful call above.
        unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    }
}

/// Every window the window server knows about (titles are empty without permission).
pub fn windows() -> Vec<HostWindow> {
    // SAFETY: returns a +1 CFArray (or null) that we release below.
    let list = unsafe { CGWindowListCopyWindowInfo(LIST_ALL, 0) };
    if list.is_null() {
        return vec![];
    }
    let mut out = Vec::new();
    // SAFETY: list is a live CFArray of CFDictionary; statics are framework constants.
    unsafe {
        for i in 0..CFArrayGetCount(list) {
            let d = CFArrayGetValueAtIndex(list, i);
            let mut r = CGRect::default();
            let b = CFDictionaryGetValue(d, kCGWindowBounds);
            if !b.is_null() {
                CGRectMakeWithDictionaryRepresentation(b, &mut r);
            }
            let (Some(id), Some(pid)) = (num(d, kCGWindowNumber), num(d, kCGWindowOwnerPID)) else {
                continue;
            };
            let on = CFDictionaryGetValue(d, kCGWindowIsOnscreen);
            out.push(HostWindow {
                id: id as u32,
                pid: pid as i32,
                title: string(d, kCGWindowName),
                layer: num(d, kCGWindowLayer).unwrap_or(0),
                width: r.w,
                height: r.h,
                onscreen: !on.is_null() && CFBooleanGetValue(on),
            });
        }
        CFRelease(list);
    }
    out
}

/// Candidate windows for a Win32 window titled `title`, owned by one of `pids`, best
/// first: normal layer, on screen, same title, then largest. Apps such as Chromium own
/// several (hidden) windows, so callers try them in order.
pub fn candidates<'a>(wins: &'a [HostWindow], pids: &[i32], title: &str) -> Vec<&'a HostWindow> {
    let mut c: Vec<&HostWindow> = wins
        .iter()
        .filter(|w| w.layer == 0 && pids.contains(&w.pid) && w.width >= 8.0 && w.height >= 8.0)
        .collect();
    c.sort_by(|a, b| {
        let key = |w: &HostWindow| (w.onscreen, !title.is_empty() && w.title == title);
        key(b)
            .cmp(&key(a))
            .then((b.width * b.height).total_cmp(&(a.width * a.height)))
    });
    c
}

/// Capture one window (without its shadow, at 1x) as tightly packed RGB rows.
pub fn capture(window: u32) -> Result<(Vec<u8>, u32, u32)> {
    let fail = |m: &str| Error::HelperFailed(format!("host window capture: {m}"));
    // Never make macOS ask: without the permission CGWindowListCreateImage can raise the Screen
    // Recording prompt. vmmate never asks for Accessibility, Input Monitoring or Screen
    // Recording (docs/designs/mac-file-grants.md); it only uses a permission the person gave.
    if !allowed() {
        return Err(fail(
            "no Screen Recording permission for the app running VMMate; VMMate does not ask for it",
        ));
    }
    let null = CGRect {
        x: f64::INFINITY,
        y: f64::INFINITY,
        w: 0.0,
        h: 0.0,
    };
    // SAFETY: returns a +1 CGImage or null.
    let img = unsafe {
        CGWindowListCreateImage(
            null,
            LIST_INCLUDING_WINDOW,
            window,
            IMAGE_IGNORE_FRAMING | IMAGE_NOMINAL_RESOLUTION,
        )
    };
    if img.is_null() {
        return Err(fail(if allowed() {
            "no image (window not drawn yet, or gone)"
        } else {
            "no Screen Recording permission for the process running VMMate"
        }));
    }
    // SAFETY: img is a live CGImage until the CFRelease at the end.
    let res = unsafe {
        let (w, h) = (CGImageGetWidth(img), CGImageGetHeight(img));
        let (bpr, bpp, info) = (
            CGImageGetBytesPerRow(img),
            CGImageGetBitsPerPixel(img),
            CGImageGetBitmapInfo(img),
        );
        let data = CGDataProviderCopyData(CGImageGetDataProvider(img));
        let r = if data.is_null() || bpp != 32 || w == 0 || h == 0 {
            Err(fail("unsupported image"))
        } else {
            let len = CFDataGetLength(data) as usize;
            let bytes = std::slice::from_raw_parts(CFDataGetBytePtr(data), len);
            if len < bpr * (h - 1) + w * 4 {
                Err(fail("short image data"))
            } else {
                Ok((to_rgb(bytes, w, h, bpr, info), w as u32, h as u32))
            }
        };
        if !data.is_null() {
            CFRelease(data);
        }
        r
    };
    // SAFETY: img came from a Create call above.
    unsafe { CFRelease(img) };
    res
}

/// 32-bit CGImage rows -> RGB. Byte order 32-little stores the pixel word reversed
/// (premultiplied-first is then B,G,R,A in memory); otherwise alpha-first is A,R,G,B
/// and alpha-last R,G,B,A.
fn to_rgb(bytes: &[u8], w: usize, h: usize, bpr: usize, info: u32) -> Vec<u8> {
    let alpha = info & 0x1f; // kCGImageAlphaInfoMask
    let little = info & 0x7000 == 0x2000; // kCGBitmapByteOrder32Little
    let alpha_first = matches!(alpha, 2 | 4 | 6); // PremultipliedFirst, First, NoneSkipFirst
    let (r, g, b) = match (little, alpha_first) {
        (true, true) => (2, 1, 0),
        (true, false) => (3, 2, 1),
        (false, true) => (1, 2, 3),
        (false, false) => (0, 1, 2),
    };
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for px in bytes[y * bpr..y * bpr + w * 4].as_chunks::<4>().0 {
            out.extend_from_slice(&[px[r], px[g], px[b]]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(id: u32, pid: i32, title: &str, w: f64, h: f64, onscreen: bool) -> HostWindow {
        HostWindow {
            id,
            pid,
            title: title.into(),
            layer: 0,
            width: w,
            height: h,
            onscreen,
        }
    }

    #[test]
    fn ranks_onscreen_then_same_title_then_largest_of_our_processes_only() {
        let all = vec![
            win(1, 10, "SuperTux v0.7.0", 640.0, 480.0, true),
            win(2, 10, "", 1280.0, 800.0, true),
            win(3, 99, "SuperTux v0.7.0", 2000.0, 2000.0, true), // someone else's process
            win(4, 11, "SuperTux v0.7.0", 800.0, 600.0, true),
            win(5, 11, "SuperTux v0.7.0", 3000.0, 3000.0, false), // hidden
        ];
        let ids = |v: Vec<&HostWindow>| v.iter().map(|w| w.id).collect::<Vec<_>>();
        assert_eq!(
            ids(candidates(&all, &[10, 11], "SuperTux v0.7.0")),
            vec![4, 1, 2, 5]
        );
        assert_eq!(ids(candidates(&all, &[10], "No such title")), vec![2, 1]);
        assert!(candidates(&all, &[42], "SuperTux v0.7.0").is_empty());
    }

    #[test]
    fn pixel_orders() {
        let bgra = [30u8, 20, 10, 255];
        // premultiplied-first, 32-little: memory B,G,R,A
        assert_eq!(to_rgb(&bgra, 1, 1, 4, 2 | 0x2000), vec![10, 20, 30]);
        // alpha-last, big/default: R,G,B,A
        assert_eq!(to_rgb(&[10, 20, 30, 255], 1, 1, 4, 1), vec![10, 20, 30]);
        // alpha-first, big: A,R,G,B
        assert_eq!(to_rgb(&[255, 10, 20, 30], 1, 1, 4, 2), vec![10, 20, 30]);
    }
}
