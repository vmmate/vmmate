//! Still images through Apple ImageIO (docs/designs/wic-rust.md §6): the native
//! side of the WIC module's hardware JPEG (and HEIF) path, reached through the media gate
//! (`abi::IMAGE_*`, stateless: no handle).
//!
//! - Large baseline JPEGs decode on the media engine's JPEG block (AppleJPEG): ImageIO takes the
//!   hardware path from about 1.2 MP on M2 (measured: 4000x3000 in ~25 ms wall / ~13 ms CPU
//!   against ~57 ms for zune-jpeg with NEON). Smaller files decode in ImageIO's software path,
//!   which the WIC module does not ask for on native faces (pure Rust there; no fixed ImageIO cost).
//! - Pixels are the decoded samples as stored: vImage (`vImageBuffer_InitWithCGImage`,
//!   kvImageNoAllocate) writes the image ImageIO makes straight into the caller's rows in the
//!   image's own colour space, so nothing is colour-matched (bit-exact with
//!   `CGDataProviderCopyData`, Display P3 files included) and ImageIO allocates no decode buffer
//!   of its own; frame 0, EXIF orientation not applied (only thumbnails apply it, with
//!   kCGImageSourceCreateThumbnailWithTransform); RGB swapped into WIC's BGR in place.
//! - Hostile input: the caller has parsed the header itself; ImageIO's type, frame status and
//!   dimensions must agree with it, and ImageIO's own 32-bit buffer (width x height x 4) is capped
//!   before anything is decoded. Every failure is a status (the caller falls back to its decoder).
//! - The first hardware decode in a process opens the JPEG driver session (40-70 ms more on M2);
//!   `IMAGE_WHEN_WARM` callers get E_NO_FRAME until a background warm-up (a flat 1280x960 JPEG
//!   built here, at utility QoS) has paid it.
//! - Hardware presence is detected at run time (M1..M6 and later): IOKit's AppleJPEGDriver and
//!   VideoToolbox's HEVC decoder, never by chip name.

use crate::abi::{self, ImageCaps, ImageDecode, ImageInfo};
use std::ffi::c_void;
use std::io::Write as _;
use std::ptr::null;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

type CfRef = *const c_void;

/// ImageIO's decode buffer (32 bits per pixel) is refused above this (and so is a source file).
pub const MAX_BYTES: u64 = 1 << 30;
/// Pixels from which ImageIO's JPEG decoder takes the hardware path on M2 (measured: 1024x768 is
/// software, wall = CPU; 1280x960 is hardware). A decode this large also warms the session.
pub const HW_MIN_PIXELS: u64 = 1_200_000;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanFalse: CfRef;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFDataCreate(a: CfRef, b: *const u8, len: isize) -> CfRef;
    fn CFDictionaryCreate(
        a: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        n: isize,
        kcb: *const c_void,
        vcb: *const c_void,
    ) -> CfRef;
    fn CFDictionaryGetValue(d: CfRef, k: CfRef) -> CfRef;
    fn CFGetTypeID(cf: CfRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(n: CfRef, ty: isize, out: *mut c_void) -> u8;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(b: CfRef) -> u8;
    fn CFEqual(a: CfRef, b: CfRef) -> u8;
    fn CFStringCreateWithCString(a: CfRef, s: *const std::ffi::c_char, enc: u32) -> CfRef;
    fn CFRelease(cf: CfRef);
}

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageSourceShouldCache: CfRef;
    static kCGImageSourceTypeIdentifierHint: CfRef;
    static kCGImagePropertyPixelWidth: CfRef;
    static kCGImagePropertyPixelHeight: CfRef;
    static kCGImagePropertyDepth: CfRef;
    static kCGImagePropertyHasAlpha: CfRef;
    static kCGImagePropertyColorModel: CfRef;
    static kCGImagePropertyColorModelGray: CfRef;
    fn CGImageSourceCreateWithData(d: CfRef, opts: CfRef) -> CfRef;
    fn CGImageSourceGetType(s: CfRef) -> CfRef;
    fn CGImageSourceGetCount(s: CfRef) -> usize;
    fn CGImageSourceGetStatusAtIndex(s: CfRef, i: usize) -> i32;
    fn CGImageSourceGetPrimaryImageIndex(s: CfRef) -> usize;
    fn CGImageSourceCopyPropertiesAtIndex(s: CfRef, i: usize, opts: CfRef) -> CfRef;
    fn CGImageSourceCreateImageAtIndex(s: CfRef, i: usize, opts: CfRef) -> CfRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGImageGetWidth(i: CfRef) -> usize;
    fn CGImageGetHeight(i: CfRef) -> usize;
    fn CGImageGetBitsPerComponent(i: CfRef) -> usize;
    fn CGImageGetColorSpace(i: CfRef) -> CfRef;
    fn CGColorSpaceGetModel(cs: CfRef) -> i32;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const std::ffi::c_char) -> CfRef;
    fn IOServiceGetMatchingService(port: u32, matching: CfRef) -> u32;
    fn IOObjectRelease(o: u32) -> i32;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
}

#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(p: *mut c_void);
}

unsafe extern "C" {
    fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
    // in a dylib, Darwin runs it at exit or when this image is unloaded, whichever comes first
    fn atexit(cb: extern "C" fn()) -> i32;
}

const K_CF_NUMBER_SINT64: isize = 4;
const K_CF_STRING_UTF8: u32 = 0x0800_0100;
const K_CG_IMAGE_STATUS_COMPLETE: i32 = 0;
const CG_MODEL_MONOCHROME: i32 = 0;
const CG_MODEL_RGB: i32 = 1;
const QOS_CLASS_UTILITY: u32 = 0x11;

/// A CoreFoundation object released on drop (null: none).
struct Cf(CfRef);

impl Drop for Cf {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: an object this guard owns one reference of
            unsafe { CFRelease(self.0) };
        }
    }
}

/// An autorelease pool around one call (ImageIO autoreleases internally; Wine's threads and the
/// warm-up thread have no pool of their own).
struct Pool(*mut c_void);

