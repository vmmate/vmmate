//! Textures (MTLTexture): 2D, 2D arrays, cube maps and 3D textures with mip chains,
//! multisampled 2D targets, and views of them (another format, type, level or slice
//! range, channel swizzle). Shared-storage textures are
//! CPU-accessible on Apple Silicon: uploads use replaceRegion and readbacks getBytes,
//! both synchronous memcpys. Private storage is for GPU-only targets (lossless
//! compression, no CPU access); the CPU accessors refuse it.

use crate::{Device, Id, Pool, Sel};
use std::ffi::c_void;
use std::ops::Range;

/// MTLPixelFormat values (the subset the D3D side maps DXGI formats onto).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum PixelFormat {
    A8Unorm = 1,
    R8Unorm = 10,
    R8Snorm = 12,
    R8Uint = 13,
    R8Sint = 14,
    R16Unorm = 20,
    R16Snorm = 22,
    R16Uint = 23,
    R16Sint = 24,
    R16Float = 25,
    Rg8Unorm = 30,
    Rg8Snorm = 32,
    Rg8Uint = 33,
    Rg8Sint = 34,
    /// Packed 16-bit formats (Apple GPUs). Each is named low bits first, so
    /// `B5G6R5Unorm` holds red in the top 5 bits (D3D9 R5G6B5, DXGI B5G6R5_UNORM),
    /// `BGR5A1Unorm` alpha in bit 15 (D3D9 A1R5G5B5, DXGI B5G5R5A1_UNORM) and
    /// `ABGR4Unorm` red in the top 4 bits and alpha in the low 4.
    B5G6R5Unorm = 40,
    ABGR4Unorm = 42,
    BGR5A1Unorm = 43,
    R32Uint = 53,
    R32Sint = 54,
    R32Float = 55,
    Rg16Unorm = 60,
    Rg16Snorm = 62,
    Rg16Uint = 63,
    Rg16Sint = 64,
    Rg16Float = 65,
    Rgba8Unorm = 70,
    Rgba8UnormSrgb = 71,
    Rgba8Snorm = 72,
    Rgba8Uint = 73,
    Rgba8Sint = 74,
    Bgra8Unorm = 80,
    Bgra8UnormSrgb = 81,
    Rgb10a2Unorm = 90,
    Rgb10a2Uint = 91,
    Rg11b10Float = 92,
    Rgb9e5Float = 93,
    /// MTLPixelFormatBGR10A2Unorm (Vulkan's A2R10G10B10 swap chains through MoltenVK).
    Bgr10a2Unorm = 94,
    Rg32Uint = 103,
    Rg32Sint = 104,
    Rg32Float = 105,
    Rgba16Unorm = 110,
    Rgba16Snorm = 112,
    Rgba16Uint = 113,
    Rgba16Sint = 114,
    Rgba16Float = 115,
    Rgba32Uint = 123,
    Rgba32Sint = 124,
    Rgba32Float = 125,
    // Block-compressed (4x4 texel blocks; Apple-silicon Macs sample them natively).
    Bc1Rgba = 130,
    Bc1RgbaSrgb = 131,
    Bc2Rgba = 132,
    Bc2RgbaSrgb = 133,
    Bc3Rgba = 134,
    Bc3RgbaSrgb = 135,
    Bc4RUnorm = 140,
    Bc4RSnorm = 141,
    Bc5RgUnorm = 142,
    Bc5RgSnorm = 143,
    Bc6hRgbFloat = 150,
    Bc6hRgbUfloat = 151,
    Bc7RgbaUnorm = 152,
    Bc7RgbaUnormSrgb = 153,
    Depth16Unorm = 250,
    Depth32Float = 252,
    /// Depth + stencil (D3D's D24S8 and D32S8 both map here: Apple GPUs have no 24-bit
    /// depth).
    Depth32FloatStencil8 = 260,
    /// The stencil aspect of a `Depth32FloatStencil8` texture, read as an 8-bit unsigned
    /// integer in red (only as a view of one: [`Texture::view`]).
    X32Stencil8 = 261,
}

impl PixelFormat {
    /// Bytes per texel, or per 4x4 block of a block-compressed format
    /// ([`PixelFormat::block_dim`]).
    pub fn bytes_per_pixel(self) -> usize {
        use PixelFormat::*;
        match self {
            A8Unorm | R8Unorm | R8Snorm | R8Uint | R8Sint => 1,
            R16Unorm | R16Snorm | R16Uint | R16Sint | R16Float | Rg8Unorm | Rg8Snorm | Rg8Uint
            | Rg8Sint | Depth16Unorm | B5G6R5Unorm | ABGR4Unorm | BGR5A1Unorm => 2,
            R32Uint | R32Sint | R32Float | Rg16Unorm | Rg16Snorm | Rg16Float | Rg16Sint
            | Rgba8Unorm | Rgba8UnormSrgb | Rgba8Snorm | Rgba8Uint | Rgba8Sint | Rg16Uint
            | Bgra8Unorm | Bgra8UnormSrgb | Rgb10a2Unorm | Bgr10a2Unorm | Rgb10a2Uint
            | Rg11b10Float | Rgb9e5Float | Depth32Float => 4,
            Rg32Float | Rg32Uint | Rg32Sint | Rgba16Unorm | Rgba16Snorm | Rgba16Uint
            | Rgba16Sint | Rgba16Float | Depth32FloatStencil8 | X32Stencil8 => 8,
            Rgba32Uint | Rgba32Sint | Rgba32Float => 16,
            Bc1Rgba | Bc1RgbaSrgb | Bc4RUnorm | Bc4RSnorm => 8,
            Bc2Rgba | Bc2RgbaSrgb | Bc3Rgba | Bc3RgbaSrgb | Bc5RgUnorm | Bc5RgSnorm
            | Bc6hRgbFloat | Bc6hRgbUfloat | Bc7RgbaUnorm | Bc7RgbaUnormSrgb => 16,
        }
    }

    /// Texels per block side: 4 for the block-compressed formats, else 1.
    pub fn block_dim(self) -> u32 {
        if self.is_compressed() { 4 } else { 1 }
    }

    /// A block-compressed (BC1-BC7) format: sampled only (no render target, no writes).
    pub fn is_compressed(self) -> bool {
        (self as usize) >= 130 && (self as usize) <= 153
    }

    /// Whether the GPU can render to it (Apple-silicon Macs: everything but the
    /// block-compressed, alpha-only and shared-exponent formats).
    pub fn is_renderable(self) -> bool {
        !(self.is_compressed()
            || matches!(self, Self::A8Unorm | Self::Rgb9e5Float | Self::X32Stencil8))
    }

    /// Bytes per row of blocks/texels for `width` texels.
    pub fn row_bytes(self, width: u32) -> usize {
        width.div_ceil(self.block_dim()) as usize * self.bytes_per_pixel()
    }

    /// Rows of blocks/texels for `height` texels.
    pub fn rows(self, height: u32) -> usize {
        height.div_ceil(self.block_dim()) as usize
    }

    /// A depth (or depth + stencil) format: render-pass depth attachments only.
    pub fn is_depth(self) -> bool {
        matches!(
            self,
            Self::Depth16Unorm | Self::Depth32Float | Self::Depth32FloatStencil8
        )
    }

    /// The format with sRGB decoding removed (itself when it has none).
    pub fn linear(self) -> Self {
        use PixelFormat::*;
        match self {
            Rgba8UnormSrgb => Rgba8Unorm,
            Bgra8UnormSrgb => Bgra8Unorm,
            Bc1RgbaSrgb => Bc1Rgba,
            Bc2RgbaSrgb => Bc2Rgba,
            Bc3RgbaSrgb => Bc3Rgba,
            Bc7RgbaUnormSrgb => Bc7RgbaUnorm,
            f => f,
        }
    }

