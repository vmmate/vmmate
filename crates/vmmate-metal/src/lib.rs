//! VMMate's Metal backend (macOS side). Talks to Metal through the Objective-C runtime
//! directly (no bindings crate): every message send goes through `objc_msgSend` cast to
//! the exact function type, which arm64 requires (no variadic calls).
//!
//! Step 4a: device + Metal Shading Language compilation, used to verify every translated
//! shader against Apple's real compiler. Step 5: buffers, textures, render pipelines and
//! draws, tested in isolation (no Wine).
//!
//! Ownership: every wrapper owns one +1 reference and releases it on drop. Hot paths use
//! the `sel!`/`class!` caches and do not allocate.

#![cfg(target_os = "macos")]

use std::ffi::{CStr, CString, c_char, c_void};

pub type Id = *mut c_void;
type Sel = *const c_void;

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    fn MTLCreateSystemDefaultDevice() -> Id;
}

#[link(name = "Foundation", kind = "framework")]
unsafe extern "C" {}

// libdispatch (libSystem): the metallib bytes handed to newLibraryWithData:error:.
unsafe extern "C" {
    fn dispatch_data_create(
        buffer: *const c_void,
        size: usize,
        queue: *mut c_void,
        destructor: *const c_void,
    ) -> *mut c_void;
    fn dispatch_release(object: *mut c_void);
}

unsafe extern "C" {
    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *mut c_void,
        newlen: usize,
    ) -> i32;
}

/// Whether render encoders on `dev` take a depth test range (setDepthTestMinBound:maxBound:):
/// macOS 26 and the Apple10 GPU family (M5). Older GPUs answer the selector but trap or
/// ignore it, and Metal validation rejects the call ("device does not support depth bounds
/// testing", M2 on macOS 27.3).
pub fn depth_test_bounds_supported(dev: &Device) -> bool {
    os_major_version() >= 26 && dev.supports_family(1010)
}

/// macOS major version from `kern.osproductversion` ("14.5" -> 14), 0 if unknown.
///
/// Not `-[NSProcessInfo operatingSystemVersion]`: it returns a 24-byte struct, which on
/// x86_64 (winemagic.so runs under Rosetta) must go through `objc_msgSend_stret`; calling
/// plain `objc_msgSend` there corrupts the arguments and crashed the executor.
fn os_major_version() -> u32 {
    let mut buf = [0u8; 32];
    let mut len = buf.len();
    // SAFETY: NUL-terminated name, `buf`/`len` describe a writable buffer, no new value.
    let rc = unsafe {
        sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return 0;
    }
    let text = &buf[..len.min(buf.len())];
    text.iter()
        .take_while(|b| b.is_ascii_digit())
        .fold(0u32, |n, b| {
            n.saturating_mul(10).saturating_add(u32::from(b - b'0'))
        })
}

fn sel(name: &str) -> Sel {
    let c = CString::new(name).expect("selector");
    // SAFETY: valid NUL-terminated selector name.
    unsafe { sel_registerName(c.as_ptr()) }
}

fn class(name: &str) -> Id {
    let c = CString::new(name).expect("class");
    // SAFETY: valid NUL-terminated class name.
    unsafe { objc_getClass(c.as_ptr()) }
}

type Cache = std::sync::atomic::AtomicPtr<c_void>;

/// Selector `name` (NUL-terminated), registered on first use and cached in `cache`.
fn cached_sel(cache: &Cache, name: &'static str) -> Sel {
    use std::sync::atomic::Ordering::Relaxed;
    let mut s = cache.load(Relaxed);
    if s.is_null() {
        debug_assert!(name.ends_with('\0'));
        // SAFETY: NUL-terminated static name. sel_registerName is thread-safe and returns
        // the same pointer for the same name, so racing initialisers store one value.
        s = unsafe { sel_registerName(name.as_ptr().cast()) }.cast_mut();
        cache.store(s, Relaxed);
    }
    s
}

/// A selector registered once and cached in a static (no allocation on hot paths).
macro_rules! sel {
    ($name:literal) => {{
        static SEL: $crate::Cache = $crate::Cache::new(std::ptr::null_mut());
        $crate::cached_sel(&SEL, concat!($name, "\0"))
    }};
}

