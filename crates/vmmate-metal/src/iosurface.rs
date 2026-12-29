//! IOSurfaces: GPU memory that more than one API (or process) can use. winemagic's
//! OpenGL present blits each frame into one with OpenGL (`CGLTexImageIOSurface2D`) and
//! copies it into the window's frame with Metal, so no pixel crosses the CPU.

use crate::{Device, Id, PixelFormat, StorageMode, Texture, TextureType, TextureUsage};
use std::ffi::c_void;

type CfTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(alloc: CfTypeRef, ty: isize, value: *const c_void) -> CfTypeRef;
    fn CFDictionaryCreate(
        alloc: CfTypeRef,
        keys: *const CfTypeRef,
        values: *const CfTypeRef,
        n: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> CfTypeRef;
    fn CFRelease(cf: CfTypeRef);
    static kCFTypeArrayCallBacks: c_void;
    fn CFArrayCreate(
        alloc: CfTypeRef,
        values: *const CfTypeRef,
        n: isize,
        cb: *const c_void,
    ) -> CfTypeRef;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: CfTypeRef;
    static kIOSurfaceHeight: CfTypeRef;
    static kIOSurfaceBytesPerElement: CfTypeRef;
    static kIOSurfacePixelFormat: CfTypeRef;
    static kIOSurfacePlaneInfo: CfTypeRef;
    static kIOSurfacePlaneWidth: CfTypeRef;
    static kIOSurfacePlaneHeight: CfTypeRef;
    static kIOSurfacePlaneBytesPerRow: CfTypeRef;
    static kIOSurfacePlaneBytesPerElement: CfTypeRef;
    static kIOSurfacePlaneOffset: CfTypeRef;
    static kIOSurfacePlaneSize: CfTypeRef;
    static kIOSurfaceAllocSize: CfTypeRef;
    fn IOSurfaceCreate(props: CfTypeRef) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(s: *mut c_void) -> usize;
    fn IOSurfaceLookup(id: u32) -> *mut c_void;
    fn IOSurfaceGetID(s: *mut c_void) -> u32;
    fn IOSurfaceGetWidth(s: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(s: *mut c_void) -> usize;
    fn IOSurfaceGetPixelFormat(s: *mut c_void) -> u32;
    fn IOSurfaceGetPlaneCount(s: *mut c_void) -> usize;
    fn IOSurfaceGetWidthOfPlane(s: *mut c_void, plane: usize) -> usize;
    fn IOSurfaceGetHeightOfPlane(s: *mut c_void, plane: usize) -> usize;
    fn IOSurfaceGetBytesPerElementOfPlane(s: *mut c_void, plane: usize) -> usize;
    fn IOSurfaceGetBytesPerElement(s: *mut c_void) -> usize;
    fn IOSurfaceLock(s: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(s: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddressOfPlane(s: *mut c_void, plane: usize) -> *mut c_void;
    fn IOSurfaceGetBytesPerRowOfPlane(s: *mut c_void, plane: usize) -> usize;
    fn IOSurfaceIncrementUseCount(s: *mut c_void);
    fn IOSurfaceDecrementUseCount(s: *mut c_void);
    fn IOSurfaceGetUseCount(s: *mut c_void) -> i32;
    fn IOSurfaceGetAllocSize(s: *mut c_void) -> usize;
    fn IOSurfaceGetBaseAddress(s: *mut c_void) -> *mut c_void;
}

/// kCFNumberSInt64Type.
const CF_SINT64: isize = 4;

/// A CF dictionary of `keys` -> 64-bit numbers / CF objects (`vals`), or null.
///
/// # Safety
/// `keys` are CFStrings; object values are live CF objects.
unsafe fn dict(keys: &[CfTypeRef], vals: &[CfVal]) -> CfTypeRef {
    // SAFETY: per the contract; numbers created here are released after the dictionary
    // (which retains them) is made.
    unsafe {
        let objs: Vec<(CfTypeRef, bool)> = vals
            .iter()
            .map(|v| match *v {
                CfVal::Num(n) => (
                    CFNumberCreate(std::ptr::null(), CF_SINT64, (&n as *const i64).cast()),
                    true,
                ),
                CfVal::Obj(o) => (o, false),
            })
            .collect();
        let d = if objs.iter().any(|(o, _)| o.is_null()) {
            std::ptr::null()
        } else {
            let values: Vec<CfTypeRef> = objs.iter().map(|(o, _)| *o).collect();
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        };
        objs.iter()
            .filter(|(o, made)| *made && !o.is_null())
            .for_each(|(o, _)| CFRelease(*o));
        d
    }
}

#[derive(Clone, Copy)]
enum CfVal {
    Num(i64),
    Obj(CfTypeRef),
}

/// kCFNumberSInt32Type.
const CF_SINT32: isize = 3;
/// 'BGRA': 32-bit pixels, blue in the lowest byte (what `GL_BGRA` +
/// `GL_UNSIGNED_INT_8_8_8_8_REV` and `MTLPixelFormatBGRA8Unorm` mean).
const FOURCC_BGRA: i32 = 0x4247_5241;

/// An owned IOSurface (released on drop; Metal textures made from it keep it alive on
/// their own).
pub struct IoSurface {
    raw: *mut c_void,
    width: u32,
    height: u32,
}

// SAFETY: IOSurfaceRef is a thread-safe CoreFoundation object.
unsafe impl Send for IoSurface {}
// SAFETY: as above; nothing here mutates it.
unsafe impl Sync for IoSurface {}

impl IoSurface {
    /// The surface with global id `id` (`IOSurfaceGetID`) in this process's view, or None.
    /// (A surface made in another process is found only when it was created global; across
    /// processes a mach port is the way: docs/designs/d3d11-planar-video.md.)
    pub fn lookup(id: u32) -> Option<IoSurface> {
        // SAFETY: IOSurfaceLookup returns a retained reference or null.
        let raw = unsafe { IOSurfaceLookup(id) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a live surface we hold a reference to.
        let (w, h) = unsafe { (IOSurfaceGetWidth(raw), IOSurfaceGetHeight(raw)) };
        Some(IoSurface {
            raw,
            width: w.min(u32::MAX as usize) as u32,
            height: h.min(u32::MAX as usize) as u32,
        })
    }

    /// A `width` x `height` (even) biplanar 4:2:0 surface: plane 0 one `bpe`-byte sample
    /// per pixel, plane 1 one 2 x `bpe`-byte pair per 2 x 2 pixels; `fourcc` names it
    /// ('420v' NV12, 'x420' P010 with `bpe` 2). Rows 64-byte aligned.
    pub fn new_biplanar(
        width: u32,
        height: u32,
        fourcc: u32,
        bpe: u32,
    ) -> Result<IoSurface, String> {
        IoSurface::new_biplanar_padded(width, height, 0, fourcc, bpe)
    }

    /// [`IoSurface::new_biplanar`] whose planes report `width` x `height` but whose memory
    /// holds `extra_rows` more luma rows (and half as many chroma rows) after each plane, as
    /// VideoToolbox's frames do (visible size reported, the coded size's rows allocated:
    /// kCVPixelBufferExtendedPixels).
    pub fn new_biplanar_padded(
        width: u32,
        height: u32,
        extra_rows: u32,
        fourcc: u32,
        bpe: u32,
    ) -> Result<IoSurface, String> {
        if width == 0
            || height == 0
            || width > 16384
            || height > 16384
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || !matches!(bpe, 1 | 2)
            || extra_rows > 64
            || !extra_rows.is_multiple_of(2)
        {
            return Err(format!("biplanar IOSurface {width}x{height} ({bpe} bytes)"));
        }
        let row = |w: u32, e: u32| (u64::from(w) * u64::from(e)).next_multiple_of(64) as i64;
        let (r0, r1) = (row(width, bpe), row(width / 2, 2 * bpe));
        let rows = i64::from(height + extra_rows);
        let (s0, s1) = (r0 * rows, r1 * (rows / 2));
        // SAFETY: CF objects made here are released here; keys are the framework's.
        unsafe {
            let pk = [
                kIOSurfacePlaneWidth,
                kIOSurfacePlaneHeight,
                kIOSurfacePlaneBytesPerRow,
                kIOSurfacePlaneBytesPerElement,
                kIOSurfacePlaneOffset,
                kIOSurfacePlaneSize,
            ];
            let p0 = dict(
                &pk,
                &[
                    CfVal::Num(width.into()),
                    CfVal::Num(height.into()),
                    CfVal::Num(r0),
                    CfVal::Num(bpe.into()),
                    CfVal::Num(0),
                    CfVal::Num(s0),
                ],
            );
            let p1 = dict(
                &pk,
                &[
                    CfVal::Num((width / 2).into()),
                    CfVal::Num((height / 2).into()),
                    CfVal::Num(r1),
                    CfVal::Num((2 * bpe).into()),
                    CfVal::Num(s0),
                    CfVal::Num(s1),
                ],
            );
            if p0.is_null() || p1.is_null() {
                [p0, p1]
                    .iter()
                    .filter(|p| !p.is_null())
                    .for_each(|p| CFRelease(*p));
                return Err("plane info".into());
            }
            let planes = [p0, p1];
            let arr = CFArrayCreate(std::ptr::null(), planes.as_ptr(), 2, &kCFTypeArrayCallBacks);
            CFRelease(p0);
            CFRelease(p1);
            if arr.is_null() {
                return Err("CFArrayCreate failed".into());
            }
            let props = dict(
                &[
                    kIOSurfaceWidth,
                    kIOSurfaceHeight,
                    kIOSurfacePixelFormat,
                    kIOSurfaceAllocSize,
                    kIOSurfacePlaneInfo,
                ],
                &[
                    CfVal::Num(width.into()),
                    CfVal::Num(height.into()),
                    CfVal::Num(fourcc.into()),
                    CfVal::Num(s0 + s1),
                    CfVal::Obj(arr),
                ],
            );
            CFRelease(arr);
            if props.is_null() {
                return Err("CFDictionaryCreate failed".into());
            }
            let raw = IOSurfaceCreate(props);
            CFRelease(props);
            if raw.is_null() {
                return Err(format!("IOSurfaceCreate biplanar {width}x{height} failed"));
            }
            Ok(IoSurface { raw, width, height })
        }
    }

    /// Its global id (for [`IoSurface::lookup`]).
    pub fn id(&self) -> u32 {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetID(self.raw) }
    }

    /// Its pixel format (a fourcc).
    pub fn pixel_format(&self) -> u32 {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetPixelFormat(self.raw) }
    }

    /// The number of planes (0 for a single-plane surface).
    pub fn plane_count(&self) -> usize {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetPlaneCount(self.raw) }
    }

    /// Bytes per element and per row of plane `plane` ((0, 0) when it has none).
    pub fn plane_layout(&self, plane: usize) -> (usize, usize) {
        if plane >= self.plane_count() {
            return (0, 0);
        }
        // SAFETY: a live surface; plane index checked.
        unsafe {
            (
                IOSurfaceGetBytesPerElementOfPlane(self.raw, plane),
                IOSurfaceGetBytesPerRowOfPlane(self.raw, plane),
            )
        }
    }

    /// Write plane `plane` on the CPU: `f` gets its memory (rows `bytes per row` apart, the
    /// plane's height of them) while the surface is locked. False when there is no such plane
    /// or the lock failed. For test surfaces and CPU producers (no GPU work may be using it).
    pub fn write_plane(&self, plane: usize, f: impl FnOnce(&mut [u8], usize)) -> bool {
        if plane >= self.plane_count() {
            return false;
        }
        let (_, row) = self.plane_layout(plane);
        let rows = self.plane_size(plane).1 as usize;
        // SAFETY: a live surface; locked for CPU access around the write; the plane's memory
        // is `row * rows` bytes from its base address while locked.
        unsafe {
            if IOSurfaceLock(self.raw, 0, std::ptr::null_mut()) != 0 {
                return false;
            }
            let base = IOSurfaceGetBaseAddressOfPlane(self.raw, plane).cast::<u8>();
            if !base.is_null() {
                f(std::slice::from_raw_parts_mut(base, row * rows), row);
            }
            IOSurfaceUnlock(self.raw, 0, std::ptr::null_mut());
            !base.is_null()
        }
    }

    /// The size of plane `plane` (0 x 0 when it has none).
    pub fn plane_size(&self, plane: usize) -> (u32, u32) {
        if plane >= self.plane_count() {
            return (0, 0);
        }
        // SAFETY: a live surface; plane index checked.
        let (w, h) = unsafe {
            (
                IOSurfaceGetWidthOfPlane(self.raw, plane),
                IOSurfaceGetHeightOfPlane(self.raw, plane),
            )
        };
        (
            w.min(u32::MAX as usize) as u32,
            h.min(u32::MAX as usize) as u32,
        )
    }

    /// A `width` x `height` BGRA surface (4 bytes per pixel), or an error.
    pub fn new_bgra(width: u32, height: u32) -> Result<IoSurface, String> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return Err(format!("IOSurface size {width}x{height}"));
        }
        let vals = [width as i32, height as i32, 4, FOURCC_BGRA];
        // SAFETY: CF objects are created and released here; the key constants are the
        // framework's own CFStrings; every pointer passed is valid for the call.
        unsafe {
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
            ];
            let nums = vals
                .map(|v| CFNumberCreate(std::ptr::null(), CF_SINT32, (&v as *const i32).cast()));
            if nums.iter().any(|n| n.is_null()) {
                nums.iter()
                    .filter(|n| !n.is_null())
                    .for_each(|n| CFRelease(*n));
                return Err("CFNumberCreate failed".into());
            }
            let dict = CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                nums.as_ptr(),
                keys.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            nums.iter().for_each(|n| CFRelease(*n));
            if dict.is_null() {
                return Err("CFDictionaryCreate failed".into());
            }
            let raw = IOSurfaceCreate(dict);
            CFRelease(dict);
            if raw.is_null() {
                return Err(format!("IOSurfaceCreate {width}x{height} failed"));
            }
            Ok(IoSurface { raw, width, height })
        }
    }

    /// The IOSurfaceRef (for `CGLTexImageIOSurface2D`).
    pub fn raw(&self) -> *mut c_void {
        self.raw
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn bytes_per_row(&self) -> usize {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetBytesPerRow(self.raw) }
    }
}

