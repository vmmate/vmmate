//! A `CAMetalLayer` shown by another process (PR1, `VMMATE_PRESENT_INPROC=1`,
//! docs/designs/present-inproc.md): the layer is the root of a remote `CAContext`, and the process
//! that owns the window (the presenter) shows the context's id with a `CALayerHost`. No pixel and no
//! Mach port crosses processes; the compositor draws the layer's drawables in place (Chromium's GPU
//! process does the same with its `CALayer` trees).
//!
//! CAContext is private QuartzCore API: every class and selector is checked at run time, and
//! [`RemoteContext::new`] returns None when any is missing (the caller keeps its copy path). The
//! game process has no AppKit run loop, so nothing commits implicit transactions: every property
//! change here runs inside [`transaction`], which commits and flushes, and the thread that presents
//! the layer's drawables calls [`flush_transactions`] after each present.

use crate::{Id, MetalLayer, Sel, retain};
use std::ffi::{c_char, c_void};

unsafe extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// `RTLD_DEFAULT` on Darwin.
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CgRect {
    origin: CgPoint,
    size: CgPoint,
}

/// Class `name` (NUL-terminated) when it exists and its class object answers every one of `sels`
/// (class methods).
fn class_with(name: &std::ffi::CStr, sels: &[Sel]) -> Option<Id> {
    // SAFETY: a NUL-terminated name; objc_getClass returns nil for an unknown class.
    let c = unsafe { crate::objc_getClass(name.as_ptr()) };
    if c.is_null() {
        return None;
    }
    let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: +[NSObject respondsToSelector:] on a class object asks for its class methods.
    sels.iter()
        .all(|&s| unsafe { responds(c, sel!("respondsToSelector:"), s) })
        .then_some(c)
}

/// Whether instances of class `c` answer `s`.
fn instances_answer(c: Id, s: Sel) -> bool {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: +[NSObject instancesRespondToSelector:] on a live class object.
    unsafe { f(c, sel!("instancesRespondToSelector:"), s) }
}

/// Whether object `obj` answers `s`.
fn answers(obj: Id, s: Sel) -> bool {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    // SAFETY: -[NSObject respondsToSelector:] on a live object.
    unsafe { f(obj, sel!("respondsToSelector:"), s) }
}

/// Runs `f` inside an explicit `CATransaction` without implicit animations, then commits and
/// flushes it (the process has no run loop to do either).
pub fn transaction<R>(f: impl FnOnce() -> R) -> R {
    let _pool = crate::Pool::new();
    let ca = class!("CATransaction");
    let plain = msg!(unsafe extern "C" fn(Id, Sel));
    let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
    // SAFETY: CATransaction class methods (QuartzCore, every macOS we run on).
    unsafe {
        plain(ca, sel!("begin"));
        set_bool(ca, sel!("setDisableActions:"), true);
    }
    let r = f();
    // SAFETY: as above; pairs with the begin.
    unsafe {
        plain(ca, sel!("commit"));
        plain(ca, sel!("flush"));
    }
    r
}

/// Commits what a thread without a run loop left in its implicit transaction (a drawable's
/// present): `+[CATransaction flush]`, cheap when nothing is pending.
pub fn flush_transactions() {
    let _pool = crate::Pool::new();
    let plain = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: +[CATransaction flush].
    unsafe { plain(class!("CATransaction"), sel!("flush")) };
}

/// A retained remote `CAContext` whose root layer is a [`MetalLayer`]. Dropping it invalidates the
/// context (the host shows nothing) and releases it.
pub struct RemoteContext(Ctx);

/// The +1 reference ([`RemoteContext`] invalidates before it is released).
struct Ctx(Id);
owned!(Ctx);

impl RemoteContext {
    /// A remote context showing `layer`, or None when this macOS has no usable CAContext (missing
    /// class or selectors) or the render server refused one. Tries
    /// `+remoteContextWithOptions:` first (no window-server connection), then
    /// `+contextWithCGSConnection:options:` with the process's main connection (Chromium's call).
    pub fn new(layer: &MetalLayer) -> Option<RemoteContext> {
        Self::with_root(layer.raw())
    }