/// Class `name` (NUL-terminated), looked up on first use and cached in `cache`.
fn cached_class(cache: &Cache, name: &'static str) -> Id {
    use std::sync::atomic::Ordering::Relaxed;
    let mut c = cache.load(Relaxed);
    if c.is_null() {
        debug_assert!(name.ends_with('\0'));
        // SAFETY: NUL-terminated static name; classes are never unloaded.
        c = unsafe { objc_getClass(name.as_ptr().cast()) };
        assert!(!c.is_null(), "Objective-C class {name} missing");
        cache.store(c, Relaxed);
    }
    c
}

/// A class looked up once and cached in a static.
macro_rules! class {
    ($name:literal) => {{
        static CLS: $crate::Cache = $crate::Cache::new(std::ptr::null_mut());
        $crate::cached_class(&CLS, concat!($name, "\0"))
    }};
}

/// `objc_msgSend` with the exact signature `F` (arm64 forbids calling it variadically).
macro_rules! msg {
    ($ty:ty) => {
        // SAFETY: objc_msgSend is called through the signature of the message sent.
        unsafe { std::mem::transmute::<unsafe extern "C" fn(), $ty>($crate::objc_msgSend) }
    };
}

/// Implements `raw()`, release-on-drop and Send + Sync for a wrapper owning one +1
/// reference (only used for Metal objects Apple documents as thread-safe).
macro_rules! owned {
    ($name:ident) => {
        // SAFETY: the wrapped Metal object is thread-safe per Apple's documentation.
        unsafe impl Send for $name {}
        // SAFETY: as above.
        unsafe impl Sync for $name {}

        impl $name {
            pub fn raw(&self) -> $crate::Id {
                self.0
            }
        }

        impl Drop for $name {
            fn drop(&mut self) {
                $crate::release(self.0);
            }
        }
    };
}

mod blit;
mod buffer;
mod compute;
pub mod counters;
mod depth;
pub mod displaylink;
mod draw;
mod event;
mod heap;
pub mod hold;
mod iosurface;
mod layer;
mod maxcompile;
mod metalfx;
mod mtl4;
mod mtl4cmd;
mod mtl4enc;
#[cfg(test)]
mod mtl4probe;
mod pipeline;
pub mod remote;
mod residency;
mod sampler;
mod sparse;
mod texture;
pub mod tile;
pub mod timing;
pub mod untracked;
pub use blit::{Aspect, BlitEncoder};
pub use buffer::{Buffer, buffers_created};
pub use compute::{ComputeEncoder, ComputePipeline};
pub use depth::{DepthStencilDesc, DepthStencilState, Stencil, StencilFace, StencilOp};
pub use draw::{
    Attachment, ColorTarget, CommandBuffer, CullMode, DepthClip, DepthTarget, FillMode, IndexType,
    Layers, Load, Primitive, Queue, RenderEncoder, RenderPass, Store, VisibilityMode, Winding,
    take_kept,
};

/// Attachment bits of what a render encoder's draws can write ([`RenderEncoder::writes`],
/// [`RenderPipeline::writes`], [`DepthStencilState::writes`]).
pub mod writes {
    /// Colour attachments 0-7 (bit i).
    pub const COLORS: u16 = 0xff;
    pub const DEPTH: u16 = 1 << 8;
    pub const STENCIL: u16 = 1 << 9;
    /// Every attachment.
    pub const ALL: u16 = COLORS | DEPTH | STENCIL;
    /// The pipeline rasterizes (its draws reach the attachments at all).
    pub const RASTER: u16 = 1 << 15;
}
pub use event::{Completion, SharedEvent};
pub use heap::{Heap, SizeAndAlign};
pub use iosurface::{IoSurface, SurfaceUse, plane_fits};
pub use layer::{Drawable, EdrMetadata, LayerColor, MetalLayer};
pub use metalfx::{
    ColorMode, FrameInterpolator, FrameInterpolatorDesc, FxCaps, InterpolatorFrame,
    METALFX_JITTER_SIGN, SpatialDesc, SpatialScaler, TemporalDesc, TemporalFrame, TemporalScaler,
    color_format_ok as fx_color_format_ok, depth_format_ok as fx_depth_format_ok,
    motion_format_ok as fx_motion_format_ok, reactive_format_ok as fx_reactive_format_ok,
};
pub use mtl4::{Mtl4Compiler, Mtl4PipelineDesc};
pub use mtl4cmd::{
    ArgumentTable, ArgumentTableDesc, CbState, CommitFeedback, CommitHandler, CounterHeap, Fence,
    MAX_TABLE_BUFFERS, MAX_TABLE_SAMPLERS, MAX_TABLE_TEXTURES, Mtl4Allocator, Mtl4CommandBuffer,
    Mtl4Queue, RenderStages, Stages, TimestampGranularity, Visibility,
};
pub use mtl4enc::{
    ColorAttachmentMap, MAX_VIEWPORTS, Mtl4ComputeEncoder, Mtl4Pass, Mtl4RenderEncoder, PassColor,
    PassDepth, PassResolve, PassStencil, RenderEncoderOptions, StoreAction,
};
pub use pipeline::{
    AttachmentBlend, Blend, BlendFactor, BlendOp, DYNAMIC_STRIDE, MeshPipelineDesc, PipelineDesc,
    RenderPipeline, Tessellation, VertexAttribute, VertexFormat, VertexLayout, write_mask,
};
pub use residency::ResidencySet;
pub use sampler::{
    AddressMode, BorderColor, CompareFunction, Filter, MipFilter, Sampler, SamplerDesc,
};
pub use sparse::{SparsePage, TileMap, TileQueue};
pub use texture::{
    NO_SWIZZLE, PRESENTABLE_FORMATS, PixelFormat, Purgeable, StorageMode, Swizzle, Swizzles,
    TexBox, Texture, TextureDesc, TextureType, TextureUsage, image_len, image_len_blocks,
    max_levels,
};
pub use tile::{
    FailureAction, MAX_TRACKED_SIGNATURES, MrtDegradeState, MrtPassSig, PassColorCost,
    RenderPassError, TileLimits, TileTier, next_trim_prefix,
};

