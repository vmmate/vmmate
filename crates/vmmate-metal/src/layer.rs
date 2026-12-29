//! `CAMetalLayer` presentation: a window's layer (winemac's client-surface Metal view)
//! and its drawables. CAMetalLayer and its drawables may be used from any thread
//! (Apple: the layer is built for off-main-thread rendering); nextDrawable returns an
//! autoreleased object, so it runs inside an autorelease pool here.

use crate::{
    CommandBuffer, Device, Id, PixelFormat, Pool, ResidencySet, Sel, StorageMode, Texture,
    TextureType,
};
use crate::{TextureUsage, retain};

/// CGSize (two doubles: an HFA passed in d0/d1 on arm64, xmm0/xmm1 on x86_64).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct CgSize {
    width: f64,
    height: f64,
}

/// HDR1 (docs/designs/hdr-edr.md): how a layer's drawables are encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LayerColor {
    /// No colour space, no EDR, no metadata: a layer as created (today's presents).
    Sdr,
    /// `kCGColorSpaceITUR_2100_PQ` with extended dynamic range (HDR10 swap chains).
    Pq,
    /// `kCGColorSpaceExtendedLinearSRGB` with extended dynamic range (scRGB swap chains).
    ExtendedLinearSrgb,
}

/// `CAEDRMetadata` HDR10 content: the SEI mastering display colour volume (24 bytes) and content
/// light level (4 bytes), big-endian, None for the system's defaults, and the nits a float
/// buffer value of 1.0 stands for (ignored by the system for normalized formats such as PQ).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EdrMetadata {
    pub display: Option<[u8; 24]>,
    pub content: Option<[u8; 4]>,
    pub optical_output_scale: f32,
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGColorSpaceITUR_2100_PQ: Id;
    static kCGColorSpaceExtendedLinearSRGB: Id;
    fn CGColorSpaceCreateWithName(name: Id) -> Id;
    fn CGColorSpaceRelease(space: Id);
    fn CGColorSpaceCopyName(space: Id) -> Id;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFEqual(a: Id, b: Id) -> u8;
    fn CFRelease(obj: *const std::ffi::c_void);
}

/// An autoreleased `NSData` copy of `bytes` (call inside a pool), or nil for None.
fn ns_data(bytes: Option<&[u8]>) -> Id {
    let Some(b) = bytes else {
        return std::ptr::null_mut();
    };
    let f = msg!(unsafe extern "C" fn(Id, Sel, *const u8, usize) -> Id);
    // SAFETY: +[NSData dataWithBytes:length:] copies `b.len()` readable bytes.
    unsafe {
        f(
            class!("NSData"),
            sel!("dataWithBytes:length:"),
            b.as_ptr(),
            b.len(),
        )
    }
}

/// An autoreleased HDR10 `CAEDRMetadata` for `m` (call inside a pool), or nil where the system
/// has none to offer (`+[CAEDRMetadata isAvailable]`, macOS 13+, says no).
fn edr_metadata(m: &EdrMetadata) -> Id {
    let cls = class!("CAEDRMetadata");
    let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    let get_bool = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
    // SAFETY: class-object respondsToSelector: and the BOOL class getter it vouches for.
    let usable = unsafe {
        !responds(cls, sel!("respondsToSelector:"), sel!("isAvailable"))
            || get_bool(cls, sel!("isAvailable"))
    };
    if !usable {
        return std::ptr::null_mut();
    }
    let display = ns_data(m.display.as_ref().map(|d| &d[..]));
    let content = ns_data(m.content.as_ref().map(|c| &c[..]));
    let make = msg!(unsafe extern "C" fn(Id, Sel, Id, Id, f32) -> Id);
    // SAFETY: +[CAEDRMetadata HDR10MetadataWithDisplayInfo:contentInfo:opticalOutputScale:]
    // (macOS 10.15) takes nullable NSData and a float; it returns an autoreleased object.
    unsafe {
        make(
            cls,
            sel!("HDR10MetadataWithDisplayInfo:contentInfo:opticalOutputScale:"),
            display,
            content,
            m.optical_output_scale,
        )
    }
}

/// A retained `CAMetalLayer`.
pub struct MetalLayer(Id);
owned!(MetalLayer);