impl Pool {
    fn new() -> Pool {
        // SAFETY: plain runtime call
        Pool(unsafe { objc_autoreleasePoolPush() })
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: the token Push returned on this thread, popped once
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

fn cfstr(s: &std::ffi::CStr) -> Cf {
    // SAFETY: a NUL-terminated UTF-8 string
    Cf(unsafe { CFStringCreateWithCString(null(), s.as_ptr(), K_CF_STRING_UTF8) })
}

fn type_id(kind: u32) -> Option<&'static std::ffi::CStr> {
    match kind {
        abi::IMAGE_JPEG => Some(c"public.jpeg"),
        abi::IMAGE_HEIF => Some(c"public.heic"),
        _ => None,
    }
}

fn hw_flags() -> u32 {
    static F: OnceLock<u32> = OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0;
        // SAFETY: IOKit lookups; IOServiceGetMatchingService consumes the matching dictionary
        unsafe {
            let m = IOServiceMatching(c"AppleJPEGDriver".as_ptr());
            if !m.is_null() {
                let s = IOServiceGetMatchingService(0, m);
                if s != 0 {
                    f |= abi::IMAGE_HW_JPEG;
                    IOObjectRelease(s);
                }
            }
            // 'hvc1'
            if VTIsHardwareDecodeSupported(u32::from_be_bytes(*b"hvc1")) != 0 {
                f |= abi::IMAGE_HW_HEVC;
            }
        }
        f
    })
}

/// VMMATE_WIC_IMAGEIO_TRACE=1 (the WIC module's switch, same process environment): one line per
/// decode with its stages' times on stderr.
fn trace() -> bool {
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var("VMMATE_WIC_IMAGEIO_TRACE").is_ok_and(|v| v == "1"))
}

/// (this thread's, the process's) CPU time in ms, for the trace
fn cpu_ms() -> (f64, f64) {
    unsafe extern "C" {
        fn clock_gettime_nsec_np(clock: u32) -> u64;
    }
    // CLOCK_THREAD_CPUTIME_ID 16, CLOCK_PROCESS_CPUTIME_ID 12
    // SAFETY: plain libSystem calls
    unsafe {
        (
            clock_gettime_nsec_np(16) as f64 / 1e6,
            clock_gettime_nsec_np(12) as f64 / 1e6,
        )
    }
}

/// 0 cold, 1 warming, 2 warm, 3 the warm-up failed (no hardware path in this process).
static WARM: AtomicU8 = AtomicU8::new(0);

fn caps() -> u32 {
    let mut f = hw_flags() | abi::IMAGE_DECODES_HEIF;
    if WARM.load(Ordering::Acquire) == 2 {
        f |= abi::IMAGE_WARM;
    }
    f
}

/// Starts the background warm-up once (returns at once).
fn start_warm() {
    if WARM
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let r = std::thread::Builder::new()
        .name("vmmate-imageio-warm".into())
        .stack_size(512 << 10)
        .spawn(|| {
            // SAFETY: plain call on this thread
            unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
            let jpg = flat_jpeg(1280, 960);
            let (w, h) = (1280u32, 960u32);
            let mut out = Vec::new();
            let ok = out.try_reserve_exact((w * h * 3) as usize).is_ok() && {
                out.resize((w * h * 3) as usize, 0);
                decode_into(
                    abi::IMAGE_JPEG,
                    &jpg,
                    &mut out,
                    (w * 3) as usize,
                    w,
                    h,
                    abi::IMAGE_BGR24,
                )
                .is_ok()
            };
            WARM.store(if ok { 2 } else { 3 }, Ordering::Release);
        });
    match r {
        Ok(h) => {
            *WARM_THREAD
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(h);
            // SAFETY: registering a plain function of this image
            unsafe { atexit(join_warm) };
        }
        Err(_) => WARM.store(0, Ordering::Release),
    }
}

/// The warm-up thread, joined at exit (or when this library is unloaded) so it is never inside
/// ImageIO or the JPEG driver while the process tears them down.
static WARM_THREAD: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> =
    std::sync::Mutex::new(None);

/// Longest wait for the warm-up at exit (it takes ~0.1 s; a stuck driver must not hang the exit).
const WARM_JOIN_MAX: std::time::Duration = std::time::Duration::from_secs(2);