    /// [`Self::new`] with `clip` as the root (its Metal layer inside it, cropped to its bounds).
    pub fn with_clip(clip: &ClipLayer) -> Option<RemoteContext> {
        Self::with_root(clip.raw())
    }

    fn with_root(root: Id) -> Option<RemoteContext> {
        let _pool = crate::Pool::new();
        let ctx_class = class_with(c"CAContext", &[])?;
        if !instances_answer(ctx_class, sel!("setLayer:"))
            || !instances_answer(ctx_class, sel!("contextId"))
        {
            return None;
        }
        let dict = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: +[NSDictionary dictionary] returns an autoreleased empty dictionary.
        let options = unsafe { dict(class!("NSDictionary"), sel!("dictionary")) };
        let mut raw: Id = std::ptr::null_mut();
        if class_with(c"CAContext", &[sel!("remoteContextWithOptions:")]).is_some() {
            let f = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
            // SAFETY: +[CAContext remoteContextWithOptions:] returns an autoreleased context or nil.
            raw = unsafe { f(ctx_class, sel!("remoteContextWithOptions:"), options) };
        }
        if raw.is_null()
            && class_with(c"CAContext", &[sel!("contextWithCGSConnection:options:")]).is_some()
        {
            // SAFETY: dlsym with a NUL-terminated name; the symbol is CoreGraphics' (SkyLight's).
            let main = unsafe { dlsym(RTLD_DEFAULT, c"CGSMainConnectionID".as_ptr()) };
            if !main.is_null() {
                // SAFETY: CGSMainConnectionID takes nothing and returns the connection id.
                let main: unsafe extern "C" fn() -> u32 = unsafe { std::mem::transmute(main) };
                // SAFETY: as above.
                let cid = unsafe { main() };
                let f = msg!(unsafe extern "C" fn(Id, Sel, u32, Id) -> Id);
                // SAFETY: +[CAContext contextWithCGSConnection:options:] returns an autoreleased
                // context or nil.
                raw = unsafe {
                    f(
                        ctx_class,
                        sel!("contextWithCGSConnection:options:"),
                        cid,
                        options,
                    )
                };
            }
        }
        if raw.is_null() {
            return None;
        }
        let ctx = RemoteContext(Ctx(retain(raw)));
        let set = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[CAContext setLayer:] with a live layer.
        transaction(|| unsafe { set(ctx.0.raw(), sel!("setLayer:"), root) });
        (ctx.id() != 0).then_some(ctx)
    }

    /// The context's id, which a `CALayerHost` in another process shows.
    pub fn id(&self) -> u32 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u32);
        // SAFETY: -[CAContext contextId] returns its uint32_t id.
        unsafe { f(self.0.raw(), sel!("contextId")) }
    }
}

impl Drop for RemoteContext {
    fn drop(&mut self) {
        let _pool = crate::Pool::new();
        let set = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let plain = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: -[CAContext setLayer:nil], then -invalidate where it exists.
        transaction(|| unsafe {
            set(self.0.raw(), sel!("setLayer:"), std::ptr::null_mut());
            if answers(self.0.raw(), sel!("invalidate")) {
                plain(self.0.raw(), sel!("invalidate"));
            }
        });
    }
}

/// Places `layer` in its superlayer at (`x`, `y`) with size `w` x `h`, anchored at its bottom-left
/// corner. Call inside [`transaction`].
fn place(layer: Id, [x, y, w, h]: [f64; 4]) {
    let point = msg!(unsafe extern "C" fn(Id, Sel, CgPoint));
    let rect = msg!(unsafe extern "C" fn(Id, Sel, CgRect));
    // SAFETY: CALayer anchorPoint, position and bounds setters (CGPoint/CGRect by value) on a live
    // layer.
    unsafe {
        point(layer, sel!("setAnchorPoint:"), CgPoint { x: 0.0, y: 0.0 });
        point(layer, sel!("setPosition:"), CgPoint { x, y });
        rect(
            layer,
            sel!("setBounds:"),
            CgRect {
                origin: CgPoint { x: 0.0, y: 0.0 },
                size: CgPoint { x: w, y: h },
            },
        );
    }
}