    /// Whether a view of a texture of this format in `view` needs the texture's
    /// `PIXEL_FORMAT_VIEW` usage: only a real reinterpretation does. The same format and
    /// its sRGB twin keep the layout, so Metal makes those views (and swizzled ones) without
    /// the usage, which on Apple GPUs would turn off lossless compression for the texture's
    /// whole life (tests/format_views.rs, macOS 26 and 27).
    pub fn needs_format_view(self, view: Self) -> bool {
        self.linear() != view.linear()
    }

    pub fn has_stencil(self) -> bool {
        self == Self::Depth32FloatStencil8
    }

    /// An integer format (no blending, no filtering).
    pub fn is_integer(self) -> bool {
        use PixelFormat::*;
        matches!(
            self,
            R8Uint
                | R8Sint
                | Rg8Uint
                | Rg8Sint
                | R16Uint
                | R16Sint
                | Rg16Uint
                | Rg16Sint
                | R32Uint
                | R32Sint
                | Rg32Uint
                | Rg32Sint
                | Rgba8Uint
                | Rgba8Sint
                | Rgba16Uint
                | Rgba16Sint
                | Rgb10a2Uint
                | Rgba32Uint
                | Rgba32Sint
                | X32Stencil8
        )
    }
}

/// MTLStorageMode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum StorageMode {
    Shared = 0,
    Private = 2,
    /// Tile memory only (Apple GPUs): a render target that is never loaded, stored or read
    /// outside its pass ([`Texture::memoryless`]).
    Memoryless = 3,
}

/// MTLPurgeableState ([`Texture::set_purgeable`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Purgeable {
    KeepCurrent = 1,
    NonVolatile = 2,
    Volatile = 3,
    Empty = 4,
}

/// MTLTextureUsage bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextureUsage(pub usize);

impl TextureUsage {
    pub const SHADER_READ: Self = Self(1);
    pub const SHADER_WRITE: Self = Self(2);
    pub const RENDER_TARGET: Self = Self(4);
    /// Views with another pixel format are allowed (costs lossless compression).
    pub const PIXEL_FORMAT_VIEW: Self = Self(0x10);
    /// Shader atomics on the texture (R32Uint / R32Sint; macOS 14+).
    pub const SHADER_ATOMIC: Self = Self(0x20);

    pub fn contains(self, o: Self) -> bool {
        self.0 & o.0 == o.0
    }
}

impl std::ops::BitOr for TextureUsage {
    type Output = Self;
    fn bitor(self, o: Self) -> Self {
        Self(self.0 | o.0)
    }
}

/// MTLTextureType (the kinds D3D11 resources map onto; 1D textures are 2D of height 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum TextureType {
    D2 = 2,
    D2Array = 3,
    /// Multisampled 2D (one level, one slice, private storage).
    D2Multisample = 4,
    Cube = 5,
    CubeArray = 6,
    D3 = 7,
    /// A 1D texel array over a buffer's bytes (`Buffer::texture_view`): D3D's typed,
    /// raw and structured buffer views.
    TextureBuffer = 9,
}

/// MTLTextureSwizzle: where a view's channel reads from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Swizzle {
    Zero = 0,
    One = 1,
    Red = 2,
    Green = 3,
    Blue = 4,
    Alpha = 5,
}

/// MTLTextureSwizzleChannels (r, g, b, a).
pub type Swizzles = [Swizzle; 4];

/// The identity swizzle.
pub const NO_SWIZZLE: Swizzles = [Swizzle::Red, Swizzle::Green, Swizzle::Blue, Swizzle::Alpha];

/// An (x, y, z) origin plus (w, h, d) size inside one level/slice.
pub type TexBox = ((u32, u32, u32), (u32, u32, u32));

/// What `Device::new_texture` creates.
#[derive(Clone, Copy, Debug)]
pub struct TextureDesc {
    pub ty: TextureType,
    pub format: PixelFormat,
    pub width: u32,
    pub height: u32,
    /// Depth of a 3D texture (1 for every other type).
    pub depth: u32,
    /// Mip levels (>= 1, at most the full chain).
    pub levels: u32,
    /// Array slices (cube faces count: 6 per cube).
    pub slices: u32,
    /// Samples per pixel (1, or 2/4/8 for `D2Multisample`).
    pub samples: u32,
    pub usage: TextureUsage,
    pub storage: StorageMode,
    /// The CPU rewrites it often (D3D DYNAMIC / CPU-write textures, per-frame uploads): created
    /// with `allowGPUOptimizedContents = NO`, so `replaceRegion` is a strided copy instead of
    /// Apple GPUs' lossless compression on the CPU (measured: 15 % of SRB2's
    /// samples, docs/designs/perf-quickwins.md 1.3). Sampling such a texture is slightly slower;
    /// static textures keep the default. Shared storage only (ignored otherwise).
    pub cpu_optimized: bool,
}

/// MTLRegion (passed by value; the arm64 ABI handles the 48-byte struct).
#[repr(C)]
#[derive(Clone, Copy)]
struct Region {
    origin: [usize; 3],
    size: [usize; 3],
}

/// MTLTextureSwizzleChannels.
#[repr(C)]
#[derive(Clone, Copy)]
struct Channels([u8; 4]);

/// NSRange.
#[repr(C)]
#[derive(Clone, Copy)]
struct NsRange(usize, usize);

/// A texture or a texture view. `width`/`height` are those of its level 0 (for a view:
/// the first level it covers).
pub struct Texture {
    raw: Id,
    format: PixelFormat,
    ty: TextureType,
    width: u32,
    height: u32,
    depth: u32,
    samples: u32,
    levels: u32,
    slices: u32,
    usage: TextureUsage,
    storage: StorageMode,
    cpu_optimized: bool,
    /// The placement heap it lives in (kept alive while the texture is).
    heap: Option<crate::Heap>,
    /// Its bytes in that heap (offset, Metal's size for it); views share them.
    pub(crate) placement: Option<(usize, usize)>,
    /// The texture whose storage it is: itself, or the texture a view was cut from.
    root: usize,
    /// Its memory's key for the G1 dependency engine: the root, or a texture buffer's buffer.
    key: usize,
    /// A placement sparse texture (sparse.rs): its tiles map to heap tiles.
    pub(crate) sparse: bool,
    /// A texture buffer's storage: the buffer and the view's byte offset in it.
    source: Option<(crate::Buffer, usize)>,
    /// The purgeable state of the storage, shared by the texture and its views (None: it
    /// cannot be purgeable).
    purge: Option<std::sync::Arc<PurgeState>>,
}

/// Whether a texture's storage was made purgeable ([`Texture::set_purgeable`]), so that any
/// encoder or blit taking the texture or a view of it makes it resident first
/// ([`Texture::wake`]).
struct PurgeState {
    /// The texture that owns the storage (+1).
    root: Id,
    /// Held across the Metal call, so a wake on an encoder thread and a purge on the
    /// executor's cannot interleave.
    purged: std::sync::Mutex<bool>,
}

// SAFETY: MTLTexture is thread-safe; the flag is behind a mutex.
unsafe impl Send for PurgeState {}
// SAFETY: as above.
unsafe impl Sync for PurgeState {}

impl Drop for PurgeState {
    fn drop(&mut self) {
        crate::release(self.root);
    }
}

// SAFETY: MTLTexture is thread-safe per Apple's documentation.
unsafe impl Send for Texture {}
// SAFETY: as above.
unsafe impl Sync for Texture {}

impl Drop for Texture {
    fn drop(&mut self) {
        crate::untracked::unregister(self.raw);
        crate::release(self.raw);
    }
}

/// Full mip chain length of a w x h texture.
pub fn max_levels(w: u32, h: u32) -> u32 {
    32 - w.max(h).max(1).leading_zeros()
}