impl Drop for IoSurface {
    fn drop(&mut self) {
        // SAFETY: we own one reference.
        unsafe { CFRelease(self.raw) };
    }
}

impl IoSurface {
    /// The bytes it allocated (`IOSurfaceGetAllocSize`): every plane's rows, padding
    /// included, lie inside `0..alloc_size()` from its base.
    pub fn alloc_size(&self) -> usize {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetAllocSize(self.raw) }
    }

    /// Where plane `plane` starts, in bytes from the surface's base (None: no such plane).
    pub fn plane_offset(&self, plane: usize) -> Option<usize> {
        if plane >= self.plane_count() {
            return None;
        }
        // SAFETY: a live surface; addresses only compared, not dereferenced.
        let (base, p) = unsafe {
            (
                IOSurfaceGetBaseAddress(self.raw) as usize,
                IOSurfaceGetBaseAddressOfPlane(self.raw, plane) as usize,
            )
        };
        // A surface without a CPU mapping reports null addresses: every offset would read
        // 0 and a later plane would be measured from the start. Unknown, then.
        if base == 0 || p == 0 {
            return None;
        }
        p.checked_sub(base).filter(|&o| o < self.alloc_size())
    }

    /// Whether a `width` x `height` texture of `bpe`-byte elements over this single-plane
    /// surface stays inside its memory: its elements are `bpe` bytes, its reported size is at
    /// least the texture's, and the rows fit its bytes per row and allocation ([`plane_fits`]).
    /// A planar surface: false (its planes are checked with [`IoSurface::plane_fits`]).
    pub fn texture_fits(&self, width: u32, height: u32, bpe: usize) -> bool {
        if self.plane_count() != 0 {
            return false;
        }
        // SAFETY: a live surface.
        let (sw, sh, elem) = unsafe {
            (
                IOSurfaceGetWidth(self.raw),
                IOSurfaceGetHeight(self.raw),
                IOSurfaceGetBytesPerElement(self.raw),
            )
        };
        elem == bpe
            && width as usize <= sw
            && height as usize <= sh
            && plane_fits(
                0,
                self.bytes_per_row(),
                bpe,
                (width, height),
                self.alloc_size(),
            )
    }

    /// Whether a `width` x `height` texture of `bpe`-byte elements over plane `plane` stays
    /// inside the surface's memory: the plane's elements are `bpe` bytes, a row of `width`
    /// of them fits the plane's bytes per row, and `height` rows from the plane's start end
    /// within the allocation and before the next plane starts ([`plane_fits`]: a plane's
    /// texture never aliases another plane's memory). The plane's reported size is not the
    /// bound:
    /// a decoder's frame reports its visible size over rows allocated for the coded size,
    /// and Metal does not check a texture made over a plane against anything (the texture
    /// reads `height` rows of the plane's stride from its base), so this check is what keeps
    /// it inside the allocation.
    pub fn plane_fits(&self, plane: usize, width: u32, height: u32, bpe: usize) -> bool {
        let Some(offset) = self.plane_offset(plane) else {
            return false;
        };
        let (elem, row) = self.plane_layout(plane);
        // the end: the next plane's start, else the allocation's end
        let end = (0..self.plane_count())
            .filter_map(|p| self.plane_offset(p))
            .filter(|&o| o > offset)
            .min()
            .unwrap_or(usize::MAX)
            .min(self.alloc_size());
        elem == bpe && plane_fits(offset, row, bpe, (width, height), end)
    }

    /// Takes one use (`IOSurfaceIncrementUseCount`) that something else gives back: the
    /// side that hands a surface out for a zero-copy import takes it, the import adopts it
    /// ([`SurfaceUse::adopt`]).
    pub fn take_use(&self) {
        // SAFETY: a live surface.
        unsafe { IOSurfaceIncrementUseCount(self.raw) };
    }

    /// Its use count (`IOSurfaceGetUseCount`): how many users said it is in use. Pools
    /// such as CVPixelBufferPool do not hand out a surface while it is nonzero.
    pub fn use_count(&self) -> i32 {
        // SAFETY: a live surface.
        unsafe { IOSurfaceGetUseCount(self.raw) }
    }
}

