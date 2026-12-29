//! Test-only raw Metal access (Objective-C runtime) for what vmmate-metal's public API
//! does not cover yet: sampler states, mipmapped/array/3D/cube/depth textures, texture
//! buffer views, and compute dispatch. Lets translator tests check exact numbers for
//! sampling, loads, queries and compute kernels. Not production code.
#![allow(
    dead_code,
    reason = "shared by several test binaries (or included by #[path]); each uses only part of it"
)]

use std::ffi::{CString, c_char, c_void};
use vmmate_metal::{Buffer, Device, Function, Id, Pool, RenderPipeline, Texture};

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> *const c_void;
    fn objc_msgSend();
}

type Sel = *const c_void;

fn sel(n: &str) -> Sel {
    let c = CString::new(n).unwrap();
    // SAFETY: valid C string.
    unsafe { sel_registerName(c.as_ptr()) }
}

fn class(n: &str) -> Id {
    let c = CString::new(n).unwrap();
    // SAFETY: valid C string.
    unsafe { objc_getClass(c.as_ptr()) }
}

macro_rules! msg {
    ($ty:ty) => {
        // SAFETY: objc_msgSend called through the exact signature of the message.
        unsafe { std::mem::transmute::<unsafe extern "C" fn(), $ty>(objc_msgSend) }
    };
}

fn get(o: Id, s: &str) -> Id {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    // SAFETY: getter returning an object.
    unsafe { f(o, sel(s)) }
}

fn set_u(o: Id, s: &str, v: usize) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, usize));
    // SAFETY: NSUInteger setter.
    unsafe { f(o, sel(s), v) }
}

fn set_o(o: Id, s: &str, v: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel, Id));
    // SAFETY: object setter.
    unsafe { f(o, sel(s), v) }
}

fn release(o: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: balances a +1 reference.
    unsafe { f(o, sel("release")) }
}

fn retain(o: Id) -> Id {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    // SAFETY: retain.
    unsafe { f(o, sel("retain")) }
}

/// An owned (+1) Objective-C object.
pub struct Obj(pub Id);

impl Drop for Obj {
    fn drop(&mut self) {
        if !self.0.is_null() {
            release(self.0);
        }
    }
}

/// MTLTextureType.
pub mod ty {
    pub const T1D: usize = 0;
    pub const T1D_ARRAY: usize = 1;
    pub const T2D: usize = 2;
    pub const T2D_ARRAY: usize = 3;
    pub const T2D_MS: usize = 4;
    pub const CUBE: usize = 5;
    pub const CUBE_ARRAY: usize = 6;
    pub const T3D: usize = 7;
    pub const BUFFER: usize = 9;
}

/// MTLPixelFormat raw values used by the tests.
pub mod fmt {
    pub const R8_UNORM: usize = 10;
    pub const RGBA8_UNORM: usize = 70;
    pub const R32_UINT: usize = 53;
    pub const R32_FLOAT: usize = 55;
    pub const RG32_UINT: usize = 103;
    pub const RGBA32_UINT: usize = 123;
    pub const RGBA32_FLOAT: usize = 125;
    pub const DEPTH32_FLOAT: usize = 252;
}