/// The formats of the images a window can show, the only ones [`Texture::retain_2d`]
/// takes (swap chain images: 8-bit, 10-bit and half-float; vmmate-gpu's
/// `frame_conversion` converts each into the frame's pixels).
pub const PRESENTABLE_FORMATS: [PixelFormat; 7] = [
    PixelFormat::Bgra8Unorm,
    PixelFormat::Bgra8UnormSrgb,
    PixelFormat::Rgba8Unorm,
    PixelFormat::Rgba8UnormSrgb,
    PixelFormat::Rgb10a2Unorm,
    PixelFormat::Bgr10a2Unorm,
    PixelFormat::Rgba16Float,
];

/// Bytes a `w x h x d` image of `bpp`-byte pixels occupies with rows `bytes_per_row`
/// apart and images `bytes_per_image` apart (pitches checked: whole pixels, no overlap).
pub fn image_len(
    bpp: usize,
    size: (u32, u32, u32),
    bytes_per_row: usize,
    bytes_per_image: usize,
) -> Result<usize, String> {
    image_len_blocks(bpp, 1, size, bytes_per_row, bytes_per_image)
}

/// [`image_len`] for formats stored in `dim` x `dim` blocks of `bpp` bytes (BC: 4): the
/// size is in texels, rows are rows of blocks.
pub fn image_len_blocks(
    bpp: usize,
    dim: u32,
    (w, h, d): (u32, u32, u32),
    bytes_per_row: usize,
    bytes_per_image: usize,
) -> Result<usize, String> {
    let (w, h) = (w.div_ceil(dim), h.div_ceil(dim));
    if !bytes_per_row.is_multiple_of(bpp) {
        // Metal requires whole pixels per row (the D3D side repacks odd pitches).
        return Err(format!("pitch {bytes_per_row} not a multiple of {bpp}"));
    }
    let row = w as usize * bpp;
    if bytes_per_row < row || w == 0 || h == 0 || d == 0 {
        return Err(format!(
            "pitch {bytes_per_row} for {w}x{h}x{d} pixels of {bpp}"
        ));
    }
    let image = bytes_per_row * (h as usize - 1) + row;
    if d == 1 {
        return Ok(image);
    }
    if bytes_per_image < bytes_per_row * h as usize {
        return Err(format!(
            "image pitch {bytes_per_image} < {h} rows of {bytes_per_row}"
        ));
    }
    Ok(bytes_per_image * (d as usize - 1) + image)
}

impl Device {
    /// A single-level 2D texture.
    pub fn new_texture_2d(
        &self,
        format: PixelFormat,
        width: u32,
        height: u32,
        usage: TextureUsage,
        storage: StorageMode,
    ) -> Result<Texture, String> {
        self.new_texture(&TextureDesc {
            ty: TextureType::D2,
            format,
            width,
            height,
            depth: 1,
            levels: 1,
            slices: 1,
            samples: 1,
            usage,
            storage,
            cpu_optimized: false,
        })
    }

    pub fn new_texture(&self, d: &TextureDesc) -> Result<Texture, String> {
        self.texture_with(d, false)
    }

    /// G1: [`Device::new_texture`] without Metal's hazard tracking, its accesses (and its
    /// views') ordered by the dependency engine of an [`crate::Queue::enable_untracked`]
    /// queue instead ([`crate::untracked`]).
    pub fn new_texture_ordered(&self, d: &TextureDesc) -> Result<Texture, String> {
        let t = self.texture_with(d, true)?;
        crate::untracked::register(t.raw, t.raw as usize, crate::untracked::Hazards::Ordered);
        Ok(t)
    }

    fn texture_with(&self, d: &TextureDesc, untracked: bool) -> Result<Texture, String> {
        let _pool = Pool::new();
        let desc = descriptor(d)?;
        if untracked {
            let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
            // SAFETY: a live +1 descriptor; MTLHazardTrackingModeUntracked = 1.
            unsafe { set(desc, sel!("setHazardTrackingMode:"), 1) };
        }
        let new_tex = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        let t0 = crate::timing::start();
        // SAFETY: `desc` is a +1 MTLTextureDescriptor (released below);
        // newTextureWithDescriptor: returns +1 or nil.
        let t = unsafe {
            let t = new_tex(self.raw(), sel!("newTextureWithDescriptor:"), desc);
            crate::release(desc);
            t
        };
        crate::timing::created(t0);
        if t.is_null() {
            return Err(format!("newTexture {d:?} failed"));
        }
        Ok(Texture::wrap_new(t, d, None))
    }
}

/// A +1 `MTLTextureDescriptor` for `d` (validated: sizes, levels, samples, slices).
pub(crate) fn descriptor(d: &TextureDesc) -> Result<Id, String> {
    let (w, h, depth) = (d.width, d.height, d.depth);
    let deep = d.ty == TextureType::D3;
    if w == 0 || h == 0 || w > 16384 || h > 16384 {
        return Err(format!("texture size {w}x{h}"));
    }
    if depth == 0 || (deep && (w > 2048 || h > 2048 || depth > 2048)) || (!deep && depth != 1) {
        return Err(format!("{:?} of {w}x{h}x{depth}", d.ty));
    }
    if d.levels == 0 || d.levels > max_levels(w.max(depth), h) {
        return Err(format!("{} mip levels for {w}x{h}x{depth}", d.levels));
    }
    let ms = d.ty == TextureType::D2Multisample;
    if (ms && (![2, 4, 8].contains(&d.samples) || d.levels != 1)) || (!ms && d.samples != 1) {
        return Err(format!("{:?} with {} samples", d.ty, d.samples));
    }
    if ms && !matches!(d.storage, StorageMode::Private | StorageMode::Memoryless) {
        return Err("multisampled textures need private or memoryless storage".into());
    }
    if d.storage == StorageMode::Memoryless
        && (d.usage != TextureUsage::RENDER_TARGET
            || d.levels != 1
            || d.slices != 1
            || !matches!(d.ty, TextureType::D2 | TextureType::D2Multisample))
    {
        return Err("memoryless textures are single 2D render targets only".into());
    }
    let arrays = match d.ty {
        TextureType::D3 | TextureType::D2Multisample if d.slices == 1 => 1,
        TextureType::D2 if d.slices == 1 => 1,
        TextureType::D2Array if (1..=2048).contains(&d.slices) => d.slices,
        TextureType::Cube if d.slices == 6 && w == h => 1,
        TextureType::CubeArray
            if d.slices > 0 && d.slices.is_multiple_of(6) && d.slices <= 2046 && w == h =>
        {
            d.slices / 6
        }
        _ => return Err(format!("{:?} with {} slices, {w}x{h}", d.ty, d.slices)),
    };
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let set_bool = msg!(unsafe extern "C" fn(Id, Sel, bool));
    // SAFETY: `new` returns a +1 descriptor (the caller releases it); the setters take
    // NSUInteger values validated above.
    unsafe {
        let desc = get(class!("MTLTextureDescriptor"), sel!("new"));
        set(desc, sel!("setTextureType:"), d.ty as usize);
        set(desc, sel!("setPixelFormat:"), d.format as usize);
        set(desc, sel!("setWidth:"), w as usize);
        set(desc, sel!("setHeight:"), h as usize);
        set(desc, sel!("setDepth:"), depth as usize);
        set(desc, sel!("setSampleCount:"), d.samples as usize);
        set(desc, sel!("setMipmapLevelCount:"), d.levels as usize);
        set(desc, sel!("setArrayLength:"), arrays as usize);
        set(desc, sel!("setUsage:"), d.usage.0);
        set(desc, sel!("setStorageMode:"), d.storage as usize);
        if d.cpu_optimized && d.storage == StorageMode::Shared {
            // macOS 10.15+ (the floor is 27)
            set_bool(desc, sel!("setAllowGPUOptimizedContents:"), false);
        }
        Ok(desc)
    }
}