impl MetalLayer {
    /// Takes a new reference on `layer`.
    ///
    /// # Safety
    /// `layer` is a live `CAMetalLayer` (or nil: returns None).
    pub unsafe fn retain(layer: Id) -> Option<MetalLayer> {
        (!layer.is_null()).then(|| MetalLayer(retain(layer)))
    }

    /// A new layer in no window (tests: it still vends drawables). Links QuartzCore.
    pub fn new_offscreen() -> Option<MetalLayer> {
        #[link(name = "QuartzCore", kind = "framework")]
        unsafe extern "C" {}
        let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: +[CAMetalLayer new] returns a +1 layer (or nil).
        let raw = unsafe { new(crate::class("CAMetalLayer"), sel!("new")) };
        (!raw.is_null()).then_some(MetalLayer(raw))
    }

    /// Renders into this layer with `device` (the layer's drawables come from it).
    pub fn set_device(&self, device: &Device) {
        let set = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[CAMetalLayer setDevice:] with a live device.
        unsafe { set(self.0, sel!("setDevice:"), device.raw()) };
    }

    /// The drawables' pixel format (BGRA8Unorm or BGRA8Unorm_sRGB here).
    pub fn set_pixel_format(&self, f: PixelFormat) {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        // SAFETY: CAMetalLayer pixelFormat getter/setter with a format layers accept.
        unsafe {
            if get(self.0, sel!("pixelFormat")) != f as usize {
                set(self.0, sel!("setPixelFormat:"), f as usize);
            }
        }
    }