/// A plain `CALayer` that clips its sublayers to its bounds (`masksToBounds`): the root of a remote
/// context whose Metal layer reaches past the frame's surface (`VMMATE_PRESENT_INPROC_CROP`).
pub struct ClipLayer(Id);
owned!(ClipLayer);

impl ClipLayer {
    /// A clipping layer holding `child` (None: no CALayer).
    pub fn new(child: &MetalLayer) -> Option<ClipLayer> {
        let _pool = crate::Pool::new();
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: +[CALayer new] returns a +1 layer (or nil).
        let raw = unsafe { new(crate::class("CALayer"), sel!("new")) };
        if raw.is_null() {
            return None;
        }
        let clip = ClipLayer(raw);
        let flag = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let add = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[CALayer setMasksToBounds:] and -addSublayer: (which retains the child) on live
        // layers.
        transaction(|| unsafe {
            flag(clip.0, sel!("setMasksToBounds:"), true);
            add(clip.0, sel!("addSublayer:"), child.raw());
        });
        Some(clip)
    }

    /// Places the clipping layer in its remote host as [`MetalLayer::set_placement`] does (not
    /// opaque: it has no contents of its own). Call inside [`transaction`].
    pub fn set_placement(&self, at: [f64; 4]) {
        place(self.0, at);
    }
}

impl MetalLayer {
    /// Places the layer in its superlayer (or its remote host) at (`x`, `y`) with size `w` x `h`,
    /// anchored at its bottom-left corner, opaque. Call inside [`transaction`].
    pub fn set_placement(&self, at: [f64; 4]) {
        place(self.raw(), at);
        let flag = msg!(unsafe extern "C" fn(Id, Sel, bool));
        // SAFETY: -[CALayer setOpaque:] on a live layer.
        unsafe { flag(self.raw(), sel!("setOpaque:"), true) };
    }

    /// Core Animation scales the layer's drawables with the nearest filter (`kCAFilterNearest`)
    /// or the linear one (its default) where they differ from its bounds. Call inside
    /// [`transaction`].
    pub fn set_nearest_filter(&self, nearest: bool) {
        let _pool = crate::Pool::new();
        let set = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let name = crate::ns_string(if nearest { "nearest" } else { "linear" });
        // SAFETY: CALayer magnificationFilter / minificationFilter setters (an NSString each, an
        // autoreleased one the setters copy).
        unsafe {
            set(self.raw(), sel!("setMagnificationFilter:"), name);
            set(self.raw(), sel!("setMinificationFilter:"), name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Device, PixelFormat, Pool};

    /// A remote context takes a CAMetalLayer as its root from a thread with no run loop and gets
    /// an id; the layer still vends and presents drawables (the feed's use), and dropping the
    /// context does not disturb the layer.
    #[test]
    fn remote_context_hosts_a_metal_layer_off_the_main_thread() {
        vmmate_gpulock::gpu_test_guard!();
        std::thread::spawn(|| {
            let _pool = Pool::new();
            let dev = Device::system_default().expect("Metal device");
            let layer = MetalLayer::new_offscreen().expect("CAMetalLayer");
            layer.set_device(&dev);
            layer.set_pixel_format(PixelFormat::Bgra8Unorm);
            layer.set_drawable_size(64, 32);
            transaction(|| layer.set_placement([10.0, 20.0, 64.0, 32.0]));
            let ctx = RemoteContext::new(&layer).expect("CAContext on this macOS");
            assert_ne!(ctx.id(), 0);
            let other = RemoteContext::new(&layer).expect("second context");
            assert_ne!(other.id(), ctx.id(), "ids are per context");
            drop(other);
            let queue = dev.new_queue().unwrap();
            for _ in 0..3 {
                let d = layer.next_drawable().expect("drawable");
                let mut cb = queue.command_buffer();
                cb.present_drawable(&d);
                cb.commit();
                cb.wait().unwrap();
                flush_transactions();
            }
            drop(ctx);
        })
        .join()
        .unwrap();
    }
}