impl Texture {
    /// Wraps a +1 `MTLTexture` made from `d` (in `heap` when placed).
    pub(crate) fn wrap_new(raw: Id, d: &TextureDesc, heap: Option<crate::Heap>) -> Texture {
        Texture {
            root: raw as usize,
            key: raw as usize,
            raw,
            format: d.format,
            ty: d.ty,
            width: d.width,
            height: d.height,
            depth: d.depth,
            samples: d.samples,
            levels: d.levels,
            slices: d.slices,
            usage: d.usage,
            storage: d.storage,
            cpu_optimized: d.cpu_optimized,
            purge: (heap.is_none() && d.storage != StorageMode::Memoryless).then(|| {
                std::sync::Arc::new(PurgeState {
                    root: crate::retain(raw),
                    purged: std::sync::Mutex::new(false),
                })
            }),
            heap,
            placement: None,
            sparse: false,
            source: None,
        }
    }

    /// Whether it lives in a placement heap (aliasing other resources there), or is a
    /// placement sparse texture (whose tiles may alias them).
    pub fn is_placed(&self) -> bool {
        self.heap.is_some() || self.sparse
    }

    /// The bytes it occupies in its placement heap: (the heap's identity, offset, length);
    /// textures placed over common bytes alias. None for textures of their own and sparse ones.
    pub fn placement(&self) -> Option<(usize, usize, usize)> {
        let h = self.heap.as_ref()?;
        let (offset, len) = self.placement?;
        Some((h.raw() as usize, offset, len))
    }

    /// The identity of its storage: the texture's own, or for a view the texture it was cut
    /// from (views of one texture share it).
    pub fn root(&self) -> usize {
        self.root
    }

    /// Its memory's key for the G1 dependency engine ([`crate::untracked`]): the texture's own,
    /// a view's root, or a texture buffer's buffer.
    pub fn key(&self) -> usize {
        self.key
    }

    /// Whether it is a placement sparse texture (sparse.rs; views of one are too).
    pub fn is_sparse(&self) -> bool {
        self.sparse
    }

    /// Wraps a +1 single-level, single-sample `MTLTexture` the caller created.
    pub(crate) fn from_raw(
        raw: Id,
        format: PixelFormat,
        ty: TextureType,
        (width, height): (u32, u32),
        usage: TextureUsage,
        storage: StorageMode,
    ) -> Texture {
        Texture {
            root: raw as usize,
            key: raw as usize,
            raw,
            format,
            ty,
            width,
            height,
            depth: 1,
            samples: 1,
            levels: 1,
            slices: 1,
            usage,
            storage,
            cpu_optimized: false,
            heap: None,
            placement: None,
            sparse: false,
            source: None,
            purge: None,
        }
    }

    /// Takes a new reference on a single-level, single-sample 2D `MTLTexture` made by
    /// someone else (MoltenVK's swapchain images: vmmate's Vulkan layer presents), reading
    /// its size and format from it. None: nil, another kind of texture, or a format a
    /// window cannot show (only the presentable 8-bit, 10-bit and half-float ones).
    ///
    /// # Safety
    /// `raw` is nil or a live `MTLTexture`.
    pub unsafe fn retain_2d(raw: Id) -> Option<Texture> {
        if raw.is_null() {
            return None;
        }
        let get = msg!(unsafe extern "C" fn(Id, crate::Sel) -> usize);
        // SAFETY: plain property getters of a live MTLTexture (contract).
        let (ty, fmt, w, h, levels, samples, slices, usage, storage) = unsafe {
            (
                get(raw, sel!("textureType")),
                get(raw, sel!("pixelFormat")),
                get(raw, sel!("width")),
                get(raw, sel!("height")),
                get(raw, sel!("mipmapLevelCount")),
                get(raw, sel!("sampleCount")),
                get(raw, sel!("arrayLength")),
                get(raw, sel!("usage")),
                get(raw, sel!("storageMode")),
            )
        };
        let format = PRESENTABLE_FORMATS
            .iter()
            .copied()
            .find(|f| *f as usize == fmt)?;
        let fits = |v: usize| u32::try_from(v).ok().filter(|v| (1..=16384).contains(v));
        if ty != TextureType::D2 as usize || levels != 1 || samples != 1 || slices != 1 {
            return None;
        }
        let (width, height) = (fits(w)?, fits(h)?);
        let storage = if storage == StorageMode::Shared as usize {
            StorageMode::Shared
        } else {
            StorageMode::Private
        };
        Some(Texture::from_raw(
            crate::retain(raw),
            format,
            TextureType::D2,
            (width, height),
            TextureUsage(usage),
            storage,
        ))
    }

    pub fn raw(&self) -> Id {
        self.raw
    }

    /// The texture's `MTLResourceID` (`-[MTLTexture gpuResourceID]`, macOS 13+, a 64-bit
    /// value): what a texture field of an argument buffer or a heap record holds (bindless,
    /// d3d12.md 12.18).
    pub fn gpu_resource_id(&self) -> u64 {
        let f = msg!(unsafe extern "C" fn(Id, Sel) -> u64);
        // SAFETY: -[MTLTexture gpuResourceID] on a live texture; MTLResourceID is one u64
        // returned in x0.
        unsafe { f(self.raw, sel!("gpuResourceID")) }
    }

    pub fn format(&self) -> PixelFormat {
        self.format
    }