    /// Drawables of `width` x `height` pixels (the layer scales them to its bounds).
    pub fn set_drawable_size(&self, width: u32, height: u32) {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> CgSize);
        let set = msg!(unsafe extern "C" fn(Id, Sel, CgSize));
        let want = CgSize {
            width: f64::from(width),
            height: f64::from(height),
        };
        // SAFETY: CAMetalLayer drawableSize getter/setter (CGSize by value).
        unsafe {
            if get(self.0, sel!("drawableSize")) != want {
                set(self.0, sel!("setDrawableSize:"), want);
            }
        }
    }

    /// Presents wait for the display's refresh (`displaySyncEnabled`), or not (DXGI
    /// sync interval 0).
    pub fn set_display_sync(&self, on: bool) {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        let set = msg!(unsafe extern "C" fn(Id, Sel, bool));
        // SAFETY: CAMetalLayer displaySyncEnabled getter/setter (macOS 10.13+).
        unsafe {
            if get(self.0, sel!("displaySyncEnabled")) != on {
                set(self.0, sel!("setDisplaySyncEnabled:"), on);
            }
        }
    }

    /// Drawables the layer keeps in its pool (`maximumDrawableCount`, macOS 10.13.2+): 2 or 3
    /// (the default); other values are ignored. Two leave one drawable on screen and one being
    /// drawn, so an image queues behind one refresh less (BET-PRESENT C0).
    pub fn set_maximum_drawable_count(&self, n: usize) {
        if !(2..=3).contains(&n) {
            return;
        }
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
        // SAFETY: CAMetalLayer maximumDrawableCount getter/setter (NSUInteger), value checked.
        unsafe {
            if get(self.0, sel!("maximumDrawableCount")) != n {
                set(self.0, sel!("setMaximumDrawableCount:"), n);
            }
        }
    }

    /// The layer's `maximumDrawableCount`.
    pub fn maximum_drawable_count(&self) -> usize {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: CAMetalLayer maximumDrawableCount getter.
        unsafe { get(self.0, sel!("maximumDrawableCount")) }
    }

    /// HDR1: the drawables' colour space, `wantsExtendedDynamicRangeContent` and `EDRMetadata`
    /// (None, or `Sdr`: no metadata) in one explicit Core Animation transaction, flushed: the
    /// caller may be a thread without a run loop (the layer feed's). Set before `next_drawable`
    /// (Apple's rule for EDRMetadata). `Sdr` puts back a new layer's values.
    pub fn set_color(&self, color: LayerColor, meta: Option<&EdrMetadata>) {
        let _pool = Pool::new();
        let plain = msg!(unsafe extern "C" fn(Id, Sel));
        let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
        let set_id = msg!(unsafe extern "C" fn(Id, Sel, Id));
        let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
        let txn = class!("CATransaction");
        // SAFETY: CATransaction class methods; CGColorSpaceCreateWithName with CoreGraphics'
        // own name constants returns +1 (released after the layer retained it); the layer's
        // colorspace / wantsExtendedDynamicRangeContent / EDRMetadata setters (macOS 10.11 and
        // 10.15, EDRMetadata checked) take nullable values.
        unsafe {
            plain(txn, sel!("begin"));
            set_bool(txn, sel!("setDisableActions:"), true);
            let space = match color {
                LayerColor::Sdr => std::ptr::null_mut(),
                LayerColor::Pq => CGColorSpaceCreateWithName(kCGColorSpaceITUR_2100_PQ),
                LayerColor::ExtendedLinearSrgb => {
                    CGColorSpaceCreateWithName(kCGColorSpaceExtendedLinearSRGB)
                }
            };
            set_id(self.0, sel!("setColorspace:"), space);
            if !space.is_null() {
                CGColorSpaceRelease(space);
            }
            set_bool(
                self.0,
                sel!("setWantsExtendedDynamicRangeContent:"),
                color != LayerColor::Sdr,
            );
            if responds(self.0, sel!("respondsToSelector:"), sel!("setEDRMetadata:")) {
                let m = match (color, meta) {
                    (LayerColor::Sdr, _) | (_, None) => std::ptr::null_mut(),
                    (_, Some(m)) => edr_metadata(m),
                };
                set_id(self.0, sel!("setEDRMetadata:"), m);
            }
            plain(txn, sel!("commit"));
        }
        crate::remote::flush_transactions();
    }

    /// The layer's colour state as Core Animation holds it: the colour space it was given
    /// (Sdr: nil; None: one [`LayerColor`] does not name), `wantsExtendedDynamicRangeContent`, and
    /// whether it has `EDRMetadata` (tests).
    pub fn color_state(&self) -> (Option<LayerColor>, bool, bool) {
        let _pool = Pool::new();
        let get_id = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let get_bool = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
        // SAFETY: the getters of the properties [`Self::set_color`] sets; colorspace is a
        // non-owned CGColorSpaceRef; CGColorSpaceCopyName returns +1 or NULL.
        unsafe {
            let space = get_id(self.0, sel!("colorspace"));
            let color = if space.is_null() {
                Some(LayerColor::Sdr)
            } else {
                let name = CGColorSpaceCopyName(space);
                let is = |c: Id| !name.is_null() && CFEqual(name, c) != 0;
                let c = if is(kCGColorSpaceITUR_2100_PQ) {
                    Some(LayerColor::Pq)
                } else if is(kCGColorSpaceExtendedLinearSRGB) {
                    Some(LayerColor::ExtendedLinearSrgb)
                } else {
                    None
                };
                if !name.is_null() {
                    CFRelease(name);
                }
                c
            };
            let edr = get_bool(self.0, sel!("wantsExtendedDynamicRangeContent"));
            let meta = responds(self.0, sel!("respondsToSelector:"), sel!("EDRMetadata"))
                && !get_id(self.0, sel!("EDRMetadata")).is_null();
            (color, edr, meta)
        }
    }

    /// Whether the layer's drawables are framebuffer-only (`framebufferOnly`, default true).
    /// Setting false lets tests read back a drawable's texture directly.
    pub fn set_framebuffer_only(&self, on: bool) {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        let set = msg!(unsafe extern "C" fn(Id, Sel, bool));
        // SAFETY: CAMetalLayer framebufferOnly getter/setter.
        unsafe {
            if get(self.0, sel!("framebufferOnly")) != on {
                set(self.0, sel!("setFramebufferOnly:"), on);
            }
        }
    }

    /// The layer's residency set (`residencySet`, macOS 26+): keeps the layer's drawable
    /// textures resident when attached to an MTL4 command buffer (`use_residency_set`). None on
    /// older macOS, before `set_device`, or when the device does not support residency sets.
    pub fn residency_set(&self) -> Option<ResidencySet> {
        if !crate::sampler::responds(self.0, sel!("residencySet")) {
            return None;
        }
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[CAMetalLayer residencySet] (macOS 26+, checked above) returns a non-owned
        // id<MTLResidencySet> or nil; we retain our own reference before `_pool` drains.
        let r = unsafe { get(self.0, sel!("residencySet")) };
        (!r.is_null()).then(|| ResidencySet::from_retained(retain(r)))
    }

    /// The next drawable (None: none became free within the layer's timeout, 1 s).
    pub fn next_drawable(&self) -> Option<Drawable> {
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[CAMetalLayer nextDrawable] returns an autoreleased drawable or nil; we
        // take our own reference before `_pool` drains.
        let d = unsafe { f(self.0, sel!("nextDrawable")) };
        (!d.is_null()).then(|| Drawable(retain(d)))
    }
}