/// Whether `height` rows of `width` elements of `bpe` bytes, `row` bytes apart from byte
/// `offset`, lie inside an allocation of `alloc` bytes (checked arithmetic: an overflow is a
/// misfit). Empty sizes do not fit.
pub fn plane_fits(
    offset: usize,
    row: usize,
    bpe: usize,
    (width, height): (u32, u32),
    alloc: usize,
) -> bool {
    if width == 0 || height == 0 || bpe == 0 {
        return false;
    }
    let used = (width as usize).checked_mul(bpe);
    let end = row
        .checked_mul(height as usize)
        .and_then(|n| n.checked_add(offset));
    matches!((used, end), (Some(u), Some(e)) if u <= row && e <= alloc)
}

/// One use of a surface (`IOSurfaceIncrementUseCount`), given back when dropped: held
/// while GPU work may read the surface, so its producer (a decoder's pool) does not reuse
/// it under that work.
pub struct SurfaceUse(IoSurface);

impl SurfaceUse {
    pub fn new(surface: IoSurface) -> SurfaceUse {
        // SAFETY: a live surface we hold a reference to.
        unsafe { IOSurfaceIncrementUseCount(surface.raw) };
        SurfaceUse(surface)
    }

    /// Takes over one use the caller already took (`IOSurfaceIncrementUseCount`, e.g. a
    /// decoder's unix side handing the surface out): no increment here; dropping it gives
    /// that use back.
    pub fn adopt(surface: IoSurface) -> SurfaceUse {
        SurfaceUse(surface)
    }