    pub fn texture_type(&self) -> TextureType {
        self.ty
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Depth of level 0 (1 unless 3D).
    pub fn depth(&self) -> u32 {
        self.depth
    }

    /// Samples per pixel (1 unless multisampled).
    pub fn samples(&self) -> u32 {
        self.samples
    }

    pub fn storage(&self) -> StorageMode {
        self.storage
    }

    /// Whether it lives in tile memory only: its passes never load or store it (the render
    /// pass setup enforces DontCare for both).
    pub fn memoryless(&self) -> bool {
        self.storage == StorageMode::Memoryless
    }

    /// Sets the purgeable state of its storage (Empty: the contents may be discarded and the
    /// pages given back; NonVolatile before it is used again). Returns the previous state, or
    /// KeepCurrent for textures that cannot be purgeable (heap and sparse textures, texture
    /// buffers, memoryless ones). Call it on a texture, not on a view of one.
    pub fn set_purgeable(&self, state: Purgeable) -> Purgeable {
        if self.heap.is_some() || self.sparse || self.source.is_some() || self.memoryless() {
            return Purgeable::KeepCurrent;
        }
        let mut purged = self
            .purge
            .as_ref()
            .map(|p| p.purged.lock().unwrap_or_else(|e| e.into_inner()));
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize) -> usize);
        // SAFETY: -[MTLResource setPurgeableState:] on a live texture we own, with an
        // MTLPurgeableState value; it returns the previous state.
        let prev = unsafe { f(self.raw, sel!("setPurgeableState:"), state as usize) };
        if let Some(g) = purged.as_mut()
            && state != Purgeable::KeepCurrent
        {
            **g = state != Purgeable::NonVolatile;
        }
        drop(purged);
        match prev {
            2 => Purgeable::NonVolatile,
            3 => Purgeable::Volatile,
            4 => Purgeable::Empty,
            _ => Purgeable::KeepCurrent,
        }
    }

    /// Makes the storage of this texture (or of the texture this is a view of) resident
    /// again if it was made purgeable: every encoder and blit that takes a texture calls it,
    /// so no use can reach purged storage. True if it was purgeable (its contents are
    /// undefined when it was Empty).
    pub fn wake(&self) -> bool {
        let Some(p) = &self.purge else {
            return false;
        };
        let mut purged = p.purged.lock().unwrap_or_else(|e| e.into_inner());
        if !*purged {
            return false;
        }
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize) -> usize);
        // SAFETY: -[MTLResource setPurgeableState:] on the live (+1) texture that owns the
        // storage, with MTLPurgeableStateNonVolatile.
        unsafe {
            f(
                p.root,
                sel!("setPurgeableState:"),
                Purgeable::NonVolatile as usize,
            )
        };
        *purged = false;
        // only purged textures get here: a use their owner did not make resident first (with
        // the speculation policy's purges, one it did not see; the contents may be lost)
        static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!(
                "vmmate-metal: a purgeable {:?} {}x{} texture was taken by an encoder or blit before it was made resident: made resident (logged once)",
                self.format, self.width, self.height
            );
        }
        true
    }

    /// Whether its storage is purgeable now (set by [`Texture::set_purgeable`], cleared by it
    /// or by [`Texture::wake`]).
    pub fn purged(&self) -> bool {
        self.purge
            .as_ref()
            .is_some_and(|p| *p.purged.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// A texture buffer made by [`crate::Buffer::texture_view`] (or a view of one): its
    /// buffer, the byte offset in it and the byte length (width x texel size).
    pub fn buffer_source(&self) -> Option<(&crate::Buffer, usize, usize)> {
        self.source
            .as_ref()
            .map(|(b, off)| (b, *off, self.width as usize * self.format.bytes_per_pixel()))
    }

    pub fn levels(&self) -> u32 {
        self.levels
    }

    pub fn slices(&self) -> u32 {
        self.slices
    }

    pub fn usage(&self) -> TextureUsage {
        self.usage
    }

    /// Created with `allowGPUOptimizedContents = NO` ([`TextureDesc::cpu_optimized`]).
    pub fn cpu_optimized(&self) -> bool {
        self.cpu_optimized
    }

    /// The descriptor that creates a texture like this one (for a view: like the levels
    /// and slices it covers).
    pub fn desc(&self) -> TextureDesc {
        TextureDesc {
            ty: self.ty,
            format: self.format,
            width: self.width,
            height: self.height,
            depth: self.depth,
            levels: self.levels,
            slices: self.slices,
            samples: self.samples,
            usage: self.usage,
            storage: self.storage,
            cpu_optimized: self.cpu_optimized,
        }
    }

    /// Size of mip `level`.
    pub fn level_size(&self, level: u32) -> (u32, u32) {
        ((self.width >> level).max(1), (self.height >> level).max(1))
    }

    /// Width, height and depth of mip `level`.
    pub fn level_extent(&self, level: u32) -> (u32, u32, u32) {
        let (w, h) = self.level_size(level);
        (w, h, (self.depth >> level).max(1))
    }

    /// A view of levels `levels` and slices `slices` as `ty` in `format`. Metal's rules
    /// are checked here (it raises an exception rather than failing): the ranges must lie
    /// inside the texture; 2D views cover one slice, cube views 6 (cube arrays a multiple
    /// of 6); a different format other than its sRGB twin
    /// ([`PixelFormat::needs_format_view`]) needs `PIXEL_FORMAT_VIEW` usage and the same pixel size,
    /// and depth formats are never reinterpreted, except for the stencil view
    /// (`X32Stencil8`, `PIXEL_FORMAT_VIEW` usage) of a `Depth32FloatStencil8` texture.
    pub fn view(
        &self,
        format: PixelFormat,
        ty: TextureType,
        levels: Range<u32>,
        slices: Range<u32>,
    ) -> Result<Texture, String> {
        self.view_swizzled(format, ty, levels, slices, NO_SWIZZLE)
    }

    /// [`Texture::view`] whose channels read through `swizzle` (e.g. alpha = one for
    /// D3D's X8 formats). A swizzle alone needs no `PIXEL_FORMAT_VIEW` usage.
    pub fn view_swizzled(
        &self,
        format: PixelFormat,
        ty: TextureType,
        levels: Range<u32>,
        slices: Range<u32>,
        swizzle: Swizzles,
    ) -> Result<Texture, String> {
        let bad = |what: &str| {
            Err(format!(
                "view {format:?} {ty:?} {levels:?} {slices:?}: {what}"
            ))
        };
        if levels.is_empty() || levels.end > self.levels {
            return bad("level range");
        }
        if slices.is_empty() || slices.end > self.slices {
            return bad("slice range");
        }
        let n = slices.end - slices.start;
        let cube_source = matches!(self.ty, TextureType::Cube | TextureType::CubeArray);
        // 3D and multisampled textures only view as their own type.
        let special = |t| matches!(t, TextureType::D3 | TextureType::D2Multisample);
        let ok = match ty {
            TextureType::D2 => n == 1,
            TextureType::D2Array => true,
            TextureType::Cube => n == 6 && (cube_source || self.width == self.height),
            TextureType::CubeArray => {
                n.is_multiple_of(6) && (cube_source || self.width == self.height)
            }
            TextureType::D3 | TextureType::D2Multisample => ty == self.ty,
            TextureType::TextureBuffer => false,
        } && self.ty != TextureType::TextureBuffer
            && (self.ty != TextureType::D2 || matches!(ty, TextureType::D2 | TextureType::D2Array))
            && (!special(self.ty) || ty == self.ty);
        if !ok {
            return bad("type / slice count");
        }
        if format == PixelFormat::X32Stencil8 {
            // a stencil view: the stencil aspect of a depth + stencil texture
            if !self.format.has_stencil() {
                return bad("stencil views need a depth + stencil texture");
            }
            if !self.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW) {
                return bad("texture lacks pixel-format-view usage");
            }
        } else if format != self.format {
            if self.format.is_depth() || format.is_depth() {
                return bad("depth formats cannot be reinterpreted");
            }
            if self.format.needs_format_view(format)
                && !self.usage.contains(TextureUsage::PIXEL_FORMAT_VIEW)
            {
                return bad("texture lacks pixel-format-view usage");
            }
            if format.bytes_per_pixel() != self.format.bytes_per_pixel() {
                return bad("pixel size differs");
            }
        }
        let _pool = Pool::new();
        let level_range = NsRange(levels.start as usize, (levels.end - levels.start) as usize);
        let slice_range = NsRange(slices.start as usize, n as usize);
        let plain = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, NsRange, NsRange) -> Id);
        let swizzled =
            msg!(unsafe extern "C" fn(Id, Sel, usize, usize, NsRange, NsRange, Channels) -> Id);
        // SAFETY: the arguments satisfy Metal's view rules (checked above); returns +1.
        // The swizzle is a 4-byte struct passed by value (in a register on arm64 and
        // x86_64; no struct is returned).
        let v = unsafe {
            if swizzle == NO_SWIZZLE {
                plain(
                    self.raw,
                    sel!("newTextureViewWithPixelFormat:textureType:levels:slices:"),
                    format as usize,
                    ty as usize,
                    level_range,
                    slice_range,
                )
            } else {
                swizzled(
                    self.raw,
                    sel!("newTextureViewWithPixelFormat:textureType:levels:slices:swizzle:"),
                    format as usize,
                    ty as usize,
                    level_range,
                    slice_range,
                    Channels(swizzle.map(|c| c as u8)),
                )
            }
        };
        if v.is_null() {
            return bad("Metal returned nil");
        }
        let (width, height, depth) = self.level_extent(levels.start);
        if let Some(r) = crate::untracked::lookup(self.raw) {
            crate::untracked::register(v, r.key, r.mode);
        }
        Ok(Texture {
            root: self.root,
            key: self.key,
            raw: v,
            format,
            ty,
            width,
            height,
            depth,
            samples: self.samples,
            levels: levels.end - levels.start,
            slices: n,
            usage: self.usage,
            storage: self.storage,
            cpu_optimized: self.cpu_optimized,
            heap: self.heap.clone(),
            placement: self.placement,
            sparse: self.sparse,
            // (views keep the texel size: Metal's format views stay in a size class)
            source: self.source.clone(),
            purge: self.purge.clone(),
        })
    }

    /// Box `b` with its extent clipped to `level` where it runs past the level's edge by
    /// less than one block (block-compressed formats: D3D addresses whole blocks, so a
    /// 2x2 mip is updated as a 4x4 box; Metal wants the texel extent). Other formats and
    /// boxes are returned as they are.
    pub fn fit_box(&self, level: u32, b: TexBox) -> TexBox {
        let dim = self.format.block_dim();
        if dim == 1 || level >= self.levels {
            return b;
        }
        let ((x, y, z), (w, h, d)) = b;
        let (lw, lh, _) = self.level_extent(level);
        let fit = |o: u32, n: u32, max: u32| {
            let end = o.saturating_add(n);
            if end > max && end <= max.next_multiple_of(dim) && o < max {
                max - o
            } else {
                n
            }
        };
        ((x, y, z), (fit(x, w, lw), fit(y, h, lh), d))
    }

    /// Checks that box `b` lies inside `level`/`slice`.
    pub fn check_box(&self, level: u32, slice: u32, b: TexBox) -> Result<(), String> {
        let ((x, y, z), (w, h, d)) = b;
        if level >= self.levels || slice >= self.slices {
            return Err(format!("level {level} / slice {slice} outside the texture"));
        }
        let (lw, lh, ld) = self.level_extent(level);
        let fits = |o: u32, n: u32, max: u32| o.checked_add(n).is_some_and(|e| e <= max);
        if w == 0 || h == 0 || d == 0 || !fits(x, w, lw) || !fits(y, h, lh) || !fits(z, d, ld) {
            return Err(format!(
                "box {x},{y},{z} {w}x{h}x{d} outside {lw}x{lh}x{ld}"
            ));
        }
        Ok(())
    }

    /// Bytes a `w x h x d` image occupies with rows `bytes_per_row` apart and images
    /// `bytes_per_image` apart (pitches checked: whole pixels, no overlap).
    pub fn image_len(
        &self,
        size: (u32, u32, u32),
        bytes_per_row: usize,
        bytes_per_image: usize,
    ) -> Result<usize, String> {
        image_len_blocks(
            self.format.bytes_per_pixel(),
            self.format.block_dim(),
            size,
            bytes_per_row,
            bytes_per_image,
        )
    }

    /// Validate a CPU access to box `b` of `level`/`slice` through `len` bytes; returns
    /// the region.
    fn region(
        &self,
        level: u32,
        slice: u32,
        b: TexBox,
        len: usize,
        (bytes_per_row, bytes_per_image): (usize, usize),
    ) -> Result<Region, String> {
        if self.storage != StorageMode::Shared {
            return Err("CPU access to a private-storage texture".into());
        }
        if self.format.has_stencil() {
            return Err("CPU access to a depth/stencil texture".into());
        }
        self.check_box(level, slice, b)?;
        let ((x, y, z), (w, h, d)) = b;
        let need = self.image_len((w, h, d), bytes_per_row, bytes_per_image)?;
        if len < need {
            return Err(format!(
                "{len} bytes too small for {w}x{h}x{d} ({need} needed)"
            ));
        }
        Ok(Region {
            origin: [x as usize, y as usize, z as usize],
            size: [w as usize, h as usize, d as usize],
        })
    }

    /// Upload `bytes` (rows `bytes_per_row` apart) into rectangle (x, y, w, h) of level
    /// 0, slice 0.
    pub fn upload(
        &self,
        rect: (u32, u32, u32, u32),
        bytes: &[u8],
        bytes_per_row: usize,
    ) -> Result<(), String> {
        self.upload_to(0, 0, rect, bytes, bytes_per_row)
    }

    /// Upload into rectangle (x, y, w, h) of mip `level`, array slice `slice`.
    pub fn upload_to(
        &self,
        level: u32,
        slice: u32,
        rect: (u32, u32, u32, u32),
        bytes: &[u8],
        bytes_per_row: usize,
    ) -> Result<(), String> {
        let (x, y, w, h) = rect;
        self.upload_box(
            level,
            slice,
            ((x, y, 0), (w, h, 1)),
            bytes,
            bytes_per_row,
            0,
        )
    }

    /// Upload into box `b` of mip `level`, array slice `slice` (rows `bytes_per_row`
    /// apart, 3D images `bytes_per_image` apart).
    pub fn upload_box(
        &self,
        level: u32,
        slice: u32,
        b: TexBox,
        bytes: &[u8],
        bytes_per_row: usize,
        bytes_per_image: usize,
    ) -> Result<(), String> {
        let pitches = (bytes_per_row, bytes_per_image);
        let r = self.region(level, slice, b, bytes.len(), pitches)?;
        let bytes_per_image = if b.1.2 > 1 { bytes_per_image } else { 0 };
        let f =
            msg!(unsafe extern "C" fn(Id, Sel, Region, usize, usize, *const c_void, usize, usize));
        // SAFETY: region, level, slice and source size validated above; shared storage is
        // CPU-writable.
        unsafe {
            f(
                self.raw,
                sel!("replaceRegion:mipmapLevel:slice:withBytes:bytesPerRow:bytesPerImage:"),
                r,
                level as usize,
                slice as usize,
                bytes.as_ptr().cast(),
                bytes_per_row,
                bytes_per_image,
            )
        };
        Ok(())
    }

    /// Read rectangle (x, y, w, h) of level 0, slice 0 into `out` (rows `bytes_per_row`
    /// apart). GPU writes must have completed (wait on the command buffer first).
    pub fn read(
        &self,
        rect: (u32, u32, u32, u32),
        out: &mut [u8],
        bytes_per_row: usize,
    ) -> Result<(), String> {
        self.read_from(0, 0, rect, out, bytes_per_row)
    }

    /// Read rectangle (x, y, w, h) of mip `level`, array slice `slice`.
    pub fn read_from(
        &self,
        level: u32,
        slice: u32,
        rect: (u32, u32, u32, u32),
        out: &mut [u8],
        bytes_per_row: usize,
    ) -> Result<(), String> {
        let (x, y, w, h) = rect;
        self.read_box(level, slice, ((x, y, 0), (w, h, 1)), out, bytes_per_row, 0)
    }

    /// Read box `b` of mip `level`, array slice `slice` into `out` (rows `bytes_per_row`
    /// apart, 3D images `bytes_per_image` apart). GPU writes must have completed.
    pub fn read_box(
        &self,
        level: u32,
        slice: u32,
        b: TexBox,
        out: &mut [u8],
        bytes_per_row: usize,
        bytes_per_image: usize,
    ) -> Result<(), String> {
        let pitches = (bytes_per_row, bytes_per_image);
        let r = self.region(level, slice, b, out.len(), pitches)?;
        let bytes_per_image = if b.1.2 > 1 { bytes_per_image } else { 0 };
        let f =
            msg!(unsafe extern "C" fn(Id, Sel, *mut c_void, usize, usize, Region, usize, usize));
        // SAFETY: region, level, slice and destination size validated above.
        unsafe {
            f(
                self.raw,
                sel!("getBytes:bytesPerRow:bytesPerImage:fromRegion:mipmapLevel:slice:"),
                out.as_mut_ptr().cast(),
                bytes_per_row,
                bytes_per_image,
                r,
                level as usize,
                slice as usize,
            )
        };
        Ok(())
    }

    /// Level 0, slice 0, tightly packed (allocates; for tests and debugging).
    pub fn read_all(&self) -> Result<Vec<u8>, String> {
        self.read_level(0, 0)
    }

    /// A whole level/slice, tightly packed (allocates; for tests and debugging).
    pub fn read_level(&self, level: u32, slice: u32) -> Result<Vec<u8>, String> {
        let (w, h) = self.level_size(level);
        let pitch = self.format.row_bytes(w);
        let mut v = vec![0u8; pitch * self.format.rows(h)];
        self.read_from(level, slice, (0, 0, w, h), &mut v, pitch)?;
        Ok(v)
    }
}