/// A retained `CAMetalDrawable`.
pub struct Drawable(Id);
owned!(Drawable);

impl Drawable {
    /// The drawable's texture (render target of the layer's pixel format `format`, `width`
    /// x `height` from [`Drawable::size`]).
    pub fn texture(&self, (width, height): (u32, u32), format: PixelFormat) -> Texture {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[CAMetalDrawable texture] returns the drawable's texture (not owned).
        let t = unsafe { f(self.0, sel!("texture")) };
        Texture::from_raw(
            retain(t),
            format,
            TextureType::D2,
            (width, height),
            TextureUsage::RENDER_TARGET,
            StorageMode::Private,
        )
    }

    /// The drawable texture's MTLPixelFormat value.
    pub fn pixel_format_raw(&self) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let fmt = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[CAMetalDrawable texture] and -[MTLTexture pixelFormat].
        unsafe { fmt(f(self.0, sel!("texture")), sel!("pixelFormat")) }
    }

    /// The drawable texture's size in pixels.
    pub fn size(&self) -> (u32, u32) {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let dim = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: -[CAMetalDrawable texture] and -[MTLTexture width/height].
        unsafe {
            let t = f(self.0, sel!("texture"));
            (dim(t, sel!("width")) as u32, dim(t, sel!("height")) as u32)
        }
    }
}

/// A drawable's presented handler: called once, on a Metal thread, with the host time
/// (CACurrentMediaTime's seconds) the drawable reached the screen, or 0.0 when it never did.
pub type PresentedHandler = Box<dyn Fn(f64) + Send + Sync>;

/// The Objective-C block that carries a [`PresentedHandler`] (Apple's block ABI: a stack block
/// with copy and dispose helpers; Metal copies it to the heap, which takes one reference of the
/// captured handler, and disposes of that copy once it ran).
#[repr(C)]
struct PresentedBlock {
    isa: *const std::ffi::c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut PresentedBlock, Id),
    descriptor: *const BlockDescriptor,
    handler: *const PresentedHandler,
}

#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
    copy: unsafe extern "C" fn(*mut PresentedBlock, *const PresentedBlock),
    dispose: unsafe extern "C" fn(*const PresentedBlock),
}

/// BLOCK_HAS_COPY_DISPOSE.
const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;

unsafe extern "C" {
    static _NSConcreteStackBlock: [*const std::ffi::c_void; 32];
}

static PRESENTED_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<PresentedBlock>(),
    copy: presented_copy,
    dispose: presented_dispose,
};

unsafe extern "C" fn presented_invoke(block: *mut PresentedBlock, drawable: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> f64);
    // SAFETY: `block` is a live copy of a PresentedBlock whose handler it holds a reference of;
    // -[MTLDrawable presentedTime] (macOS 10.15.4+, as addPresentedHandler:) on the drawable
    // Metal passes.
    unsafe {
        let at = f(drawable, sel!("presentedTime"));
        (*(*block).handler)(at);
    }
}

unsafe extern "C" fn presented_copy(_dst: *mut PresentedBlock, src: *const PresentedBlock) {
    // SAFETY: the runtime copied the block's bytes into `dst`; the copy holds one more reference.
    unsafe { std::sync::Arc::increment_strong_count((*src).handler) };
}