    pub fn surface(&self) -> &IoSurface {
        &self.0
    }
}

impl Drop for SurfaceUse {
    fn drop(&mut self) {
        // SAFETY: the use taken in `new`, given back once.
        unsafe { IOSurfaceDecrementUseCount(self.0.raw) };
    }
}

impl Device {
    /// A `size` 2D texture of `format` over plane `plane` of `surface` (shared storage;
    /// Metal retains the surface): one plane of a biplanar video surface (`R8Unorm` /
    /// `Rg8Unorm`, `R16Unorm` / `Rg16Unorm`). `size` may be smaller than the plane (a
    /// decoder's surfaces are aligned, e.g. 1088 rows for a 1080-row frame).
    pub fn new_texture_iosurface_plane(
        &self,
        surface: &IoSurface,
        plane: usize,
        format: PixelFormat,
        size: (u32, u32),
        usage: TextureUsage,
    ) -> Result<Texture, String> {
        let (w, h) = size;
        // bounded by the surface's memory, not the plane's reported size (`plane_fits`)
        if !surface.plane_fits(plane, w, h, format.bytes_per_pixel()) {
            let (pw, ph) = surface.plane_size(plane);
            return Err(format!(
                "{w}x{h} texture over IOSurface plane {plane} ({pw}x{ph}, {} bytes allocated)",
                surface.alloc_size()
            ));
        }
        let _pool = crate::Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, crate::Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, crate::Sel, usize));
        let new_tex = msg!(unsafe extern "C" fn(Id, crate::Sel, Id, *mut c_void, usize) -> Id);
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        // SAFETY: as new_texture_iosurface; `plane` exists (checked).
        let t = unsafe {
            let desc = get(class!("MTLTextureDescriptor"), sel!("new"));
            set(desc, sel!("setTextureType:"), TextureType::D2 as usize);
            set(desc, sel!("setPixelFormat:"), format as usize);
            set(desc, sel!("setWidth:"), w as usize);
            set(desc, sel!("setHeight:"), h as usize);
            set(desc, sel!("setUsage:"), usage.0);
            set(desc, sel!("setStorageMode:"), StorageMode::Shared as usize);
            let t = new_tex(
                self.raw(),
                sel!("newTextureWithDescriptor:iosurface:plane:"),
                desc,
                surface.raw,
                plane,
            );
            crate::release(desc);
            t
        };
        if t.is_null() {
            return Err(format!(
                "newTexture over IOSurface plane {plane} ({w}x{h}) failed"
            ));
        }
        Ok(Texture::from_raw(
            t,
            format,
            TextureType::D2,
            (w, h),
            usage,
            StorageMode::Shared,
        ))
    }

    /// A BGRA8 2D texture over `surface`'s memory (shared storage: what OpenGL draws into
    /// it, Metal reads).
    pub fn new_texture_iosurface(
        &self,
        surface: &IoSurface,
        usage: TextureUsage,
    ) -> Result<Texture, String> {
        let _pool = crate::Pool::new();
        let get = msg!(unsafe extern "C" fn(Id, crate::Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, crate::Sel, usize));
        let new_tex = msg!(unsafe extern "C" fn(Id, crate::Sel, Id, *mut c_void, usize) -> Id);
        let (w, h) = (surface.width, surface.height);
        // its memory holds the texture (Metal checks nothing: a 1920-wide texture over
        // 2560-byte rows reaches past the surface; ddraw, 2026-10-19)
        if !surface.texture_fits(w, h, 4) {
            return Err(format!(
                "{w}x{h} BGRA texture over IOSurface (row {} bytes, {} planes): \
                 not inside its memory",
                surface.bytes_per_row(),
                surface.plane_count()
            ));
        }
        // a Metal object creation reaching the driver (validation failures above are not)
        vmmate_bstats::unix::add(vmmate_bstats::col::IOKIT, 1);
        // SAFETY: `new` returns a +1 descriptor released below; setters take validated
        // NSUInteger values; newTextureWithDescriptor:iosurface:plane: returns +1 or nil
        // and retains the surface itself.
        let t = unsafe {
            let desc = get(class!("MTLTextureDescriptor"), sel!("new"));
            set(desc, sel!("setTextureType:"), TextureType::D2 as usize);
            set(
                desc,
                sel!("setPixelFormat:"),
                PixelFormat::Bgra8Unorm as usize,
            );
            set(desc, sel!("setWidth:"), w as usize);
            set(desc, sel!("setHeight:"), h as usize);
            set(desc, sel!("setUsage:"), usage.0);
            set(desc, sel!("setStorageMode:"), StorageMode::Shared as usize);
            let t = new_tex(
                self.raw(),
                sel!("newTextureWithDescriptor:iosurface:plane:"),
                desc,
                surface.raw,
                0,
            );
            crate::release(desc);
            t
        };
        if t.is_null() {
            return Err(format!("newTexture over IOSurface {w}x{h} failed"));
        }
        Ok(Texture::from_raw(
            t,
            PixelFormat::Bgra8Unorm,
            TextureType::D2,
            (w, h),
            usage,
            StorageMode::Shared,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The reported failure (2026-10-19): a 1920 x 1080 BGRA texture over a 640 x 480
    /// surface (2560-byte rows). Without the bound Metal's validation aborts (and without
    /// validation the texture reaches past the surface); with it the constructor refuses. The
    /// surface record is made to claim the larger size, as a caller's stale size would.
    #[test]
    fn bgra_textures_past_the_surface_memory_are_refused() {
        vmmate_gpulock::gpu_test_guard!();
        let Some(dev) = Device::system_default() else {
            return;
        };
        let s = IoSurface::new_bgra(640, 480).expect("surface");
        assert!(s.texture_fits(640, 480, 4));
        assert!(!s.texture_fits(1920, 1080, 4));
        assert!(!s.texture_fits(641, 480, 4));
        assert!(!s.texture_fits(640, 481, 4));
        assert!(!s.texture_fits(640, 480, 12), "12-byte texels");
        assert!(!s.texture_fits(0, 480, 4));
        let mut stale = IoSurface::lookup(s.id()).expect("lookup");
        (stale.width, stale.height) = (1920, 1080);
        let Err(e) = dev.new_texture_iosurface(&stale, TextureUsage::SHADER_READ) else {
            panic!("a texture past the surface's rows");
        };
        assert!(e.contains("not inside its memory"), "{e}");
        assert!(
            dev.new_texture_iosurface(&s, TextureUsage::SHADER_READ)
                .is_ok()
        );
        // a planar surface is not a BGRA one; a single-plane one has no planes
        let p = IoSurface::new_biplanar(64, 32, u32::from_be_bytes(*b"420v"), 1).expect("surface");
        assert!(!p.texture_fits(64, 32, 1));
        assert!(
            dev.new_texture_iosurface(&p, TextureUsage::SHADER_READ)
                .is_err()
        );
        assert_eq!(s.plane_offset(0), None);
        assert!(
            dev.new_texture_iosurface_plane(
                &s,
                0,
                PixelFormat::Bgra8Unorm,
                (640, 480),
                TextureUsage::SHADER_READ
            )
            .is_err(),
            "a single-plane surface has no planes"
        );
    }

    /// The memory bound of a texture over a plane (no GPU): exact fits, rows or elements
    /// past the allocation or the stride, empty sizes, and every multiplication and
    /// addition that would overflow.
    #[test]
    fn plane_fits_bounds_and_overflow() {
        // 64 rows of 64 bytes from 0 in 4096 bytes: fits exactly; one more row does not
        assert!(plane_fits(0, 64, 1, (64, 64), 4096));
        assert!(!plane_fits(0, 64, 1, (64, 65), 4096));
        // from an offset
        assert!(plane_fits(4096, 64, 2, (32, 32), 6144));
        assert!(!plane_fits(4096, 64, 2, (32, 33), 6144));
        // a row of elements wider than the stride
        assert!(!plane_fits(0, 64, 1, (65, 1), 4096));
        assert!(!plane_fits(0, 64, 2, (33, 1), 4096));
        // empty
        assert!(!plane_fits(0, 64, 1, (0, 1), 4096));
        assert!(!plane_fits(0, 64, 1, (1, 0), 4096));
        assert!(!plane_fits(0, 64, 0, (1, 1), 4096));
        // overflow: stride x rows, offset + that, elements x size
        assert!(!plane_fits(0, usize::MAX, 1, (1, 2), usize::MAX));
        assert!(!plane_fits(usize::MAX, 1, 1, (1, 1), usize::MAX));
        assert!(!plane_fits(2, usize::MAX / 2, 1, (1, 2), usize::MAX));
        assert!(
            plane_fits(1, usize::MAX / 2, 1, (1, 2), usize::MAX),
            "exactly the end"
        );
        assert!(!plane_fits(
            0,
            usize::MAX,
            usize::MAX,
            (u32::MAX, 1),
            usize::MAX
        ));
        assert!(plane_fits(0, usize::MAX, 1, (u32::MAX, 1), usize::MAX));
    }

    /// Textures over a decoder-like surface (planes report 64x56, memory holds 64 rows):
    /// the coded size (64x64) is made; one past the memory is refused before Metal sees
    /// it (Metal itself does not check: `padded_surface_aligned_texture_experiment`).
    #[test]
    fn plane_textures_are_bounded_by_the_surface_memory() {
        vmmate_gpulock::gpu_test_guard!();
        let Some(dev) = Device::system_default() else {
            return;
        };
        let s = IoSurface::new_biplanar_padded(64, 56, 8, u32::from_be_bytes(*b"420v"), 1)
            .expect("surface");
        let r = TextureUsage::SHADER_READ;
        assert!(s.plane_fits(0, 64, 64, 1));
        assert!(s.plane_fits(1, 32, 32, 2));
        assert!(!s.plane_fits(1, 32, 33, 2), "chroma past the allocation");
        assert!(!s.plane_fits(0, 64, 64, 2), "element size");
        assert!(!s.plane_fits(2, 1, 1, 1), "no such plane");
        assert!(
            !s.plane_fits(0, 64, 65, 1),
            "luma into the chroma plane's memory"
        );
        // unpadded: the luma plane ends where chroma starts, inside the allocation, so the
        // bound is the next plane, not only the allocation
        let tight =
            IoSurface::new_biplanar(64, 56, u32::from_be_bytes(*b"420v"), 1).expect("surface");
        assert!(tight.plane_offset(0).unwrap() + 64 * 64 <= tight.alloc_size());
        assert!(
            !tight.plane_fits(0, 64, 64, 1),
            "would alias the chroma plane"
        );
        assert!(tight.plane_fits(0, 64, 56, 1));
        assert!(
            dev.new_texture_iosurface_plane(&s, 0, PixelFormat::R8Unorm, (64, 64), r)
                .is_ok()
        );
        assert!(
            dev.new_texture_iosurface_plane(&s, 1, PixelFormat::Rg8Unorm, (32, 32), r)
                .is_ok()
        );
        assert!(
            dev.new_texture_iosurface_plane(&s, 1, PixelFormat::Rg8Unorm, (32, 33), r)
                .is_err()
        );
        assert!(
            dev.new_texture_iosurface_plane(&s, 0, PixelFormat::R8Unorm, (64, 200), r)
                .is_err()
        );
        assert!(
            dev.new_texture_iosurface_plane(&s, 0, PixelFormat::R8Unorm, (65, 8), r)
                .is_err()
        );
        assert!(
            dev.new_texture_iosurface_plane(&s, 0, PixelFormat::R8Unorm, (64, u32::MAX), r)
                .is_err()
        );
    }

    /// GPU test (IOSurface client and Metal): run under the gpu-tests lock.
    #[test]
    fn biplanar_iosurface_planes_become_textures() {
        vmmate_gpulock::gpu_test_guard!();
        let Some(dev) = Device::system_default() else {
            return;
        };
        let s = IoSurface::new_biplanar(64, 32, u32::from_be_bytes(*b"420v"), 1).expect("surface");
        assert_eq!(
            (s.plane_count(), s.plane_size(0), s.plane_size(1)),
            (2, (64, 32), (32, 16))
        );
        let found = IoSurface::lookup(s.id()).expect("lookup");
        assert_eq!(found.pixel_format(), u32::from_be_bytes(*b"420v"));
        let y = dev
            .new_texture_iosurface_plane(
                &found,
                0,
                PixelFormat::R8Unorm,
                (64, 32),
                TextureUsage::SHADER_READ,
            )
            .expect("luma");
        let uv = dev
            .new_texture_iosurface_plane(
                &found,
                1,
                PixelFormat::Rg8Unorm,
                (32, 16),
                TextureUsage::SHADER_READ,
            )
            .expect("chroma");
        assert_eq!(
            ((y.width(), y.height()), (uv.width(), uv.height())),
            ((64, 32), (32, 16))
        );
        // smaller than the plane (an aligned decoder surface), never larger
        assert!(
            dev.new_texture_iosurface_plane(
                &found,
                0,
                PixelFormat::R8Unorm,
                (64, 30),
                TextureUsage::SHADER_READ
            )
            .is_ok()
        );
        assert!(
            dev.new_texture_iosurface_plane(
                &found,
                0,
                PixelFormat::R8Unorm,
                (66, 32),
                TextureUsage::SHADER_READ
            )
            .is_err()
        );
        assert!(
            dev.new_texture_iosurface_plane(
                &found,
                2,
                PixelFormat::R8Unorm,
                (1, 1),
                TextureUsage::SHADER_READ
            )
            .is_err()
        );
    }

    #[test]
    fn bgra_iosurface_becomes_a_bgra8_texture() {
        vmmate_gpulock::gpu_test_guard!();
        let Some(dev) = Device::system_default() else {
            return;
        };
        let s = IoSurface::new_bgra(8, 4).expect("surface");
        assert!(s.bytes_per_row() >= 32);
        let t = dev
            .new_texture_iosurface(&s, TextureUsage::SHADER_READ)
            .expect("texture");
        assert_eq!((t.width(), t.height()), (8, 4));
        assert_eq!(t.format(), PixelFormat::Bgra8Unorm);
    }

    /// Experiment (media M3): a VideoToolbox-like surface reports its visible size
    /// (64x56) but holds 8 more rows. (1) Does Metal make a 64x64 texture over plane 0
    /// with `newTextureWithDescriptor:iosurface:plane:`? (2) Does a linear texture over a
    /// no-copy buffer of the surface's memory read the padding rows?
    #[test]
    fn padded_surface_aligned_texture_experiment() {
        vmmate_gpulock::gpu_test_guard!();
        let Some(dev) = Device::system_default() else {
            return;
        };
        let s = IoSurface::new_biplanar_padded(64, 56, 8, u32::from_be_bytes(*b"420v"), 1)
            .expect("surface");
        assert_eq!(s.plane_size(0), (64, 56));
        // (1) the plane path with a larger descriptor (no GPU work on it)
        let get = msg!(unsafe extern "C" fn(Id, crate::Sel) -> Id);
        let set = msg!(unsafe extern "C" fn(Id, crate::Sel, usize));
        let new_tex = msg!(unsafe extern "C" fn(Id, crate::Sel, Id, *mut c_void, usize) -> Id);
        // SAFETY: as new_texture_iosurface_plane, with the descriptor larger than the plane.
        let t = unsafe {
            let desc = get(class!("MTLTextureDescriptor"), sel!("new"));
            set(desc, sel!("setTextureType:"), TextureType::D2 as usize);
            set(desc, sel!("setPixelFormat:"), PixelFormat::R8Unorm as usize);
            set(desc, sel!("setWidth:"), 64);
            set(desc, sel!("setHeight:"), 64);
            set(desc, sel!("setUsage:"), TextureUsage::SHADER_READ.0);
            set(desc, sel!("setStorageMode:"), StorageMode::Shared as usize);
            let t = new_tex(
                dev.raw(),
                sel!("newTextureWithDescriptor:iosurface:plane:"),
                desc,
                s.raw,
                0,
            );
            crate::release(desc);
            t
        };
        eprintln!(
            "experiment: 64x64 texture over a 64x56 plane via iosurface:plane: -> {}",
            if t.is_null() { "nil" } else { "made" }
        );
        // what an import would check instead of the plane size: the rows inside the
        // allocation
        let (_, row) = s.plane_layout(0);
        assert!(s.plane_offset(0).unwrap() + row * 64 <= s.alloc_size());
        assert!(s.plane_offset(1).unwrap() + s.plane_layout(1).1 * 32 <= s.alloc_size());
        assert!(s.plane_offset(0).unwrap() + row * 65 > s.plane_offset(1).unwrap());
        let plane_tex = (!t.is_null()).then(|| {
            Texture::from_raw(
                t,
                PixelFormat::R8Unorm,
                TextureType::D2,
                (64, 64),
                TextureUsage::SHADER_READ,
                StorageMode::Shared,
            )
        });
        // (2) a no-copy buffer over the surface's memory, a linear texture per plane
        // SAFETY: a live surface; base and size read while it lives.
        let (base, alloc) = (unsafe { IOSurfaceGetBaseAddress(s.raw) }, s.alloc_size());
        let page = 16384usize;
        eprintln!(
            "experiment: base {base:p} page-aligned {} alloc {alloc} ({} pages)",
            (base as usize).is_multiple_of(page),
            alloc.div_ceil(page)
        );
        assert!(
            (base as usize).is_multiple_of(page),
            "newBufferWithBytesNoCopy needs a page-aligned base"
        );
        // pattern: luma byte = row index, padding rows included (rows 56..64)
        // SAFETY: locked for the CPU write; 64 rows of `row` bytes are within the allocation.
        unsafe {
            IOSurfaceLock(s.raw, 0, std::ptr::null_mut());
            let p = IOSurfaceGetBaseAddressOfPlane(s.raw, 0).cast::<u8>();
            for y in 0..64 {
                std::ptr::write_bytes(p.add(y * row), y as u8, 64);
            }
            IOSurfaceUnlock(s.raw, 0, std::ptr::null_mut());
        }
        // SAFETY: the surface's mapping, page-aligned (checked) and page-rounded (the
        // allocation's pages); the surface outlives the buffer and the GPU work below.
        let buf = unsafe { dev.new_buffer_no_copy(base.cast(), alloc.div_ceil(page) * page) };
        let Ok(buf) = buf else {
            eprintln!("experiment: newBufferWithBytesNoCopy over the surface failed");
            return;
        };
        let align = msg!(unsafe extern "C" fn(Id, crate::Sel, usize) -> usize);
        // SAFETY: plain query.
        let a = unsafe {
            align(
                dev.raw(),
                sel!("minimumLinearTextureAlignmentForPixelFormat:"),
                PixelFormat::R8Unorm as usize,
            )
        };
        eprintln!("experiment: linear alignment {a}, luma row {row}");
        let new_lin = msg!(unsafe extern "C" fn(Id, crate::Sel, Id, usize, usize) -> Id);
        // SAFETY: a descriptor as above; the texture's 64 rows of `row` bytes from offset 0
        // lie inside the allocation (luma then chroma).
        let lt = unsafe {
            let desc = get(class!("MTLTextureDescriptor"), sel!("new"));
            set(desc, sel!("setTextureType:"), TextureType::D2 as usize);
            set(desc, sel!("setPixelFormat:"), PixelFormat::R8Unorm as usize);
            set(desc, sel!("setWidth:"), 64);
            set(desc, sel!("setHeight:"), 64);
            set(desc, sel!("setUsage:"), TextureUsage::SHADER_READ.0);
            set(desc, sel!("setStorageMode:"), StorageMode::Shared as usize);
            let t = new_lin(
                buf.raw(),
                sel!("newTextureWithDescriptor:offset:bytesPerRow:"),
                desc,
                0,
                row,
            );
            crate::release(desc);
            t
        };
        assert!(!lt.is_null(), "linear texture over the surface's buffer");
        let lt = Texture::from_raw(
            lt,
            PixelFormat::R8Unorm,
            TextureType::D2,
            (64, 64),
            TextureUsage::SHADER_READ,
            StorageMode::Shared,
        );
        let back = dev.new_buffer(64 * 8).unwrap();
        let queue = dev.new_queue().unwrap();
        let mut cb = queue.command_buffer();
        cb.blit()
            .copy_box_to_buffer(&lt, 0, 0, ((0, 56, 0), (64, 8, 1)), &back, 0, (64, 0))
            .unwrap();
        cb.commit();
        cb.wait().unwrap();
        let mut v = vec![0u8; 64 * 8];
        back.read(0, &mut v).unwrap();
        let rows: Vec<u8> = (0..8).map(|r| v[r * 64]).collect();
        eprintln!("experiment: padding rows read through the buffer texture: {rows:?}");
        assert_eq!(rows, (56..64).collect::<Vec<u8>>());
        if let Some(pt) = plane_tex {
            let back2 = dev.new_buffer(64 * 8).unwrap();
            let mut cb = queue.command_buffer();
            cb.blit()
                .copy_box_to_buffer(&pt, 0, 0, ((0, 56, 0), (64, 8, 1)), &back2, 0, (64, 0))
                .unwrap();
            cb.commit();
            cb.wait().unwrap();
            back2.read(0, &mut v).unwrap();
            let rows: Vec<u8> = (0..8).map(|r| v[r * 64]).collect();
            eprintln!("experiment: padding rows read through the plane texture: {rows:?}");
            assert_eq!(rows, (56..64).collect::<Vec<u8>>());
        }
    }
}