/// Longest texture buffer (texels) Apple GPUs take (Metal feature set tables: 2^28).
pub const MAX_TEXTURE_BUFFER_TEXELS: u32 = 1 << 28;

impl Device {
    /// Byte alignment of a texture buffer's offset into its buffer
    /// (`minimumTextureBufferAlignmentForPixelFormat:`).
    pub fn texture_buffer_alignment(&self, format: PixelFormat) -> usize {
        let f = msg!(unsafe extern "C" fn(Id, Sel, usize) -> usize);
        // SAFETY: plain query on the live device with a valid pixel format value.
        let a = unsafe {
            f(
                self.raw(),
                sel!("minimumTextureBufferAlignmentForPixelFormat:"),
                format as usize,
            )
        };
        a.max(1)
    }
}

impl crate::Buffer {
    /// A texture buffer (`TextureType::TextureBuffer`) of `texels` texels of `format`
    /// over this buffer's bytes from `offset`: no copy, the texture reads and writes the
    /// buffer's memory (D3D's typed / raw / structured buffer views). Metal raises an
    /// exception on bad arguments, so they are checked here: `offset` aligned to
    /// [`Device::texture_buffer_alignment`], the texels inside the buffer, at most
    /// [`MAX_TEXTURE_BUFFER_TEXELS`], no depth formats.
    pub fn texture_view(
        &self,
        dev: &Device,
        format: PixelFormat,
        offset: usize,
        texels: u32,
        usage: TextureUsage,
    ) -> Result<Texture, String> {
        let bad = |what: &str| {
            Err(format!(
                "texture buffer {format:?} +{offset} x{texels}: {what}"
            ))
        };
        if format.is_depth() {
            return bad("depth format");
        }
        // Metal asserts on linear (buffer) textures of these.
        if format.is_compressed() || format == PixelFormat::Rgb9e5Float {
            return bad("block-compressed or shared-exponent format");
        }
        if texels == 0 || texels > MAX_TEXTURE_BUFFER_TEXELS {
            return bad("texel count");
        }
        if !offset.is_multiple_of(dev.texture_buffer_alignment(format)) {
            return bad("offset alignment");
        }
        let row = texels as usize * format.bytes_per_pixel();
        if offset.checked_add(row).is_none_or(|end| end > self.len()) {
            return bad("range outside the buffer");
        }
        let _pool = Pool::new();
        let desc = msg!(unsafe extern "C" fn(Id, Sel, usize, usize, usize, usize) -> Id);
        let new = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, usize) -> Id);
        // SAFETY: the class method returns an autoreleased descriptor (drained by `_pool`
        // after use); newTextureWithDescriptor:offset:bytesPerRow: gets arguments checked
        // above and returns +1 or nil. Resource options 0 = shared storage, like the buffer.
        let t = unsafe {
            let d = desc(
                class!("MTLTextureDescriptor"),
                sel!("textureBufferDescriptorWithPixelFormat:width:resourceOptions:usage:"),
                format as usize,
                texels as usize,
                0,
                usage.0,
            );
            if d.is_null() {
                return bad("no descriptor");
            }
            new(
                self.raw(),
                sel!("newTextureWithDescriptor:offset:bytesPerRow:"),
                d,
                offset,
                row,
            )
        };
        if t.is_null() {
            return bad("Metal returned nil");
        }
        if let Some(r) = crate::untracked::lookup(self.raw()) {
            crate::untracked::register(t, r.key, r.mode);
        }
        Ok(Texture {
            root: t as usize,
            key: self.raw() as usize,
            raw: t,
            format,
            ty: TextureType::TextureBuffer,
            width: texels,
            height: 1,
            depth: 1,
            samples: 1,
            levels: 1,
            slices: 1,
            usage,
            storage: StorageMode::Shared,
            cpu_optimized: true, // a buffer's linear rows
            heap: None,
            placement: None,
            sparse: false,
            source: Some((self.clone(), offset)),
            purge: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texture_upload_and_readback_round_trip() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        for fmt in [PixelFormat::Rgba8Unorm, PixelFormat::Bgra8Unorm] {
            let (w, h) = (5u32, 3u32);
            let t = dev
                .new_texture_2d(
                    fmt,
                    w,
                    h,
                    TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET,
                    StorageMode::Shared,
                )
                .unwrap();
            assert_eq!((t.width(), t.height(), t.format()), (w, h, fmt));
            let px: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 + 3) as u8).collect();
            t.upload((0, 0, w, h), &px, w as usize * 4).unwrap();
            assert_eq!(t.read_all().unwrap(), px, "{fmt:?}");

            // sub-rectangle with a padded source pitch
            let src = [
                1u8, 2, 3, 4, 5, 6, 7, 8, 0xee, 0xee, 0xee, 0xee, //
                9, 10, 11, 12, 13, 14, 15, 16,
            ];
            t.upload((3, 1, 2, 2), &src, 12).unwrap();
            assert!(
                t.upload((3, 1, 2, 2), &src, 10).is_err(),
                "partial-pixel pitch"
            );
            let mut out = [0u8; 16];
            t.read((3, 1, 2, 2), &mut out, 8).unwrap();
            assert_eq!(out, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
            // untouched pixel (0, 0) keeps its value
            let mut p0 = [0u8; 4];
            t.read((0, 0, 1, 1), &mut p0, 4).unwrap();
            assert_eq!(&p0, &px[..4]);

            assert!(t.upload((4, 0, 2, 1), &[0; 8], 8).is_err(), "x overflow");
            assert!(t.upload((0, 0, 2, 2), &[0; 15], 8).is_err(), "short source");
            assert!(
                t.read((0, 0, 2, 1), &mut [0u8; 8], 4).is_err(),
                "pitch < row"
            );
        }
        let private = dev
            .new_texture_2d(
                PixelFormat::Bgra8Unorm,
                4,
                4,
                TextureUsage::RENDER_TARGET,
                StorageMode::Private,
            )
            .unwrap();
        assert!(
            private.read_all().is_err(),
            "private storage refuses CPU reads"
        );
        assert!(
            dev.new_texture_2d(
                PixelFormat::Rgba8Unorm,
                0,
                4,
                TextureUsage::SHADER_READ,
                StorageMode::Shared
            )
            .is_err()
        );
    }

    fn desc(ty: TextureType, w: u32, levels: u32, slices: u32) -> TextureDesc {
        TextureDesc {
            ty,
            format: PixelFormat::Rgba8Unorm,
            width: w,
            height: w,
            depth: 1,
            levels,
            slices,
            samples: 1,
            usage: TextureUsage::SHADER_READ | TextureUsage::PIXEL_FORMAT_VIEW,

            storage: StorageMode::Shared,
            cpu_optimized: false,
        }
    }

    #[test]
    fn cpu_optimized_textures_skip_gpu_optimized_contents() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> bool);
        let mut d = desc(TextureType::D2, 64, 1, 1);
        let plain = dev.new_texture(&d).unwrap();
        d.cpu_optimized = true;
        let linear = dev.new_texture(&d).unwrap();
        // SAFETY: live MTLTextures; a BOOL getter (macOS 10.15+).
        let (p, l) = unsafe {
            (
                get(plain.raw, sel!("allowGPUOptimizedContents")),
                get(linear.raw, sel!("allowGPUOptimizedContents")),
            )
        };
        assert!(p && !l, "default {p}, cpu_optimized {l}");
        assert!(!plain.cpu_optimized() && linear.cpu_optimized());
        // kept by desc() (recreation) and by views
        assert!(linear.desc().cpu_optimized);
        let v = linear
            .view(PixelFormat::Rgba8UnormSrgb, TextureType::D2, 0..1, 0..1)
            .unwrap();
        assert!(v.cpu_optimized());
        // uploads and readbacks behave the same
        let px: Vec<u8> = (0..64 * 64 * 4).map(|i| (i * 7) as u8).collect();
        linear.upload((0, 0, 64, 64), &px, 64 * 4).unwrap();
        assert_eq!(linear.read_all().unwrap(), px);
        // private storage ignores the flag (Metal requires the default there)
        d.storage = StorageMode::Private;
        let private = dev.new_texture(&d).unwrap();
        // SAFETY: as above.
        assert!(unsafe { get(private.raw, sel!("allowGPUOptimizedContents")) });
    }

    #[test]
    fn mips_and_slices_round_trip_and_views_share_storage() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        assert_eq!(
            (max_levels(8, 8), max_levels(5, 3), max_levels(1, 1)),
            (4, 3, 1)
        );
        let t = dev
            .new_texture(&desc(TextureType::D2Array, 8, 4, 3))
            .unwrap();
        // every (level, slice) gets its own fill byte
        for level in 0..4 {
            for slice in 0..3 {
                let (w, h) = t.level_size(level);
                let fill = (level * 16 + slice) as u8;
                let px = vec![fill; (w * h * 4) as usize];
                t.upload_to(level, slice, (0, 0, w, h), &px, w as usize * 4)
                    .unwrap();
            }
        }
        assert_eq!(t.read_level(2, 1).unwrap(), vec![33u8; 2 * 2 * 4]);
        assert_eq!(t.read_level(3, 2).unwrap(), vec![50u8; 4]);
        assert!(t.read_level(4, 0).is_err() && t.read_level(0, 3).is_err());

        // A 2D sRGB view of level 1, slice 2: same bytes, own size.
        let v = t
            .view(PixelFormat::Rgba8UnormSrgb, TextureType::D2, 1..2, 2..3)
            .unwrap();
        assert_eq!(
            (v.width(), v.height(), v.levels(), v.slices()),
            (4, 4, 1, 1)
        );
        assert_eq!(v.read_all().unwrap(), vec![18u8; 4 * 4 * 4]);
        // writes through the view land in the parent
        v.upload((0, 0, 1, 1), &[7, 7, 7, 7], 4).unwrap();
        let mut p = [0u8; 4];
        t.read_from(1, 2, (0, 0, 1, 1), &mut p, 4).unwrap();
        assert_eq!(p, [7; 4]);

        // Metal's view rules are checked instead of raising.
        let bad = [
            t.view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..5, 0..1),
            t.view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 0..2),
            t.view(PixelFormat::Rgba8Unorm, TextureType::Cube, 0..1, 0..3),
            t.view(PixelFormat::Rgba16Float, TextureType::D2, 0..1, 0..1),
            t.view(PixelFormat::Depth32Float, TextureType::D2, 0..1, 0..1),
        ];
        for (i, b) in bad.iter().enumerate() {
            assert!(b.is_err(), "bad view {i}");
        }
        let plain = dev
            .new_texture(&TextureDesc {
                usage: TextureUsage::SHADER_READ,
                ..desc(TextureType::D2, 4, 1, 1)
            })
            .unwrap();
        assert!(
            plain
                .view(PixelFormat::Rgba8Uint, TextureType::D2, 0..1, 0..1)
                .is_err(),
            "no pixel-format-view usage"
        );
        assert!(
            plain
                .view(PixelFormat::Rgba8UnormSrgb, TextureType::D2, 0..1, 0..1)
                .is_ok(),
            "the sRGB twin needs no pixel-format-view usage (opt-plat-gfx)"
        );
        assert!(
            plain
                .view(PixelFormat::Rgba8Unorm, TextureType::D2Array, 0..1, 0..1)
                .is_ok()
        );

        let cube = dev.new_texture(&desc(TextureType::Cube, 4, 3, 6)).unwrap();
        assert!(
            cube.view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 4..5)
                .is_ok()
        );
        assert!(dev.new_texture(&desc(TextureType::Cube, 4, 1, 5)).is_err());
        assert!(
            dev.new_texture(&desc(TextureType::D2, 4, 4, 1)).is_err(),
            "4 > 3 levels"
        );
    }

    #[test]
    fn memoryless_render_targets_and_purgeable_storage() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let dev = Device::system_default().expect("Metal device");
        let ml = |ty, samples, usage| TextureDesc {
            ty,
            format: PixelFormat::Rgba8Unorm,
            width: 64,
            height: 32,
            depth: 1,
            levels: 1,
            slices: 1,
            samples,
            usage,
            storage: StorageMode::Memoryless,
            cpu_optimized: false,
        };
        let t = dev
            .new_texture(&ml(
                TextureType::D2Multisample,
                4,
                TextureUsage::RENDER_TARGET,
            ))
            .expect("memoryless 4x target (every Apple GPU)");
        assert!(t.memoryless());
        assert_eq!(t.set_purgeable(Purgeable::Empty), Purgeable::KeepCurrent);
        let d = TextureDesc {
            format: PixelFormat::Depth32Float,
            ..ml(TextureType::D2, 1, TextureUsage::RENDER_TARGET)
        };
        assert!(dev.new_texture(&d).is_ok(), "memoryless depth");
        assert!(
            dev.new_texture(&ml(
                TextureType::D2,
                1,
                TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ
            ))
            .is_err(),
            "memoryless and sampled"
        );
        assert!(
            dev.new_texture(&TextureDesc {
                levels: 2,
                ..ml(TextureType::D2, 1, TextureUsage::RENDER_TARGET)
            })
            .is_err(),
            "memoryless mip chain"
        );
        let p = dev
            .new_texture_2d(
                PixelFormat::Rgba8Unorm,
                64,
                32,
                TextureUsage::RENDER_TARGET,
                StorageMode::Private,
            )
            .unwrap();
        assert_eq!(p.set_purgeable(Purgeable::Empty), Purgeable::NonVolatile);
        assert!(p.purged());
        assert!(matches!(
            p.set_purgeable(Purgeable::NonVolatile),
            Purgeable::Empty | Purgeable::NonVolatile
        ));
        assert!(!p.purged());
        assert_eq!(
            p.set_purgeable(Purgeable::KeepCurrent),
            Purgeable::NonVolatile
        );
        // A view taken by an encoder or blit wakes the purged storage
        let v = p
            .view(PixelFormat::Rgba8Unorm, TextureType::D2, 0..1, 0..1)
            .unwrap();
        assert!(!v.wake() && !p.wake());
        p.set_purgeable(Purgeable::Empty);
        assert!(v.wake());
        assert!(!p.wake());
        assert_eq!(
            p.set_purgeable(Purgeable::KeepCurrent),
            Purgeable::NonVolatile
        );
        p.set_purgeable(Purgeable::Volatile);
        let q = dev
            .new_texture_2d(
                PixelFormat::Rgba8Unorm,
                64,
                32,
                TextureUsage::RENDER_TARGET,
                StorageMode::Private,
            )
            .unwrap();
        let queue = dev.new_queue().unwrap();
        let mut cb = queue.command_buffer();
        cb.blit()
            .copy_texture(&p, (0, 0), ((0, 0, 0), (64, 32, 1)), &q, (0, 0), (0, 0, 0))
            .unwrap();
        assert_eq!(
            p.set_purgeable(Purgeable::KeepCurrent),
            Purgeable::NonVolatile
        );
        cb.commit();
        cb.wait().unwrap();
    }
}