unsafe extern "C" fn presented_dispose(block: *const PresentedBlock) {
    // SAFETY: drops the reference `presented_copy` took for this copy.
    unsafe { std::sync::Arc::decrement_strong_count((*block).handler) };
}

impl PresentedBlock {
    /// A stack block that borrows `handler` (a copy of it takes a reference of its own).
    fn new(handler: &std::sync::Arc<PresentedHandler>) -> PresentedBlock {
        PresentedBlock {
            isa: std::ptr::addr_of!(_NSConcreteStackBlock).cast(),
            flags: BLOCK_HAS_COPY_DISPOSE,
            reserved: 0,
            invoke: presented_invoke,
            descriptor: &PRESENTED_DESCRIPTOR,
            handler: std::sync::Arc::as_ptr(handler),
        }
    }
}

#[cfg(test)]
mod presented_block_tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    unsafe extern "C" {
        fn _Block_copy(b: *const std::ffi::c_void) -> *mut std::ffi::c_void;
        fn _Block_release(b: *const std::ffi::c_void);
    }

    /// The block ABI as the runtime sees it: Block_copy takes a reference of the handler
    /// (copy helper), invoking the copy calls the handler with presentedTime (0.0 from a nil
    /// drawable), and Block_release drops the reference (dispose helper).
    #[test]
    fn a_copied_block_calls_its_handler_and_releases_it() {
        let calls = Arc::new(AtomicU64::new(0));
        let c = calls.clone();
        let handler: Arc<PresentedHandler> = Arc::new(Box::new(move |at| {
            assert_eq!(at, 0.0);
            c.fetch_add(1, Ordering::Relaxed);
        }));
        let block = PresentedBlock::new(&handler);
        // SAFETY: a valid stack block with copy/dispose helpers; the copy is released below.
        let heap = unsafe { _Block_copy(std::ptr::addr_of!(block).cast()) };
        assert!(!heap.is_null());
        assert_eq!(Arc::strong_count(&handler), 2, "the copy holds a reference");
        // SAFETY: `heap` is a PresentedBlock copy; a nil drawable answers presentedTime 0.0.
        unsafe {
            let b = heap.cast::<PresentedBlock>();
            ((*b).invoke)(b, std::ptr::null_mut());
            _Block_release(heap);
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(
            Arc::strong_count(&handler),
            1,
            "the copy's reference is gone"
        );
    }
}

impl Drawable {
    /// Schedules this drawable to be shown (`-[MTLDrawable present]`), after its queue
    /// signalled it (`Mtl4Queue::signal_drawable`).
    pub fn present(&self) {
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: -[MTLDrawable present] on a live drawable.
        unsafe { f(self.0, sel!("present")) };
    }

    /// Calls `handler` once this drawable was shown or dropped (`addPresentedHandler:`, set
    /// before it is presented); false where the system has no presented handlers.
    pub fn on_presented(&self, handler: PresentedHandler) -> bool {
        if !crate::sampler::responds(self.0, sel!("addPresentedHandler:")) {
            return false;
        }
        let handler = std::sync::Arc::new(handler);
        let block = PresentedBlock::new(&handler);
        let f = msg!(unsafe extern "C" fn(Id, Sel, *const PresentedBlock));
        // SAFETY: -[MTLDrawable addPresentedHandler:] copies the block (Block_copy, which calls
        // presented_copy) before it returns; `handler` outlives the stack block.
        unsafe { f(self.0, sel!("addPresentedHandler:"), &block) };
        true
    }
}

impl CommandBuffer {
    /// Schedules `d` to be shown once this command buffer's work has completed.
    pub fn present_drawable(&mut self, d: &Drawable) {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
        // SAFETY: -[MTLCommandBuffer presentDrawable:] retains the drawable.
        unsafe { f(self.raw, sel!("presentDrawable:"), d.0) };
    }