pub fn bytes_per_pixel(f: usize) -> usize {
    match f {
        fmt::R8_UNORM => 1,
        fmt::R32_UINT | fmt::R32_FLOAT | fmt::DEPTH32_FLOAT | fmt::RGBA8_UNORM => 4,
        fmt::RG32_UINT => 8,
        _ => 16,
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Region([usize; 6]);

#[repr(C)]
#[derive(Clone, Copy)]
struct Size([usize; 3]);

/// A texture: type, pixel format, w x h x d, mip count, array length (slices; cube
/// textures have 6 faces per slice).
pub struct Tex {
    pub obj: Obj,
    pub format: usize,
}

/// usage: read 1 | write 2 | render target 4 | atomics 0x20.
pub fn texture(
    dev: &Device,
    tty: usize,
    format: usize,
    (w, h, d): (usize, usize, usize),
    mips: usize,
    array: usize,
    usage: usize,
) -> Tex {
    let _pool = Pool::new();
    let desc = get(class("MTLTextureDescriptor"), "new");
    set_u(desc, "setTextureType:", tty);
    set_u(desc, "setPixelFormat:", format);
    set_u(desc, "setWidth:", w);
    set_u(desc, "setHeight:", h);
    set_u(desc, "setDepth:", d);
    set_u(desc, "setMipmapLevelCount:", mips);
    set_u(desc, "setArrayLength:", array);
    set_u(desc, "setUsage:", usage);
    set_u(desc, "setStorageMode:", 0); // shared
    if tty == ty::T2D_MS {
        set_u(desc, "setSampleCount:", 4);
        set_u(desc, "setStorageMode:", 2); // private (MS textures can't be shared)
    }
    let new_tex = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
    // SAFETY: newTextureWithDescriptor: returns +1 or nil.
    let t = unsafe { new_tex(dev.raw(), sel("newTextureWithDescriptor:"), desc) };
    release(desc);
    assert!(!t.is_null(), "texture creation failed");
    Tex {
        obj: Obj(t),
        format,
    }
}

impl Tex {
    /// Upload `data` (tightly packed) into `level`, `slice` (cube: slice * 6 + face),
    /// region (x, y, z, w, h, d).
    pub fn upload(&self, level: usize, slice: usize, r: [usize; 6], data: &[u8]) {
        let bpp = bytes_per_pixel(self.format);
        let bpr = r[3] * bpp;
        let bpi = bpr * r[4];
        assert!(data.len() >= bpi * r[5]);
        let f =
            msg!(unsafe extern "C" fn(Id, Sel, Region, usize, usize, *const c_void, usize, usize));
        // SAFETY: shared-storage texture, region checked by Metal validation, data
        // large enough.
        unsafe {
            f(
                self.obj.0,
                sel("replaceRegion:mipmapLevel:slice:withBytes:bytesPerRow:bytesPerImage:"),
                Region(r),
                level,
                slice,
                data.as_ptr().cast(),
                bpr,
                bpi,
            )
        }
    }
}

impl Tex {
    /// Read back region (x, y, w, h) of mip 0 / slice 0 (shared storage).
    pub fn read(&self, r: [usize; 4]) -> Vec<u8> {
        let bpp = bytes_per_pixel(self.format);
        let mut out = vec![0u8; r[2] * r[3] * bpp];
        let f =
            msg!(unsafe extern "C" fn(Id, Sel, *mut c_void, usize, usize, Region, usize, usize));
        // SAFETY: shared texture, output sized for the region.
        unsafe {
            f(
                self.obj.0,
                sel("getBytes:bytesPerRow:bytesPerImage:fromRegion:mipmapLevel:slice:"),
                out.as_mut_ptr().cast(),
                r[2] * bpp,
                out.len(),
                Region([r[0], r[1], 0, r[2], r[3], 1]),
                0,
                0,
            )
        };
        out
    }
}

/// A texture-buffer view (MTLTextureTypeTextureBuffer) of `elements` texels of
/// `format` over `buf` from byte `offset`.
pub fn texture_buffer(
    buf: &Buffer,
    format: usize,
    offset: usize,
    elements: usize,
    usage: usize,
) -> Tex {
    let _pool = Pool::new();
    let f = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize) -> Id);
    // SAFETY: class factory returning an autoreleased descriptor.
    let desc = unsafe {
        f(
            class("MTLTextureDescriptor"),
            sel("textureBufferDescriptorWithPixelFormat:width:resourceOptions:usage:"),
            format,
            elements,
            0,
            usage,
        )
    };
    let n = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize) -> Id);
    let bpr = elements * bytes_per_pixel(format);
    // SAFETY: returns a +1 texture over the buffer or nil.
    let t = unsafe {
        n(
            buf.raw(),
            sel("newTextureWithDescriptor:offset:bytesPerRow:"),
            desc,
            offset,
            bpr.max(16),
        )
    };
    assert!(!t.is_null(), "texture buffer creation failed");
    Tex {
        obj: Obj(t),
        format,
    }
}

/// MTLSamplerMinMagFilter / MipFilter / AddressMode / CompareFunction.
pub struct SamplerDesc {
    pub linear: bool,
    /// 0 not mipmapped, 1 nearest, 2 linear
    pub mip: usize,
    /// 0 clamp to edge, 2 repeat
    pub address: usize,
    /// None, or MTLCompareFunction (1 less, 3 less-equal, 4 greater, ...)
    pub compare: Option<usize>,
}

/// Built through vmmate-metal's public sampler API; the Obj holds its own reference.
pub fn sampler(dev: &Device, d: &SamplerDesc) -> Obj {
    use vmmate_metal::{AddressMode, CompareFunction, Filter, MipFilter};
    let filter = if d.linear {
        Filter::Linear
    } else {
        Filter::Nearest
    };
    let mip = match d.mip {
        0 => MipFilter::NotMipmapped,
        1 => MipFilter::Nearest,
        _ => MipFilter::Linear,
    };
    let address = match d.address {
        2 => AddressMode::Repeat,
        _ => AddressMode::ClampToEdge,
    };
    let compare = d.compare.map(|c| match c {
        0 => CompareFunction::Never,
        1 => CompareFunction::Less,
        2 => CompareFunction::Equal,
        3 => CompareFunction::LessEqual,
        4 => CompareFunction::Greater,
        5 => CompareFunction::NotEqual,
        6 => CompareFunction::GreaterEqual,
        _ => CompareFunction::Always,
    });
    let s = dev
        .new_sampler(&vmmate_metal::SamplerDesc {
            min: filter,
            mag: filter,
            mip,
            address: [address; 3],
            compare,
            ..Default::default()
        })
        .expect("sampler");
    // `s` releases its reference on drop; the Obj keeps one of its own.
    Obj(get(s.raw(), "retain"))
}