/// Encoder labels for GPU traces (`VMMATE_GPU_LABELS=1`; off by default: a label is an
/// NSString per encoder).
pub fn labels_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_GPU_LABELS").is_ok_and(|v| v == "1"))
}

/// Sets the label of a Metal object (`setLabel:`).
pub(crate) fn set_label(obj: Id, label: &str) {
    let _pool = Pool::new();
    let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
    // SAFETY: a live object answering setLabel: (encoders, command buffers); the NSString
    // is autoreleased into `_pool` and copied by the setter.
    unsafe { f(obj, sel("setLabel:"), ns_string(&label.replace('\0', " "))) };
}

fn ns_string(s: &str) -> Id {
    let c = CString::new(s).expect("no NUL in Metal source");
    let f = msg!(unsafe extern "C" fn(Id, Sel, *const c_char) -> Id);
    // SAFETY: stringWithUTF8String: copies the C string into an autoreleased NSString.
    unsafe { f(class("NSString"), sel("stringWithUTF8String:"), c.as_ptr()) }
}

/// An NSString's text ("" for nil).
///
/// # Safety
/// `s` is nil or a live NSString.
pub(crate) unsafe fn ns_str(s: Id) -> String {
    if s.is_null() {
        return String::new();
    }
    let utf8 = msg!(unsafe extern "C" fn(Id, Sel) -> *const c_char);
    // SAFETY: -[NSString UTF8String] on a live string (the caller's contract).
    unsafe {
        let p = utf8(s, sel("UTF8String"));
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

fn description(obj: Id) -> String {
    if obj.is_null() {
        return String::new();
    }
    let desc = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let utf8 = msg!(unsafe extern "C" fn(Id, Sel) -> *const c_char);
    // SAFETY: -[NSObject description] and -[NSString UTF8String] on live objects.
    unsafe {
        let s = desc(obj, sel("localizedDescription"));
        let p = utf8(s, sel("UTF8String"));
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

/// An autorelease pool scope (Objective-C temporaries are freed when it drops).
pub struct Pool(*mut c_void);

impl Pool {
    pub fn new() -> Self {
        // SAFETY: pairs with the pop in Drop.
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Default for Pool {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: pops the pool pushed in `new`.
        unsafe { objc_autoreleasePoolPop(self.0) }
    }
}

/// The system Metal device (the Apple GPU).
pub struct Device(Id);
owned!(Device);

impl Clone for Device {
    /// Another reference to the same device.
    fn clone(&self) -> Device {
        Device(retain(self.0))
    }
}

/// A GPU's capabilities ([`Device::gpu_caps`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuCaps {
    /// Highest MTLGPUFamilyAppleN: 7 = M1, 8 = M2, 9 = M3/M4, 10 = M5; later chips report more.
    pub apple_family: u32,
    pub metal3: bool,
    pub metal4: bool,
    /// Metal ray tracing (software-assisted before Apple9; hardware ray tracing from M3).
    pub raytracing: bool,
    pub max_threadgroup_memory: usize,
    /// 1 or 2 (MTLArgumentBuffersTier + 1).
    pub argument_buffers_tier: usize,
    pub unified_memory: bool,
    /// `readWriteTextureSupport` is MTLReadWriteTextureTier2: typed reads of the 18
    /// formats D3D's TypedUAVLoadAdditionalFormats names (every Apple GPU from the M1 on).
    pub read_write_tier2: bool,
}

impl GpuCaps {
    /// Hardware ray tracing, mesh shading at full rate and dynamic caching: the Apple9 (M3)
    /// GPU generation and later. Earlier GPUs run the same Metal API with less hardware help.
    pub fn apple9_or_later(&self) -> bool {
        self.apple_family >= 9
    }

    /// Apple TBDR tile-memory and color-attachment advisory limits derived from these caps.
    pub fn tile_limits(&self) -> TileLimits {
        TileLimits::for_caps(*self)
    }
}

impl Device {
    /// The system's default device, with `VMMATE_METAL_MAX_COMPILE` applied (maxcompile.rs).
    pub fn system_default() -> Option<Device> {
        // SAFETY: returns a +1 MTLDevice or nil.
        let d = unsafe { MTLCreateSystemDefaultDevice() };
        if d.is_null() {
            return None;
        }
        let dev = Device(d);
        maxcompile::apply(&dev);
        Some(dev)
    }

    /// Whether vertex buffers can carry their stride per binding
    /// (`setVertexBuffer:offset:attributeStride:atIndex:`, macOS 14+).
    pub fn supports_dynamic_strides(&self) -> bool {
        os_major_version() >= 14
    }

    /// Whether textures and pipelines may use `samples` samples per pixel (Apple GPUs:
    /// 1, 2, 4; 8 on some).
    pub fn supports_sample_count(&self, samples: u32) -> bool {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize) -> bool);
        // SAFETY: -[MTLDevice supportsTextureSampleCount:] takes an NSUInteger, returns BOOL.
        unsafe { f(self.0, sel("supportsTextureSampleCount:"), samples as usize) }
    }

    /// `-[MTLDevice supportsFamily:]` (an MTLGPUFamily value: Apple7 = 1007, Metal3 = 5001).
    pub fn supports_family(&self, family: isize) -> bool {
        let f = msg!(unsafe extern "C" fn(Id, Sel, isize) -> bool);
        // SAFETY: live device; supportsFamily: takes an NSInteger (macOS 10.15+, every Apple
        // Silicon Mac); an enum value this OS does not know answers NO.
        unsafe { f(self.0, sel!("supportsFamily:"), family) }
    }

    /// What this GPU can do, asked rather than assumed from the chip we test on (
    /// docs/designs/sota-apple-silicon.md, "Chip matrix M1–M6"). Cheap (a few property reads):
    /// callers that ask per frame should keep the result.
    pub fn gpu_caps(&self) -> GpuCaps {
        // the highest AppleN the device reports, counting up so a family newer than this build
        // (Apple11 and later) is still found; Apple1 is reported by every Apple GPU
        let mut apple = 0;
        while apple < 30 && self.supports_family(1001 + apple as isize) {
            apple += 1;
        }
        let get_usize = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        let get_bool = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        let os = os_major_version();
        GpuCaps {
            apple_family: apple,
            metal3: os >= 13 && self.supports_family(5001),
            // MTLGPUFamilyMetal4 = 5002 (macOS 26 SDK); older systems answer NO
            metal4: os >= 26 && self.supports_family(5002),
            // SAFETY: BOOL property getters of a live MTLDevice (macOS 11+).
            raytracing: unsafe { get_bool(self.0, sel!("supportsRaytracing")) },
            // SAFETY: NSUInteger property getter (macOS 10.13+).
            max_threadgroup_memory: unsafe {
                get_usize(self.0, sel!("maxThreadgroupMemoryLength"))
            },
            // SAFETY: MTLArgumentBuffersTier (NSUInteger) property getter (macOS 10.13+).
            argument_buffers_tier: unsafe { get_usize(self.0, sel!("argumentBuffersSupport")) } + 1,
            // SAFETY: BOOL property getter (macOS 10.15+).
            unified_memory: unsafe { get_bool(self.0, sel!("hasUnifiedMemory")) },
            // SAFETY: MTLReadWriteTextureTier (NSUInteger: 0 none, 1, 2) property getter
            // (macOS 10.13+).
            read_write_tier2: unsafe { get_usize(self.0, sel!("readWriteTextureSupport")) } >= 2,
        }
    }

    /// Runtime-derived TBDR tile-memory limits for this GPU ([`TileLimits::for_caps`]).
    pub fn tile_limits(&self) -> TileLimits {
        self.gpu_caps().tile_limits()
    }

    /// Queries [`TileLimits`] from a live `MTLCommandQueue`'s owning device (used by
    /// [`Queue::retain`] when wrapping an external queue).
    pub(crate) unsafe fn tile_limits_of_queue(raw_queue: Id) -> TileLimits {
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: `raw_queue` is a live `MTLCommandQueue`; `-[MTLCommandQueue device]` returns
        // its owning `MTLDevice` or nil.
        let dev = unsafe { get(raw_queue, sel!("device")) };
        if dev.is_null() {
            return TileLimits::M1_BASELINE;
        }
        Device(retain(dev)).tile_limits()
    }

    pub fn name(&self) -> String {
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let utf8 = msg!(unsafe extern "C" fn(Id, Sel) -> *const c_char);
        // SAFETY: -[MTLDevice name] returns an NSString.
        unsafe {
            let p = utf8(f(self.0, sel("name")), sel("UTF8String"));
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }

    /// Compile Metal Shading Language source into a library. Err carries the compiler's
    /// diagnostics. The returned library is owned (+1) and released on drop. Retried once after a
    /// compiler-service interruption ([`compiler_interrupted`]).
    pub fn compile(&self, source: &str) -> Result<Library, String> {
        retry_interrupted(|| self.compile_once(source))
    }

    fn compile_once(&self, source: &str) -> Result<Library, String> {
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let options = compile_options(source);
        let tc = crate::timing::start();
        // SAFETY: newLibraryWithSource:options:error: with a live NSString, nil or live
        // options and a valid out-pointer; returns a +1 MTLLibrary or nil.
        let lib = unsafe {
            f(
                self.0,
                sel("newLibraryWithSource:options:error:"),
                ns_string(source),
                options,
                &mut err,
            )
        };
        crate::timing::compiled(tc);
        release(options);
        if lib.is_null() {
            return Err(description(err));
        }
        Ok(Library(lib))
    }
}

impl Device {
    /// Load a metallib (AIR, e.g. vmmate-air's) with newLibraryWithData:error:, skipping
    /// Metal's MSL front end. The bytes are copied into a dispatch_data (a few KB per shader),
    /// so the caller's buffer need not outlive the call. Err carries Metal's error (a damaged
    /// or truncated library is a clean MTLLibraryErrorDomain error, AIR-CHECK fault injection).
    pub fn library_from_data(&self, metallib: &[u8]) -> Result<Library, String> {
        if metallib.is_empty() {
            return Err("empty metallib".into());
        }
        let _pool = Pool::new();
        // SAFETY: a valid pointer and length; the default destructor (NULL) makes libdispatch
        // copy the bytes before it returns, so no queue is needed. Returns +1 or NULL.
        let data = unsafe {
            dispatch_data_create(
                metallib.as_ptr().cast(),
                metallib.len(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };
        if data.is_null() {
            return Err("dispatch_data_create failed".into());
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
        let mut err: Id = std::ptr::null_mut();
        let tc = crate::timing::start();
        // SAFETY: newLibraryWithData:error: with a live dispatch_data (a dispatch_data_t is an
        // NSObject) and a valid out-pointer; returns a +1 MTLLibrary or nil.
        let lib = unsafe { f(self.0, sel!("newLibraryWithData:error:"), data, &mut err) };
        crate::timing::compiled(tc);
        // SAFETY: balances dispatch_data_create's +1 (Metal retains what it keeps).
        unsafe { dispatch_release(data) };
        if lib.is_null() {
            let e = description(err);
            return Err(if e.is_empty() {
                "newLibraryWithData: no library".into()
            } else {
                e
            });
        }
        Ok(Library(lib))
    }
}

/// Whether a Metal compile error says MTLCompilerService went away during the request (its XPC
/// connection interrupted, as when the service crashes on another request): a fresh service may
/// well build it.
pub fn compiler_interrupted(e: &str) -> bool {
    e.contains("XPC_ERROR_CONNECTION_INTERRUPTED") || e.contains("Compiler encountered")
}

static COMPILE_RETRIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Compile requests run a second time after [`compiler_interrupted`] (process-wide).
pub fn compile_retries() -> u64 {
    COMPILE_RETRIES.load(std::sync::atomic::Ordering::Relaxed)
}

/// `build` once more if its first attempt saw the compiler service interrupted (libraries and
/// pipelines in flight on any thread when it went down), never more than once.
pub(crate) fn retry_interrupted<T>(
    mut build: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    match build() {
        Err(e) if compiler_interrupted(&e) => {
            COMPILE_RETRIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            build()
        }
        r => r,
    }
}

/// The MTLCompileOptions `source` needs (+1, the caller releases it), or nil for the defaults.
///
/// Object and mesh functions need MSL 3.0, fences with a memory order other than relaxed
/// (`atomic_thread_fence(.., memory_order_seq_cst, ..)`, the translators' device barriers) and
/// device coherence (`coherent(device)` buffers, `memory_coherence_device` textures: HLSL
/// globallycoherent UAVs) 3.2,
/// texture atomics (`tex.atomic_fetch_add(..)`, D3D InterlockedAdd on a typed UAV) 3.1. With nil
/// options the language version defaults to what the binary's SDK / deployment target implies,
/// which is older for Wine's modules (winemagic.so): ask for the version explicitly there only.
///
/// With [`math_safe`] the options also pin MTLMathModeSafe with fast fp32 functions (macOS 15
/// and later; fastMathEnabled = NO before). A source with an `[[invariant]]` output (the
/// translators mark every rasterised position so, as DXVK and DXMT do) gets preserveInvariance
/// under [`msl_invariant`]: without it Metal ignores the attribute.
/// The language version (None: Metal's default) and preserveInvariance MSL `source` compiles with.
fn source_options(source: &str) -> (Option<usize>, bool) {
    let version = if source.contains("memory_order_seq_cst")
        || source.contains("coherent(device)")
        || source.contains("memory_coherence_device")
    {
        Some((3 << 16) | 2)
    } else if texture_atomics(source) {
        Some((3 << 16) | 1)
    } else if source.contains("[[mesh]]") || source.contains("[[object]]") {
        Some(3 << 16)
    } else {
        None
    };
    (version, source.contains("invariant]]") && msl_invariant())
}

/// Which compile options [`Device::compile`] gives `source`, as a number: sources of one class
/// compile with the same options, and so does any text made by putting them together (the options
/// follow markers in the text, and a class is the same set of markers).
pub fn compile_class(source: &str) -> u8 {
    let (version, invariant) = source_options(source);
    let v = match version {
        None => 0,
        Some(v) => 1 + (v & 0xf) as u8,
    };
    (v << 1) | invariant as u8
}

fn compile_options(source: &str) -> Id {
    let (version, invariant) = source_options(source);
    let safe = math_safe();
    if version.is_none() && !safe && !invariant {
        return std::ptr::null_mut();
    }
    let new = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let responds = msg!(unsafe extern "C" fn(Id, Sel, Sel) -> bool);
    let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
    // SAFETY: +[MTLCompileOptions new] returns a +1 object (the caller releases it);
    // MTLLanguageVersion3_0 = 3 << 16, 3_2 = (3 << 16) | 2; MTLMathModeSafe = 0 and
    // MTLMathFloatingPointFunctionsFast = 0, set only where the object answers to the setters
    // (macOS 15), setFastMathEnabled: NO (a BOOL) before.
    unsafe {
        let o = new(class!("MTLCompileOptions"), sel("new"));
        if o.is_null() {
            return o;
        }
        if let Some(v) = version {
            set(o, sel("setLanguageVersion:"), v);
        }
        if invariant && responds(o, sel("respondsToSelector:"), sel("setPreserveInvariance:")) {
            set_bool(o, sel("setPreserveInvariance:"), true);
        }
        if safe {
            if responds(o, sel("respondsToSelector:"), sel("setMathMode:")) {
                set(o, sel("setMathMode:"), 0);
                set(o, sel("setMathFloatingPointFunctions:"), 0);
            } else {
                set_bool(o, sel("setFastMathEnabled:"), false);
            }
        }
        o
    }
}

/// `VMMATE_MATH_SAFE`, read once per process: off unless set to digits other
/// than all zeros (a word such as `off` or `true` leaves it off, as the controller forwards digits
/// only) (`1`; a title profile's `math_safe` switch sets it for one launch). Off, shaders
/// keep Metal's fast math, and the translators test NaN by its bits where D3D shaders sanitise
/// (`x != x`, `x == x`, ftoi/ftou), since fast and relaxed math fold the float forms on Apple
/// GPUs (vmmate-gpu tests/air.rs nan_inf). That misses a NaN the shader's own fast arithmetic
/// makes (0/0, inf * 0), which the compiler may treat as poison. On, shaders compile with
/// MTLMathModeSafe and fast fp32 functions, so every NaN and Inf survives at a GPU-time cost
/// (x1.49 over the 104-shader compute corpus, up to x2.8 on Spaceship kernels); the AIR path
/// emits the matching module.
pub fn math_safe() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_brand::var_os("VMMATE_MATH_SAFE").is_some_and(|v| {
            let v = v.as_encoded_bytes();
            !v.is_empty() && v.iter().all(u8::is_ascii_digit) && v.iter().any(|&c| c != b'0')
        })
    })
}

/// `VMMATE_MSL_INVARIANT`, read once per process: on unless set to all zeros.
/// On, a vertex, domain or geometry stage's `[[position, invariant]]` compiles with
/// preserveInvariance, so the same position math gives bit-identical depth in every pipeline
/// (multi-pass depth-EQUAL renderers z-fight without it); `0` lets Metal optimise each pipeline's
/// position on its own, as before.
pub fn msl_invariant() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        vmmate_brand::var_os("VMMATE_MSL_INVARIANT")
            .is_none_or(|v| v.is_empty() || v.as_encoded_bytes().iter().any(|&c| c != b'0'))
    })
}