extern "C" fn join_warm() {
    let t = std::time::Instant::now();
    while WARM.load(Ordering::Acquire) == 1 {
        if t.elapsed() > WARM_JOIN_MAX {
            return; // left running: exiting beats hanging
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let h = WARM_THREAD
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(h) = h {
        // the state is final: the thread is returning (it stores it last)
        let _ = h.join();
    }
}

/// A flat mid-grey baseline JPEG (standard luminance Huffman tables; every block: DC difference 0,
/// end of block), `w` x `h`, three components without subsampling: a ~43 KB file that takes
/// ImageIO's hardware path at 1280x960.
#[must_use]
pub fn flat_jpeg(w: u16, h: u16) -> Vec<u8> {
    const DC_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
    const AC_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
    const AC_VAL: [u8; 162] = [
        0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61,
        0x07, 0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52,
        0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25,
        0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45,
        0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64,
        0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
        0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99,
        0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6,
        0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3,
        0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8,
        0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
    ];
    fn seg(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
        out.extend_from_slice(&[0xff, marker]);
        out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        out.extend_from_slice(body);
    }
    let mut out = vec![0xff, 0xd8];
    let mut dqt = vec![0u8];
    dqt.extend_from_slice(&[1; 64]);
    seg(&mut out, 0xdb, &dqt);
    let mut sof = vec![8];
    sof.extend_from_slice(&h.to_be_bytes());
    sof.extend_from_slice(&w.to_be_bytes());
    sof.push(3);
    for c in 1..=3 {
        sof.extend_from_slice(&[c, 0x11, 0]);
    }
    seg(&mut out, 0xc0, &sof);
    let mut dht = vec![0x00];
    dht.extend_from_slice(&DC_BITS);
    dht.extend(0..12u8);
    seg(&mut out, 0xc4, &dht);
    let mut dht = vec![0x10];
    dht.extend_from_slice(&AC_BITS);
    dht.extend_from_slice(&AC_VAL);
    seg(&mut out, 0xc4, &dht);
    seg(&mut out, 0xda, &[3, 1, 0, 2, 0, 3, 0, 0, 0x3f, 0]);
    // 6 bits per block ("00" DC category 0, "1010" EOB): 4 blocks are 3 bytes 0x28 0xa2 0x8a
    let blocks = usize::from(w).div_ceil(8) * usize::from(h).div_ceil(8) * 3;
    for _ in 0..blocks / 4 {
        out.extend_from_slice(&[0x28, 0xa2, 0x8a]);
    }
    let rest = blocks % 4;
    if rest > 0 {
        let bits: u32 = (0..rest).fold(0, |a, _| (a << 6) | 0b00_1010);
        let n = rest * 6;
        let padded = (bits << (n.div_ceil(8) * 8 - n)) | ((1 << (n.div_ceil(8) * 8 - n)) - 1);
        for i in (0..n.div_ceil(8)).rev() {
            out.push((padded >> (i * 8)) as u8); // never 0xff: every byte has a 0 bit
        }
    }
    out.extend_from_slice(&[0xff, 0xd9]);
    out
}

#[derive(Debug, PartialEq, Eq)]
pub enum Fail {
    /// not decodable here (type, layout, size mismatch): the caller's own decoder answers
    Unsupported,
    /// bad arguments
    Args,
}

fn num(d: CfRef, k: CfRef) -> Option<i64> {
    // SAFETY: a live dictionary and key; the value is checked to be a number before reading
    unsafe {
        let v = CFDictionaryGetValue(d, k);
        if v.is_null() || CFGetTypeID(v) != CFNumberGetTypeID() {
            return None;
        }
        let mut n = 0i64;
        (CFNumberGetValue(v, K_CF_NUMBER_SINT64, (&raw mut n).cast()) != 0).then_some(n)
    }
}

fn flag(d: CfRef, k: CfRef) -> bool {
    // SAFETY: as num
    unsafe {
        let v = CFDictionaryGetValue(d, k);
        !v.is_null() && CFGetTypeID(v) == CFBooleanGetTypeID() && CFBooleanGetValue(v) != 0
    }
}

/// An image source over a copy of `src` that ImageIO identifies as `kind`, with its image complete
/// (JPEG: frame 0; HEIF: the primary image, which WIC's HEIF decoder serves as its frame 0), that
/// image's properties and its index. Copied (a few MB: ~0.3 ms against a decode of tens of ms) so nothing
/// ImageIO keeps after the call (a cache, a hardware session finishing late) can reach the
/// caller's memory, which is freed when the WIC frame goes.
fn open(kind: u32, src: &[u8]) -> Result<(Cf, Cf, Cf, usize), Fail> {
    let ty = type_id(kind).ok_or(Fail::Args)?;
    if src.is_empty() || src.len() as u64 > MAX_BYTES {
        return Err(Fail::Args);
    }
    let ty = cfstr(ty);
    if ty.0.is_null() {
        return Err(Fail::Unsupported);
    }
    // SAFETY: CF/ImageIO calls on live objects; CFDataCreate copies src
    unsafe {
        let keys = [kCGImageSourceShouldCache, kCGImageSourceTypeIdentifierHint];
        let vals = [kCFBooleanFalse, ty.0];
        let opts = Cf(CFDictionaryCreate(
            null(),
            keys.as_ptr(),
            vals.as_ptr(),
            2,
            (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
            (&raw const kCFTypeDictionaryValueCallBacks).cast(),
        ));
        let data = Cf(CFDataCreate(null(), src.as_ptr(), src.len() as isize));
        if opts.0.is_null() || data.0.is_null() {
            return Err(Fail::Unsupported);
        }
        let s = Cf(CGImageSourceCreateWithData(data.0, opts.0));
        drop(data); // the source retains it
        if s.0.is_null() {
            return Err(Fail::Unsupported);
        }
        let t = CGImageSourceGetType(s.0);
        if t.is_null() || CFEqual(t, ty.0) == 0 || CGImageSourceGetCount(s.0) == 0 {
            return Err(Fail::Unsupported);
        }
        let index = if kind == abi::IMAGE_HEIF {
            CGImageSourceGetPrimaryImageIndex(s.0)
        } else {
            0
        };
        if index >= CGImageSourceGetCount(s.0)
            || CGImageSourceGetStatusAtIndex(s.0, index) != K_CG_IMAGE_STATUS_COMPLETE
        {
            return Err(Fail::Unsupported);
        }
        let p = Cf(CGImageSourceCopyPropertiesAtIndex(s.0, index, opts.0));
        if p.0.is_null() {
            return Err(Fail::Unsupported);
        }
        Ok((s, p, opts, index))
    }
}

/// Frame 0's facts (nothing decoded).
pub fn info(kind: u32, src: &[u8]) -> Result<ImageInfo, Fail> {
    let _pool = Pool::new();
    let (s, p, _o, _) = open(kind, src)?;
    let w = num(p.0, unsafe_key(KeyId::Width)).ok_or(Fail::Unsupported)?;
    let h = num(p.0, unsafe_key(KeyId::Height)).ok_or(Fail::Unsupported)?;
    let depth = num(p.0, unsafe_key(KeyId::Depth)).unwrap_or(8);
    let (Ok(width), Ok(height), Ok(depth)) =
        (u32::try_from(w), u32::try_from(h), u32::try_from(depth))
    else {
        return Err(Fail::Unsupported);
    };
    // SAFETY: live dictionary and source
    let (gray, frames) = unsafe {
        let m = CFDictionaryGetValue(p.0, kCGImagePropertyColorModel);
        (
            !m.is_null() && CFEqual(m, kCGImagePropertyColorModelGray) != 0,
            CGImageSourceGetCount(s.0),
        )
    };
    Ok(ImageInfo {
        version: abi::IMAGE_VERSION,
        kind,
        width,
        height,
        frames: u32::try_from(frames).unwrap_or(u32::MAX),
        alpha: u32::from(flag(p.0, unsafe_key(KeyId::HasAlpha))),
        depth,
        gray: u32::from(gray),
        ..ImageInfo::default()
    })
}

enum KeyId {
    Width,
    Height,
    Depth,
    HasAlpha,
}

fn unsafe_key(k: KeyId) -> CfRef {
    // SAFETY: ImageIO's constant keys (immutable statics)
    unsafe {
        match k {
            KeyId::Width => kCGImagePropertyPixelWidth,
            KeyId::Height => kCGImagePropertyPixelHeight,
            KeyId::Depth => kCGImagePropertyDepth,
            KeyId::HasAlpha => kCGImagePropertyHasAlpha,
        }
    }
}

const ORDER_32_LITTLE: u32 = 0x2000;
const K_VIMAGE_NO_ALLOCATE: u32 = 512;

/// vImage_Buffer
#[repr(C)]
struct VImageBuffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    row_bytes: usize,
}

/// vImage_CGImageFormat
#[repr(C)]
struct VImageFormat {
    bits_per_component: u32,
    bits_per_pixel: u32,
    color_space: CfRef,
    bitmap_info: u32,
    version: u32,
    decode: *const f64,
    intent: i32,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImageBuffer_InitWithCGImage(
        buf: *mut VImageBuffer,
        format: *const VImageFormat,
        background: *const f64,
        image: CfRef,
        flags: u32,
    ) -> isize;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGBitmapContextCreate(
        d: *mut c_void,
        w: usize,
        h: usize,
        bpc: usize,
        row: usize,
        cs: CfRef,
        info: u32,
    ) -> CfRef;
    fn CGContextSetBlendMode(c: CfRef, mode: i32);
    fn CGContextSetInterpolationQuality(c: CfRef, q: i32);
    fn CGContextDrawImage(c: CfRef, r: CgRect, i: CfRef);
    fn CGImageGetAlphaInfo(i: CfRef) -> u32;
}

#[repr(C)]
struct CgRect {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

/// `img` (deep: more than 8 bits per sample) drawn into `dst` as straight BGRA, top-down.
///
/// # Safety
/// `img` is a live CGImage of `w` x `h`; `dst` holds `stride` x `h` bytes.
unsafe fn draw_bgra(
    img: CfRef,
    dst: &mut [u8],
    w: usize,
    h: usize,
    stride: usize,
) -> Result<(), Fail> {
    // kCGImageAlphaNone 0, NoneSkipLast 5, NoneSkipFirst 6: no alpha channel
    // SAFETY: the caller's contract
    let alpha = !matches!(unsafe { CGImageGetAlphaInfo(img) } & 0x1f, 0 | 5 | 6);
    // kCGImageAlphaPremultipliedFirst 2 / NoneSkipFirst 6, | kCGBitmapByteOrder32Little: B G R A
    let info = if alpha { 2 } else { 6 } | ORDER_32_LITTLE;
    // SAFETY: a context over the caller's rows (stride x h bytes, checked by the caller), released
    // before return; the image's own colour space
    unsafe {
        let c = Cf(CGBitmapContextCreate(
            dst.as_mut_ptr().cast(),
            w,
            h,
            8,
            stride,
            CGImageGetColorSpace(img),
            info,
        ));
        if c.0.is_null() {
            return Err(Fail::Unsupported);
        }
        CGContextSetBlendMode(c.0, 17); // kCGBlendModeCopy
        CGContextSetInterpolationQuality(c.0, 1); // kCGInterpolationNone
        CGContextDrawImage(
            c.0,
            CgRect {
                x: 0.0,
                y: 0.0,
                w: w as f64,
                h: h as f64,
            },
            img,
        );
    }
    for y in 0..h {
        for p in dst[y * stride..y * stride + w * 4].as_chunks_mut::<4>().0 {
            let a = u32::from(p[3]);
            if !alpha {
                p[3] = 255;
            } else if a != 0 && a != 255 {
                for v in &mut p[..3] {
                    *v = ((u32::from(*v) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
    }
    Ok(())
}

/// RGB888 into WIC's BGR888 in place (written so LLVM vectorises it: ld3 / st3).
fn rgb_to_bgr(row: &mut [u8]) {
    for p in row.as_chunks_mut::<3>().0 {
        p.swap(0, 2);
    }
}

/// Frame 0 of `src` into `dst` (rows of `stride`) as `format`; `width` x `height` is what the
/// caller's header parse found.
pub fn decode_into(
    kind: u32,
    src: &[u8],
    dst: &mut [u8],
    stride: usize,
    width: u32,
    height: u32,
    format: u32,
) -> Result<(), Fail> {
    let px = match format {
        abi::IMAGE_BGR24 => 3usize,
        abi::IMAGE_GRAY8 => 1,
        abi::IMAGE_BGRA32 => 4,
        _ => return Err(Fail::Args),
    };
    let (w, h) = (width as usize, height as usize);
    let row = w.checked_mul(px).ok_or(Fail::Args)?;
    let need = stride
        .checked_mul(h.saturating_sub(1))
        .and_then(|n| n.checked_add(row))
        .ok_or(Fail::Args)?;
    if w == 0 || h == 0 || stride < row || dst.len() < need {
        return Err(Fail::Args);
    }
    // ImageIO may hold a 32-bit picture of its own (the hardware surface): cap it before anything decodes
    if u64::from(width) * u64::from(height) * 4 > MAX_BYTES {
        return Err(Fail::Unsupported);
    }
    let _pool = Pool::new();
    let t0 = trace().then(std::time::Instant::now);
    let (s, p, opts, index) = open(kind, src)?;
    let pw = num(p.0, unsafe_key(KeyId::Width));
    let ph = num(p.0, unsafe_key(KeyId::Height));
    if pw != Some(i64::from(width)) || ph != Some(i64::from(height)) {
        return Err(Fail::Unsupported);
    }
    // JPEG: 8-bit only (12-bit files are the caller's decoder's); HEIF: 8 to 16 bits per sample,
    // converted to the 8-bit format by vImage (the stored samples rescaled, no tone mapping)
    let depth = num(p.0, unsafe_key(KeyId::Depth));
    let depth_ok = if kind == abi::IMAGE_HEIF {
        depth.is_none_or(|d| (8..=16).contains(&d))
    } else {
        depth.is_none_or(|d| d == 8)
    };
    if !depth_ok {
        return Err(Fail::Unsupported);
    }
    // SAFETY: ImageIO/CoreGraphics calls on live objects; the pixel data object is read within
    // its length only
    unsafe {
        let img = Cf(CGImageSourceCreateImageAtIndex(s.0, index, opts.0));
        if img.0.is_null() || CGImageGetWidth(img.0) != w || CGImageGetHeight(img.0) != h {
            return Err(Fail::Unsupported);
        }
        let model = CGColorSpaceGetModel(CGImageGetColorSpace(img.0));
        // vImage writes our layout straight into dst (no decode buffer of ImageIO's own, no
        // copy); the format's colour space is the image's own, so nothing is colour-matched: the
        // samples come out as decoded (bit-exact with CGDataProviderCopyData, Display P3 included)
        let (bits, info) = match (format, model) {
            (abi::IMAGE_GRAY8, CG_MODEL_MONOCHROME) => (8, 0),
            // RGB888, R first: swapped into WIC's BGR below
            (abi::IMAGE_BGR24, CG_MODEL_RGB) => (24, 0),
            // kCGImageAlphaFirst | kCGBitmapByteOrder32Little: B, G, R, A in memory, straight
            (abi::IMAGE_BGRA32, CG_MODEL_RGB) => (32, 4 | ORDER_32_LITTLE),
            _ => return Err(Fail::Unsupported),
        };
        // vImage may write whole rows of `stride` bytes, the last one too
        if dst.len() < stride.checked_mul(h).ok_or(Fail::Args)? {
            return Err(Fail::Args);
        }
        let fmt = VImageFormat {
            bits_per_component: 8,
            bits_per_pixel: bits,
            color_space: CGImageGetColorSpace(img.0),
            bitmap_info: info,
            version: 0,
            decode: null(),
            intent: 0,
        };
        let mut buf = VImageBuffer {
            data: dst.as_mut_ptr().cast(),
            height: h,
            width: w,
            row_bytes: stride,
        };
        let t1 = t0.map(|t| t.elapsed());
        let c1 = t0.map(|_| cpu_ms());
        let vr = vImageBuffer_InitWithCGImage(&mut buf, &fmt, null(), img.0, K_VIMAGE_NO_ALLOCATE);
        if buf.data != dst.as_mut_ptr().cast() {
            return Err(Fail::Unsupported);
        }
        if vr != 0 {
            // vImage takes no packed 10-bit source (ImageIO's 10-bit HEIF images,
            // kvImageInvalidParameter): CoreGraphics draws it into the frame instead, same size
            // and colour space (no scaling, no gamut change), 8 bits per sample
            if format != abi::IMAGE_BGRA32 || CGImageGetBitsPerComponent(img.0) <= 8 {
                return Err(Fail::Unsupported);
            }
            draw_bgra(img.0, dst, w, h, stride)?;
        }
        let t2 = t0.map(|t| t.elapsed());
        let c2 = t0.map(|_| cpu_ms());
        if format == abi::IMAGE_BGR24 {
            for y in 0..h {
                rgb_to_bgr(&mut dst[y * stride..y * stride + row]);
            }
        }
        if let (Some(t0), Some(t1), Some(t2), Some(c1), Some(c2)) = (t0, t1, t2, c1, c2) {
            let _ = writeln!(
                std::io::stderr(),
                "vmmate-imageio: {width}x{height} open+image {:.2} ms, decode {:.2} ms (cpu thread {:.2}, process {:.2}), swizzle {:.2} ms",
                t1.as_secs_f64() * 1e3,
                (t2 - t1).as_secs_f64() * 1e3,
                c2.0 - c1.0,
                c2.1 - c1.1,
                (t0.elapsed() - t2).as_secs_f64() * 1e3
            );
        }
    }
    if kind == abi::IMAGE_JPEG && u64::from(width) * u64::from(height) >= HW_MIN_PIXELS {
        // a hardware-sized decode opened the session as well as the warm-up would have
        let _ = WARM.compare_exchange(0, 2, Ordering::AcqRel, Ordering::Acquire);
    }
    Ok(())
}

fn status(e: &Fail) -> i32 {
    match e {
        Fail::Unsupported => abi::E_UNSUPPORTED,
        Fail::Args => abi::E_ARGS,
    }
}

/// One IMAGE_* call (`params` as the code names, buffers valid for their lengths).
///
/// # Safety
/// `params` is 0 or points to the structure `code` names; its `src` and `dst` name buffers valid
/// for `src_len` / `dst_len` bytes (`dst` writable and not aliasing `src`).
pub unsafe fn call(code: u32, params: u64) -> i32 {
    match code {
        abi::IMAGE_CAPS => {
            // SAFETY: the caller's ImageCaps (this function's contract)
            let Some(c) = (unsafe { (params as *mut ImageCaps).as_mut() }) else {
                return abi::E_ARGS;
            };
            if c.version != abi::IMAGE_VERSION {
                return abi::E_ARGS;
            }
            c.flags = caps();
            abi::OK
        }
        abi::IMAGE_INFO => {
            // SAFETY: the caller's ImageInfo (this function's contract)
            let Some(c) = (unsafe { (params as *mut ImageInfo).as_mut() }) else {
                return abi::E_ARGS;
            };
            if c.version != abi::IMAGE_VERSION || c.src == 0 || c.src_len > MAX_BYTES {
                return abi::E_ARGS;
            }
            // SAFETY: the caller's buffer of src_len bytes
            let src = unsafe { std::slice::from_raw_parts(c.src as *const u8, c.src_len as usize) };
            match info(c.kind, src) {
                Ok(i) => {
                    *c = ImageInfo {
                        src: c.src,
                        src_len: c.src_len,
                        ..i
                    };
                    abi::OK
                }
                Err(e) => status(&e),
            }
        }
        abi::IMAGE_DECODE => {
            // SAFETY: the caller's ImageDecode (this function's contract)
            let Some(c) = (unsafe { (params as *const ImageDecode).as_ref() }) else {
                return abi::E_ARGS;
            };
            if c.version != abi::IMAGE_VERSION
                || c.src == 0
                || c.dst == 0
                || c.src_len > MAX_BYTES
                || c.dst_len > MAX_BYTES * 4
            {
                return abi::E_ARGS;
            }
            if c.flags & abi::IMAGE_WHEN_WARM != 0 {
                match WARM.load(Ordering::Acquire) {
                    2 => {}
                    3 => return abi::E_UNSUPPORTED,
                    _ => {
                        start_warm();
                        return abi::E_NO_FRAME;
                    }
                }
            }
            // SAFETY: the caller's buffers (this function's contract)
            let (src, dst) = unsafe {
                (
                    std::slice::from_raw_parts(c.src as *const u8, c.src_len as usize),
                    std::slice::from_raw_parts_mut(c.dst as *mut u8, c.dst_len as usize),
                )
            };
            match decode_into(
                c.kind,
                src,
                dst,
                c.stride as usize,
                c.width,
                c.height,
                c.format,
            ) {
                Ok(()) => abi::OK,
                Err(e) => status(&e),
            }
        }
        _ => abi::E_UNKNOWN_CALL,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flat_jpeg_decodes_to_mid_grey() {
        for (w, h) in [(1280u16, 960u16), (37, 23), (9, 1)] {
            let j = flat_jpeg(w, h);
            let i = info(abi::IMAGE_JPEG, &j).expect("info");
            assert_eq!((i.width, i.height, i.gray), (u32::from(w), u32::from(h), 0));
            let stride = usize::from(w) * 3 + 5;
            let mut out = vec![7u8; stride * usize::from(h)];
            decode_into(
                abi::IMAGE_JPEG,
                &j,
                &mut out,
                stride,
                u32::from(w),
                u32::from(h),
                abi::IMAGE_BGR24,
            )
            .expect("decode");
            for y in 0..usize::from(h) {
                let r = &out[y * stride..y * stride + stride];
                assert!(
                    r[..usize::from(w) * 3].iter().all(|&v| v == 128),
                    "{w}x{h} row {y}"
                );
                assert!(
                    r[usize::from(w) * 3..].iter().all(|&v| v == 7),
                    "pad written"
                );
            }
        }
    }

    #[test]
    fn refuses_mismatch_and_bad_args() {
        let j = flat_jpeg(64, 48);
        let mut out = vec![0u8; 64 * 48 * 3];
        let d = |w, h, stride, out: &mut [u8], f| {
            decode_into(abi::IMAGE_JPEG, &j, out, stride, w, h, f)
        };
        assert_eq!(
            d(65, 48, 65 * 3, &mut vec![0; 65 * 48 * 3], abi::IMAGE_BGR24),
            Err(Fail::Unsupported)
        );
        assert_eq!(
            d(64, 48, 64 * 3 - 1, &mut out, abi::IMAGE_BGR24),
            Err(Fail::Args)
        );
        assert_eq!(
            d(64, 48, 64 * 3, &mut out[..100], abi::IMAGE_BGR24),
            Err(Fail::Args)
        );
        assert_eq!(d(64, 48, 64 * 3, &mut out, 9), Err(Fail::Args));
        // an RGB file is not a gray frame
        assert_eq!(
            d(64, 48, 64, &mut out, abi::IMAGE_GRAY8),
            Err(Fail::Unsupported)
        );
        // not a JPEG / not complete / declared HEIF
        assert!(
            decode_into(
                abi::IMAGE_JPEG,
                b"\x89PNG\r\n\x1a\nxxxx",
                &mut out,
                192,
                64,
                48,
                0
            )
            .is_err()
        );
        assert!(decode_into(abi::IMAGE_JPEG, &j[..j.len() / 2], &mut out, 192, 64, 48, 0).is_err());
        assert!(decode_into(abi::IMAGE_HEIF, &j, &mut out, 192, 64, 48, 0).is_err());
        assert!(
            decode_into(
                abi::IMAGE_HEIF,
                &j,
                &mut out,
                256,
                64,
                48,
                abi::IMAGE_BGRA32
            )
            .is_err()
        );
        // a header claiming 65500 x 65500: over the cap before ImageIO decodes anything
        assert_eq!(
            decode_into(abi::IMAGE_JPEG, &j, &mut out, 192, 65500, 65500, 0),
            Err(Fail::Args)
        );
    }

    /// Mutated and truncated files through the whole path: an answer every time, never a crash,
    /// and nothing written past the frame.
    #[test]
    fn hostile_files() {
        let base = flat_jpeg(96, 64);
        let mut seed = 0x9e37_79b9_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let (mut ok, mut refused) = (0, 0);
        for i in 0..1500 {
            let mut f = base.clone();
            for _ in 0..1 + next() % 8 {
                let at = next() as usize % f.len();
                f[at] = next() as u8;
            }
            if i % 5 == 0 {
                f.truncate(next() as usize % f.len());
            }
            let stride = 96 * 3;
            let mut out = vec![0xa5u8; stride * 64 + 64];
            match decode_into(
                abi::IMAGE_JPEG,
                &f,
                &mut out[..stride * 64],
                stride,
                96,
                64,
                abi::IMAGE_BGR24,
            ) {
                Ok(()) => ok += 1,
                Err(_) => refused += 1,
            }
            assert!(out[stride * 64..].iter().all(|&v| v == 0xa5));
            let _ = info(abi::IMAGE_JPEG, &f);
        }
        assert!(ok > 0 && refused > 0, "{ok} {refused}");
    }

    /// HEIC files made here with ImageIO's own encoder (HEVC): `w` x `h` RGBA rows (straight
    /// alpha when `alpha`), `bits` 8 or 16 per sample, EXIF/irot `orientation` (0: none).
    pub(super) fn heic(
        w: usize,
        h: usize,
        rgba: &[u16],
        alpha: bool,
        bits: usize,
        orientation: i32,
    ) -> Vec<u8> {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            static kCGColorSpaceSRGB: CfRef;
            fn CGColorSpaceCreateWithName(n: CfRef) -> CfRef;
            fn CGBitmapContextCreate(
                d: *mut c_void,
                w: usize,
                h: usize,
                bpc: usize,
                row: usize,
                cs: CfRef,
                info: u32,
            ) -> CfRef;
            fn CGBitmapContextCreateImage(c: CfRef) -> CfRef;
        }
        #[link(name = "ImageIO", kind = "framework")]
        unsafe extern "C" {
            static kCGImagePropertyOrientation: CfRef;
            static kCGImageDestinationLossyCompressionQuality: CfRef;
            fn CGImageDestinationCreateWithData(d: CfRef, ty: CfRef, n: usize, o: CfRef) -> CfRef;
            fn CGImageDestinationAddImage(d: CfRef, i: CfRef, o: CfRef);
            fn CGImageDestinationFinalize(d: CfRef) -> u8;
        }
        unsafe extern "C" {
            fn CFDataCreateMutable(a: CfRef, cap: isize) -> CfRef;
            fn CFDataGetBytePtr(d: CfRef) -> *const u8;
            fn CFDataGetLength(d: CfRef) -> isize;
            fn CFNumberCreate(a: CfRef, ty: isize, v: *const c_void) -> CfRef;
        }
        // premultiplied for the context (CoreGraphics draws only premultiplied alpha)
        let mut buf: Vec<u8> = Vec::with_capacity(w * h * 4 * bits / 8);
        for px in rgba.chunks(4) {
            let a = u32::from(px[3]);
            for (k, &v) in px.iter().enumerate() {
                let v = if alpha && k < 3 {
                    (u32::from(v) * a / 65535) as u16
                } else {
                    v
                };
                if bits == 8 {
                    buf.push((v >> 8) as u8);
                } else {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        // kCGImageAlphaPremultipliedLast 1, kCGImageAlphaNoneSkipLast 5, 16-bit little 0x1000
        let info = if alpha { 1 } else { 5 } | if bits == 16 { 0x1000 } else { 0 };
        // SAFETY: CF/CG/ImageIO calls on live objects; buf outlives the context
        unsafe {
            let cs = Cf(CGColorSpaceCreateWithName(kCGColorSpaceSRGB));
            let c = Cf(CGBitmapContextCreate(
                buf.as_mut_ptr().cast(),
                w,
                h,
                bits,
                w * 4 * bits / 8,
                cs.0,
                info,
            ));
            assert!(!c.0.is_null());
            let img = Cf(CGBitmapContextCreateImage(c.0));
            let out = Cf(CFDataCreateMutable(null(), 0));
            let ty = cfstr(c"public.heic");
            let d = Cf(CGImageDestinationCreateWithData(out.0, ty.0, 1, null()));
            assert!(!d.0.is_null(), "no HEIC encoder");
            let q = 1.0f64;
            let o = i64::from(orientation);
            let qn = Cf(CFNumberCreate(
                null(),
                13, /* kCFNumberDoubleType */
                (&raw const q).cast(),
            ));
            let on = Cf(CFNumberCreate(
                null(),
                K_CF_NUMBER_SINT64,
                (&raw const o).cast(),
            ));
            let keys = [
                kCGImageDestinationLossyCompressionQuality,
                kCGImagePropertyOrientation,
            ];
            let vals = [qn.0, on.0];
            let props = Cf(CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                if orientation != 0 { 2 } else { 1 },
                (&raw const kCFTypeDictionaryKeyCallBacks).cast(),
                (&raw const kCFTypeDictionaryValueCallBacks).cast(),
            ));
            CGImageDestinationAddImage(d.0, img.0, props.0);
            assert!(CGImageDestinationFinalize(d.0) != 0);
            std::slice::from_raw_parts(CFDataGetBytePtr(out.0), CFDataGetLength(out.0) as usize)
                .to_vec()
        }
    }

    /// A smooth RGBA test picture (16-bit samples), alpha a horizontal ramp when `alpha`.
    pub(super) fn picture(w: usize, h: usize, alpha: bool) -> Vec<u16> {
        let mut v = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                v.push((x * 65535 / w) as u16);
                v.push((y * 65535 / h) as u16);
                v.push(((x + y) * 65535 / (w + h)) as u16);
                v.push(if alpha {
                    (64 + x * 191 / w) as u16 * 257
                } else {
                    65535
                });
            }
        }
        v
    }

    fn heif_bgra(f: &[u8], w: u32, h: u32) -> Result<Vec<u8>, Fail> {
        let stride = w as usize * 4;
        let mut out = vec![0x5au8; stride * h as usize];
        decode_into(
            abi::IMAGE_HEIF,
            f,
            &mut out,
            stride,
            w,
            h,
            abi::IMAGE_BGRA32,
        )
        .map(|()| out)
    }

    /// largest and mean difference of BGRA `out` from RGBA16 `src` (colour where alpha > 0)
    fn diff(out: &[u8], src: &[u16]) -> (u32, f64) {
        let (mut m, mut sum, mut n) = (0u32, 0f64, 0f64);
        for (o, s) in out.chunks(4).zip(src.chunks(4)) {
            let want = [s[2] >> 8, s[1] >> 8, s[0] >> 8, s[3] >> 8];
            for k in 0..4 {
                let d = (i32::from(o[k]) - i32::from(want[k] as u8)).unsigned_abs();
                m = m.max(d);
                sum += f64::from(d);
                n += 1.0;
            }
        }
        (m, sum / n)
    }

    #[test]
    fn heif_decodes_8_and_10_bit_alpha_and_untransformed() {
        for (alpha, bits, orientation) in
            [(false, 8, 0), (true, 8, 0), (false, 16, 0), (false, 8, 6)]
        {
            let src = picture(96, 64, alpha);
            let f = heic(96, 64, &src, alpha, bits, orientation);
            let i = info(abi::IMAGE_HEIF, &f).expect("info");
            assert_eq!((i.width, i.height, i.alpha), (96, 64, u32::from(alpha)));
            if bits == 16 {
                assert!(i.depth > 8, "10-bit file: depth {}", i.depth);
            }
            // the stored picture: the orientation is the caller's (WIC applies irot itself)
            let out = heif_bgra(&f, 96, 64)
                .unwrap_or_else(|e| panic!("decode alpha {alpha} bits {bits}: {e:?}"));
            let (m, mean) = diff(&out, &src);
            assert!(
                m <= 24 && mean <= 2.0,
                "alpha {alpha} bits {bits} orient {orientation}: max {m} mean {mean}"
            );
            if !alpha {
                assert!(out.chunks(4).all(|p| p[3] == 255), "opaque file: alpha 255");
            }
            // ImageIO's size must equal the caller's; a JPEG reading of the file fails
            assert_eq!(heif_bgra(&f, 64, 96), Err(Fail::Unsupported));
            let mut o = vec![0u8; 96 * 64 * 3];
            assert!(
                decode_into(
                    abi::IMAGE_JPEG,
                    &f,
                    &mut o,
                    96 * 3,
                    96,
                    64,
                    abi::IMAGE_BGR24
                )
                .is_err()
            );
        }
    }

    /// Mutated and truncated HEIC files: an answer every time, never a crash, nothing written
    /// past the frame.
    #[test]
    fn hostile_heif_files() {
        let base = heic(64, 48, &picture(64, 48, true), true, 8, 0);
        let mut seed = 0x2545_f491_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let (mut ok, mut refused) = (0, 0);
        for i in 0..600 {
            let mut f = base.clone();
            for _ in 0..1 + next() % 6 {
                let at = next() as usize % f.len();
                f[at] = next() as u8;
            }
            if i % 5 == 0 {
                f.truncate(next() as usize % f.len());
            }
            let stride = 64 * 4;
            let mut out = vec![0xa5u8; stride * 48 + 64];
            match decode_into(
                abi::IMAGE_HEIF,
                &f,
                &mut out[..stride * 48],
                stride,
                64,
                48,
                abi::IMAGE_BGRA32,
            ) {
                Ok(()) => ok += 1,
                Err(_) => refused += 1,
            }
            assert!(out[stride * 48..].iter().all(|&v| v == 0xa5));
            let _ = info(abi::IMAGE_HEIF, &f);
        }
        assert!(ok > 0 && refused > 0, "{ok} {refused}");
    }

    /// The bounded fuzz pass (ignored by default): mutated HEIC files (mostly in
    /// the `meta` box, where the item/property tables are; box sizes set to extremes; truncation)
    /// through IMAGE_DECODE for VMM_HEIF_FUZZ_SECS seconds (default 60), seeds: opaque, alpha,
    /// 10-bit, transformed and a grid file. Every call must answer, write nothing past the frame,
    /// and the process must stay under 2 GiB resident (ImageIO's allocations included).
    #[test]
    #[ignore = "fuzz pass: VMM_HEIF_FUZZ_SECS=900 cargo test -p vmmate-media --lib heif_fuzz -- --ignored"]
    fn heif_fuzz_pass() {
        unsafe extern "C" {
            fn getrusage(who: i32, r: *mut [i64; 18]) -> i32;
        }
        let secs: u64 = std::env::var("VMM_HEIF_FUZZ_SECS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(60);
        let seeds = [
            (
                heic(64, 48, &picture(64, 48, false), false, 8, 0),
                64u32,
                48u32,
            ),
            (heic(64, 48, &picture(64, 48, true), true, 8, 0), 64, 48),
            (heic(80, 40, &picture(80, 40, false), false, 16, 0), 80, 40),
            (heic(48, 64, &picture(48, 64, false), false, 8, 6), 48, 64),
            (
                heic(1100, 600, &picture(1100, 600, false), false, 8, 0),
                1100,
                600,
            ),
        ];
        let mut seed = 0x1234_5678_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let t = std::time::Instant::now();
        let (mut n, mut ok) = (0u64, 0u64);
        while t.elapsed().as_secs() < secs {
            let (base, w, h) = &seeds[n as usize % seeds.len()];
            let mut f = base.clone();
            let meta_end = f.len().min(4096);
            match next() % 4 {
                // bytes in the box tables
                0 | 1 => {
                    for _ in 0..1 + next() % 8 {
                        let at = next() as usize % meta_end;
                        f[at] = next() as u8;
                    }
                }
                // a 32-bit field (box size, count, item id, ispe) to an extreme
                2 => {
                    let at = (next() as usize % (meta_end - 4)) & !3;
                    let v = [0u32, 1, 0x7fff_ffff, 0xffff_ffff, 65535, 65536][next() as usize % 6];
                    f[at..at + 4].copy_from_slice(&v.to_be_bytes());
                }
                // the coded data, or truncation
                _ => {
                    if next() % 2 == 0 {
                        let at = next() as usize % f.len();
                        f[at] ^= 1 << (next() % 8);
                    } else {
                        f.truncate(next() as usize % f.len());
                    }
                }
            }
            let stride = *w as usize * 4;
            let frame = stride * *h as usize;
            let mut out = vec![0xa5u8; frame + 64];
            if decode_into(
                abi::IMAGE_HEIF,
                &f,
                &mut out[..frame],
                stride,
                *w,
                *h,
                abi::IMAGE_BGRA32,
            )
            .is_ok()
            {
                ok += 1;
            }
            assert!(
                out[frame..].iter().all(|&v| v == 0xa5),
                "wrote past the frame"
            );
            let _ = info(abi::IMAGE_HEIF, &f);
            n += 1;
        }
        let mut r = [0i64; 18];
        // SAFETY: a local rusage buffer (larger than struct rusage)
        unsafe { getrusage(0, &mut r) };
        let max_rss = r[4]; // ru_maxrss, bytes on macOS
        eprintln!(
            "heif fuzz: {n} files, {ok} decoded, max rss {} MiB",
            max_rss >> 20
        );
        assert!(max_rss < 2 << 30, "resident {max_rss}");
    }

    #[test]
    fn swap() {
        let mut r = [1u8, 2, 3, 4, 5, 6, 7];
        rgb_to_bgr(&mut r);
        assert_eq!(r, [3, 2, 1, 6, 5, 4, 7]);
    }

    #[test]
    fn caps_and_warm() {
        // SAFETY: valid structures
        unsafe {
            let mut c = ImageCaps {
                version: abi::IMAGE_VERSION,
                flags: 0,
            };
            assert_eq!(call(abi::IMAGE_CAPS, (&raw mut c) as u64), abi::OK);
            assert_ne!(c.flags & abi::IMAGE_DECODES_HEIF, 0);
            let j = flat_jpeg(1280, 960);
            let mut out = vec![0u8; 1280 * 960 * 3];
            let d = ImageDecode {
                version: abi::IMAGE_VERSION,
                kind: abi::IMAGE_JPEG,
                src: j.as_ptr() as u64,
                src_len: j.len() as u64,
                dst: out.as_mut_ptr() as u64,
                dst_len: out.len() as u64,
                stride: 1280 * 3,
                width: 1280,
                height: 960,
                format: abi::IMAGE_BGR24,
                flags: abi::IMAGE_WHEN_WARM,
            };
            // until warm: E_NO_FRAME, then OK once the warm-up has stored its result; this waits
            // for that state, not for a clock (on a loaded host the utility-QoS warm-up can take
            // longer than any fixed bound)
            let st = call(abi::IMAGE_DECODE, (&raw const d) as u64);
            if st != abi::OK {
                assert_eq!(st, abi::E_NO_FRAME);
                let t = std::time::Instant::now();
                while WARM.load(Ordering::Acquire) == 1 {
                    assert!(
                        t.elapsed().as_secs() < 120,
                        "warm-up still running after 120 s (panicked or stuck)"
                    );
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                assert_eq!(WARM.load(Ordering::Acquire), 2, "warm-up failed");
                assert_eq!(call(abi::IMAGE_DECODE, (&raw const d) as u64), abi::OK);
            }
            assert!(out.iter().all(|&v| v == 128));
            assert_eq!(call(abi::IMAGE_DECODE, 0), abi::E_ARGS);
            assert_eq!(call(99, 0), abi::E_UNKNOWN_CALL);
        }
    }
}