/// Resources bound to one stage: (index, object) for textures, samplers, buffers, and
/// (index, bytes) for small constant data.
#[derive(Default)]
pub struct Bindings<'a> {
    pub textures: Vec<(usize, Id)>,
    pub samplers: Vec<(usize, Id)>,
    pub buffers: Vec<(usize, &'a Buffer)>,
    pub bytes: Vec<(usize, Vec<u8>)>,
}

fn new_command_buffer(queue: Id) -> Id {
    retain(get(queue, "commandBuffer"))
}

fn finish(cb: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: commit + wait on a live command buffer.
    unsafe {
        f(cb, sel("commit"));
        f(cb, sel("waitUntilCompleted"));
    }
    let status = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
    // SAFETY: status getter. MTLCommandBufferStatusCompleted = 4.
    let s = unsafe { status(cb, sel("status")) };
    release(cb);
    assert_eq!(s, 4, "command buffer failed");
}

/// Render `vertices` vertices (triangles) with `pipe` into `target` (cleared to -1),
/// with fragment-stage `frag` bindings.
pub fn draw(
    queue: Id,
    pipe: &RenderPipeline,
    target: &Texture,
    frag: &Bindings<'_>,
    vertices: usize,
) {
    let _pool = Pool::new();
    let cb = new_command_buffer(queue);
    let desc = get(class("MTLRenderPassDescriptor"), "renderPassDescriptor");
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    // SAFETY: colorAttachments[0].
    let a = unsafe {
        at(
            get(desc, "colorAttachments"),
            sel("objectAtIndexedSubscript:"),
            0,
        )
    };
    set_o(a, "setTexture:", target.raw());
    set_u(a, "setLoadAction:", 2);
    set_u(a, "setStoreAction:", 1);
    let clear = msg!(unsafe extern "C" fn(Id, Sel, [f64; 4]));
    // SAFETY: MTLClearColor (4 doubles, HFA).
    unsafe { clear(a, sel("setClearColor:"), [-1.0; 4]) };
    let enc_new = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
    // SAFETY: returns an autoreleased encoder.
    let enc = unsafe { enc_new(cb, sel("renderCommandEncoderWithDescriptor:"), desc) };
    set_o(enc, "setRenderPipelineState:", pipe.raw());
    bind(enc, "Fragment", frag);
    let d = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize));
    // SAFETY: drawPrimitives:vertexStart:vertexCount: (triangles = 3).
    unsafe {
        d(
            enc,
            sel("drawPrimitives:vertexStart:vertexCount:"),
            3,
            0,
            vertices,
        )
    };
    let end = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: endEncoding.
    unsafe { end(enc, sel("endEncoding")) };
    finish(cb);
}

fn bind(enc: Id, stage: &str, b: &Bindings<'_>) {
    let at = msg!(unsafe extern "C" fn(Id, Sel, Id, usize));
    let buf = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize));
    let bytes = msg!(unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize));
    let (ts, ss, bs, ys) = if stage.is_empty() {
        (
            "setTexture:atIndex:",
            "setSamplerState:atIndex:",
            "setBuffer:offset:atIndex:",
            "setBytes:length:atIndex:",
        )
    } else {
        (
            "setFragmentTexture:atIndex:",
            "setFragmentSamplerState:atIndex:",
            "setFragmentBuffer:offset:atIndex:",
            "setFragmentBytes:length:atIndex:",
        )
    };
    // SAFETY: live encoder and resources; indices within Metal's tables.
    unsafe {
        for (i, t) in &b.textures {
            at(enc, sel(ts), *t, *i);
        }
        for (i, s) in &b.samplers {
            at(enc, sel(ss), *s, *i);
        }
        for (i, x) in &b.buffers {
            buf(enc, sel(bs), x.raw(), 0, *i);
        }
        for (i, d) in &b.bytes {
            bytes(enc, sel(ys), d.as_ptr().cast(), d.len(), *i);
        }
    }
}

/// A compute pipeline for `f`.
pub fn compute_pipeline(dev: &Device, f: &Function) -> Obj {
    let n = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
    let mut err: Id = std::ptr::null_mut();
    // SAFETY: returns +1 pipeline or nil.
    let p = unsafe {
        n(
            dev.raw(),
            sel("newComputePipelineStateWithFunction:error:"),
            f.raw(),
            &mut err,
        )
    };
    assert!(!p.is_null(), "compute pipeline creation failed");
    Obj(p)
}

/// Dispatch `groups` threadgroups of `threads` threads.
pub fn dispatch(queue: Id, pipe: &Obj, b: &Bindings<'_>, groups: [usize; 3], threads: [usize; 3]) {
    let _pool = Pool::new();
    let cb = new_command_buffer(queue);
    let enc = get(cb, "computeCommandEncoder");
    set_o(enc, "setComputePipelineState:", pipe.0);
    bind(enc, "", b);
    let d = msg!(unsafe extern "C" fn(Id, Sel, Size, Size));
    // SAFETY: MTLSize structs by value.
    unsafe {
        d(
            enc,
            sel("dispatchThreadgroups:threadsPerThreadgroup:"),
            Size(groups),
            Size(threads),
        )
    };
    let end = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: endEncoding.
    unsafe { end(enc, sel("endEncoding")) };
    finish(cb);
}