fn release(obj: Id) {
    if !obj.is_null() {
        let f = msg!(unsafe extern "C" fn(Id, Sel));
        // SAFETY: balances a +1 reference we own.
        unsafe { f(obj, sel!("release")) };
    }
}

/// Take a +1 reference to an (autoreleased) object so it outlives its pool.
pub(crate) fn retain(obj: Id) -> Id {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    // SAFETY: -[NSObject retain] on a live object; nil is a no-op returning nil.
    unsafe { f(obj, sel!("retain")) }
}

/// A compiled Metal library.
pub struct Library(Id);
owned!(Library);

impl Clone for Library {
    fn clone(&self) -> Self {
        Library(retain(self.0))
    }
}

impl Library {
    /// Whether the library has a function named `name`.
    pub fn has_function(&self, name: &str) -> bool {
        self.function(name).is_ok()
    }

    /// The shader function `name` (e.g. the translator's `vs_main` / `ps_main`).
    pub fn function(&self, name: &str) -> Result<Function, String> {
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // SAFETY: newFunctionWithName: returns +1 MTLFunction or nil.
        let func = unsafe { f(self.0, sel!("newFunctionWithName:"), ns_string(name)) };
        if func.is_null() {
            return Err(format!("no function named {name:?} in the library"));
        }
        Ok(Function(func))
    }
}