    /// Schedules `d` to be shown at host time `at` (seconds of `mach_absolute_time`,
    /// CACurrentMediaTime's clock; [`crate::displaylink::continuous_ns_to_host_seconds`]) or
    /// the first refresh after it, once this command buffer's work has completed.
    pub fn present_drawable_at(&mut self, d: &Drawable, at: f64) {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, f64));
        // SAFETY: -[MTLCommandBuffer presentDrawable:atTime:] (CFTimeInterval) retains the
        // drawable.
        unsafe { f(self.raw, sel!("presentDrawable:atTime:"), d.0, at) };
    }

    /// Schedules `d` to be shown once the previous drawable of its layer was shown for at
    /// least `secs` (a variable-rate display then follows the presents) and this command
    /// buffer's work has completed.
    pub fn present_drawable_after(&mut self, d: &Drawable, secs: f64) {
        assert!(!self.committed, "encoding into a committed command buffer");
        self.end_encoding();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, f64));
        // SAFETY: -[MTLCommandBuffer presentDrawable:afterMinimumDuration:] (macOS 10.15.4+)
        // retains the drawable.
        unsafe {
            f(
                self.raw,
                sel!("presentDrawable:afterMinimumDuration:"),
                d.0,
                secs,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::{EdrMetadata, LayerColor, MetalLayer};

    /// HDR1: the colour states round trip, a drawable of each HDR format comes back in that
    /// format (the layer takes them), and SDR puts a new layer's values back.
    #[test]
    fn layer_takes_hdr_colour_states() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let layer = MetalLayer::new_offscreen().expect("CAMetalLayer");
        assert_eq!(layer.color_state(), (Some(LayerColor::Sdr), false, false));
        layer.set_device(&dev);
        layer.set_drawable_size(16, 8);
        let meta = EdrMetadata {
            display: Some([
                0x21, 0x34, 0x9B, 0xAA, 0x19, 0x96, 0x08, 0xFC, 0x8A, 0x48, 0x39, 0x08, 0x3D, 0x13,
                0x40, 0x42, 0, 0x98, 0x96, 0x80, 0, 0, 0, 50,
            ]),
            content: Some([0x03, 0xE8, 0x01, 0x90]),
            optical_output_scale: 80.0,
        };
        for (color, format) in [
            (LayerColor::Pq, PixelFormat::Bgr10a2Unorm),
            (LayerColor::ExtendedLinearSrgb, PixelFormat::Rgba16Float),
        ] {
            layer.set_pixel_format(format);
            layer.set_color(color, Some(&meta));
            let (c, edr, m) = layer.color_state();
            assert_eq!((c, edr), (Some(color), true));
            assert!(m, "EDRMetadata set (CAEDRMetadata available on macOS 13+)");
            let d = layer.next_drawable().expect("an HDR drawable");
            assert_eq!(d.pixel_format_raw(), format as usize);
        }
        layer.set_color(LayerColor::ExtendedLinearSrgb, None);
        assert_eq!(
            layer.color_state(),
            (Some(LayerColor::ExtendedLinearSrgb), true, false)
        );
        layer.set_pixel_format(PixelFormat::Bgra8Unorm);
        layer.set_color(LayerColor::Sdr, Some(&meta));
        assert_eq!(layer.color_state(), (Some(LayerColor::Sdr), false, false));
    }
    use crate::{ColorTarget, Device, Layers, Load, PixelFormat, Pool, RenderPass};

    /// A window-less CAMetalLayer still vends drawables: configure one, clear a drawable,
    /// present it, and check the CGSize/BOOL property round trips.
    #[test]
    fn layer_vends_and_presents_drawables() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let layer = MetalLayer::new_offscreen().expect("CAMetalLayer");
        layer.set_device(&dev);
        layer.set_pixel_format(PixelFormat::Bgra8Unorm);
        layer.set_drawable_size(64, 32);
        layer.set_display_sync(false);
        layer.set_display_sync(true);
        let queue = dev.new_queue().unwrap();
        for _ in 0..4 {
            let d = layer.next_drawable().expect("drawable");
            assert_eq!(d.size(), (64, 32));
            let t = d.texture(d.size(), PixelFormat::Bgra8Unorm);
            let mut cb = queue.command_buffer();
            let colors = [Some(ColorTarget {
                texture: &t,
                load: Load::Clear([0.0, 0.0, 1.0, 1.0]),
                layers: Layers::SINGLE,
            })];
            cb.render_pass(&RenderPass::colors(&colors));
            cb.present_drawable(&d);
            cb.commit();
            cb.wait().unwrap();
        }
    }
}