/// Whether MSL `source` calls a texture's atomic member functions (MSL 3.1:
/// `t.atomic_fetch_add(coord, v)`, `t.atomic_compare_exchange_weak(..)`, ...). Buffer
/// atomics are free functions (`atomic_fetch_add_explicit(..)`), never after a `.`.
fn texture_atomics(source: &str) -> bool {
    source.contains(".atomic_")
}

/// A shader entry point from a library (vertex or fragment).
pub struct Function(Id);
owned!(Function);

impl Function {
    /// The function's name in its library (`-[MTLFunction name]`): what a Metal 4 function
    /// descriptor names it by.
    pub fn name(&self) -> String {
        let _pool = Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let utf8 = msg!(unsafe extern "C" fn(Id, Sel) -> *const c_char);
        // SAFETY: -[MTLFunction name] returns a non-null autoreleased NSString (kept alive by
        // `_pool`), whose UTF8String is valid until the pool drains; copied out before that.
        unsafe {
            let p = utf8(get(self.0, sel!("name")), sel!("UTF8String"));
            if p.is_null() {
                return String::new();
            }
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compile_classes_follow_the_option_markers_and_survive_concatenation() {
        let plain = "fragment float4 ps_main() { return float4(1.0); }\n";
        let seq = "atomic_store_explicit(p, 1u, memory_order_seq_cst);\n";
        let tex = "t.atomic_fetch_add(uint2(0), 1u);\n";
        let inv = "float4 pos [[position, invariant]];\n";
        let classes: Vec<u8> = [plain, seq, tex].iter().map(|s| compile_class(s)).collect();
        assert_eq!(classes[0], 0);
        assert_eq!(compile_class(inv), msl_invariant() as u8);
        for (i, a) in classes.iter().enumerate() {
            for b in &classes[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert_eq!(compile_class(&format!("{seq}{tex}")), compile_class(seq));
        for s in [plain, seq, tex, inv] {
            assert_eq!(
                compile_class(&format!("{s}namespace x {{\n{s}}}\n")),
                compile_class(s)
            );
        }
    }

    #[test]
    fn os_version_is_read_without_struct_returns() {
        vmmate_gpulock::gpu_test_guard!();
        // Apple Silicon Macs ship macOS 11 or newer.
        assert!(os_major_version() >= 11);
    }

    /// Holds on every Apple Silicon Mac (M1 = Apple7 and later), not only the M2 we test on.
    #[test]
    fn gpu_caps_are_queried_not_assumed() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let c = dev.gpu_caps();
        assert!(c.apple_family >= 7, "{c:?}");
        assert!(c.unified_memory && c.metal3, "{c:?}");
        assert!(
            c.read_write_tier2,
            "every Apple GPU has read-write texture tier 2: {c:?}"
        );
        assert_eq!(c.argument_buffers_tier, 2, "{c:?}");
        assert!(c.max_threadgroup_memory >= 32 * 1024, "{c:?}");
        assert_eq!(c.metal3, dev.supports_mesh_shaders());
        assert!(dev.supports_family(1007));
        assert!(!dev.supports_family(1001 + c.apple_family as isize));
        if c.apple9_or_later() {
            assert!(c.raytracing, "{c:?}");
        }
    }

    #[test]
    fn texture_atomics_compile_on_3d_and_2d_textures() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        let src = "#include <metal_stdlib>\nusing namespace metal;\n\
            kernel void cs_main(texture3d<uint, access::read_write> t3 [[texture(0)]],\n\
            texture2d<uint, access::read_write> t2 [[texture(1)]], uint3 id [[thread_position_in_grid]]) {\n\
            uint a = t3.atomic_fetch_add(id, 1u).x; uint b = t2.atomic_fetch_max(id.xy, a).x;\n\
            uint4 e = uint4(b); t2.atomic_compare_exchange_weak(id.xy, &e, uint4(a)); }\n";
        assert!(texture_atomics(src));
        let lib = dev.compile(src).expect("texture atomics compile (MSL 3.1)");
        assert!(lib.has_function("cs_main"));
        assert!(!texture_atomics(
            "atomic_fetch_add_explicit(p, 1u, memory_order_relaxed)"
        ));
    }

    #[test]
    fn an_interrupted_compile_is_retried_once() {
        assert!(compiler_interrupted(
            "Compiler encountered XPC_ERROR_CONNECTION_INTERRUPTED"
        ));
        assert!(!compiler_interrupted("use of undeclared identifier 'x'"));
        let before = compile_retries();
        let mut calls = 0;
        let r: Result<u32, String> = retry_interrupted(|| {
            calls += 1;
            Err("XPC_ERROR_CONNECTION_INTERRUPTED".into())
        });
        assert!(r.is_err());
        assert_eq!(calls, 2, "one retry, never more");
        let mut calls = 0;
        let r: Result<u32, String> = retry_interrupted(|| {
            calls += 1;
            if calls == 1 {
                Err("Compiler encountered an internal error".into())
            } else {
                Ok(7)
            }
        });
        assert_eq!((r, calls), (Ok(7), 2));
        let mut calls = 0;
        let r: Result<u32, String> = retry_interrupted(|| {
            calls += 1;
            Err("syntax error".into())
        });
        assert!(r.is_err());
        assert_eq!(calls, 1, "other errors are not retried");
        assert!(compile_retries() >= before + 2);
    }

    #[test]
    fn library_from_data_refuses_empty_and_damaged_metallibs() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        assert!(dev.library_from_data(&[]).is_err());
        let mut junk = b"MTLB".to_vec();
        junk.extend((0..200u32).map(|i| i.wrapping_mul(37) as u8));
        let e = dev
            .library_from_data(&junk)
            .err()
            .expect("damaged metallib refused");
        assert!(!e.is_empty());
    }

    #[test]
    fn compiles_valid_msl_and_reports_errors_for_invalid() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = Device::system_default().expect("Metal device");
        assert!(!dev.name().is_empty());
        let lib = dev
            .compile("#include <metal_stdlib>\nusing namespace metal;\nfragment float4 ps_main() { return float4(1, 0.5, 0, 1); }\n")
            .expect("valid MSL compiles");
        assert!(lib.has_function("ps_main"));
        assert!(!lib.has_function("nope"));
        let err = dev
            .compile("this is not metal")
            .err()
            .expect("invalid MSL fails");
        assert!(!err.is_empty(), "compiler diagnostics are returned");
    }
}
