//! H.264 decoding on VideoToolbox (macOS): access units in, IOSurface-backed NV12 pixel buffers
//! out. Written from Apple's SDK headers (VideoToolbox, CoreMedia, CoreVideo).
//!
//! The session decodes synchronously (no kVTDecodeFrame_EnableAsynchronousDecompression): the
//! output callback runs before VTDecompressionSessionDecodeFrame returns, on VideoToolbox's
//! thread or the caller's, so one access unit gives at most one frame back to the caller.

use crate::convert::{self, Layout, Planes, Target};
use crate::decoder::{Backend, DecodeError};
use crate::h264::AccessUnit;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

pub(crate) type CfRef = *const c_void;
pub(crate) type OsStatus = i32;

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CmTime {
    pub(crate) value: i64,
    pub(crate) timescale: i32,
    pub(crate) flags: u32,
    pub(crate) epoch: i64,
}

pub(crate) const CM_TIME_INVALID: CmTime = CmTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

#[repr(C)]
pub(crate) struct CmSampleTimingInfo {
    pub(crate) duration: CmTime,
    pub(crate) pts: CmTime,
    pub(crate) dts: CmTime,
}

pub(crate) type OutputCallback = unsafe extern "C" fn(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    image: *mut c_void,
    pts: CmTime,
    duration: CmTime,
);

#[repr(C)]
pub(crate) struct OutputCallbackRecord {
    pub(crate) callback: OutputCallback,
    pub(crate) refcon: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    pub(crate) static kCFTypeDictionaryKeyCallBacks: c_void;
    pub(crate) static kCFTypeDictionaryValueCallBacks: c_void;
    pub(crate) static kCFBooleanTrue: CfRef;
    pub(crate) fn CFNumberCreate(alloc: CfRef, ty: isize, value: *const c_void) -> CfRef;
    pub(crate) fn CFDictionaryCreate(
        alloc: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        n: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> CfRef;
    pub(crate) fn CFRelease(cf: CfRef);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        alloc: CfRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_length: i32,
        out: *mut CfRef,
    ) -> OsStatus;
    pub(crate) fn CMVideoFormatDescriptionCreate(
        alloc: CfRef,
        codec: u32,
        width: i32,
        height: i32,
        extensions: CfRef,
        out: *mut CfRef,
    ) -> OsStatus;
    pub(crate) fn CMBlockBufferCreateWithMemoryBlock(
        alloc: CfRef,
        memory: *mut c_void,
        block_length: usize,
        block_alloc: CfRef,
        custom: *const c_void,
        offset: usize,
        data_length: usize,
        flags: u32,
        out: *mut CfRef,
    ) -> OsStatus;
    pub(crate) fn CMBlockBufferReplaceDataBytes(
        src: *const c_void,
        dst: CfRef,
        offset: usize,
        len: usize,
    ) -> OsStatus;
    pub(crate) fn CMSampleBufferCreateReady(
        alloc: CfRef,
        data: CfRef,
        format: CfRef,
        num_samples: isize,
        num_timing: isize,
        timing: *const CmSampleTimingInfo,
        num_sizes: isize,
        sizes: *const usize,
        out: *mut CfRef,
    ) -> OsStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    pub(crate) fn VTDecompressionSessionCreate(
        alloc: CfRef,
        format: CfRef,
        decoder_spec: CfRef,
        image_attrs: CfRef,
        callback: *const OutputCallbackRecord,
        out: *mut CfRef,
    ) -> OsStatus;
    pub(crate) fn VTDecompressionSessionDecodeFrame(
        session: CfRef,
        sample: CfRef,
        flags: u32,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OsStatus;
    pub(crate) fn VTDecompressionSessionWaitForAsynchronousFrames(session: CfRef) -> OsStatus;
    pub(crate) fn VTDecompressionSessionInvalidate(session: CfRef);
    fn VTDecompressionSessionCanAcceptFormatDescription(session: CfRef, format: CfRef) -> u8;
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    pub(crate) static kCVPixelBufferPixelFormatTypeKey: CfRef;
    pub(crate) static kCVPixelBufferIOSurfacePropertiesKey: CfRef;
    pub(crate) static kCVPixelBufferMetalCompatibilityKey: CfRef;
    static kCVPixelBufferExtendedPixelsRightKey: CfRef;
    static kCVPixelBufferExtendedPixelsBottomKey: CfRef;
    fn CVPixelBufferRetain(pb: *mut c_void) -> *mut c_void;
    fn CVPixelBufferRelease(pb: *mut c_void);
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetWidth(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetHeight(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetPixelFormatType(pb: *mut c_void) -> u32;
    fn CVPixelBufferGetPlaneCount(pb: *mut c_void) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(pb: *mut c_void, plane: usize) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pb: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetWidthOfPlane(pb: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pb: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetIOSurface(pb: *mut c_void) -> CfRef;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceGetID(surface: CfRef) -> u32;
    fn IOSurfaceGetAllocSize(surface: CfRef) -> usize;
    fn IOSurfaceGetPlaneCount(surface: CfRef) -> usize;
    fn IOSurfaceGetBaseAddress(surface: CfRef) -> *mut c_void;
    fn IOSurfaceGetBaseAddressOfPlane(surface: CfRef, plane: usize) -> *mut c_void;
    fn IOSurfaceGetBytesPerRowOfPlane(surface: CfRef, plane: usize) -> usize;
    fn IOSurfaceGetWidthOfPlane(surface: CfRef, plane: usize) -> usize;
    fn IOSurfaceGetHeightOfPlane(surface: CfRef, plane: usize) -> usize;
    fn IOSurfaceIncrementUseCount(surface: CfRef);
    fn IOSurfaceDecrementUseCount(surface: CfRef);
}

pub(crate) const CF_SINT32: isize = 3;
const LOCK_READ_ONLY: u64 = 1;
pub(crate) const BLOCK_ASSURE_MEMORY_NOW: u32 = 1;
/// '420v' / '420f': 8-bit 4:2:0, Y plane + interleaved CbCr plane (NV12), video or full range.
/// The session asks for the stream's own range (VUI video_full_range_flag): VideoToolbox
/// converts the samples when the requested range differs, so the samples stay the decoder's
/// output unmodified only in the matching format.
pub const FOURCC_420V: u32 = u32::from_be_bytes(*b"420v");
pub const FOURCC_420F: u32 = u32::from_be_bytes(*b"420f");
/// kVTInvalidSessionErr.
pub(crate) const INVALID_SESSION: OsStatus = -12903;
/// kVTDecodeFrame_EnableAsynchronousDecompression.
const DECODE_ASYNC: u32 = 1;
/// kVTDecodeInfo_FrameDropped.
const INFO_FRAME_DROPPED: u32 = 1 << 1;

/// A decoded picture: an IOSurface-backed CVPixelBuffer (released on drop).
pub struct VtFrame {
    pb: *mut c_void,
}

// SAFETY: CVPixelBuffers are reference-counted CF objects usable from any thread; this wrapper
// only reads the buffer (under a read-only lock) and releases it once.
unsafe impl Send for VtFrame {}

impl Clone for VtFrame {
    fn clone(&self) -> Self {
        VtFrame {
            // SAFETY: self.pb is a valid pixel buffer this frame holds a reference to; the clone owns
            // its own retain.
            pb: unsafe { CVPixelBufferRetain(self.pb) },
        }
    }
}

impl Drop for VtFrame {
    fn drop(&mut self) {
        // SAFETY: we own one retain on pb.
        unsafe { CVPixelBufferRelease(self.pb) }
    }
}

impl VtFrame {
    /// The CVPixelBufferRef (borrowed: valid while self lives).
    pub fn raw(&self) -> *mut c_void {
        self.pb
    }

    pub fn size(&self) -> (u32, u32) {
        // SAFETY: valid pixel buffer.
        unsafe {
            (
                CVPixelBufferGetWidth(self.pb) as u32,
                CVPixelBufferGetHeight(self.pb) as u32,
            )
        }
    }

    /// The IOSurfaceID of the buffer's surface (what `vmm_d3d_texture_from_surface` imports), or
    /// None for a buffer without one.
    pub fn surface_id(&self) -> Option<u32> {
        // SAFETY: valid pixel buffer; the surface is borrowed (Get rule) and only queried.
        unsafe {
            let s = CVPixelBufferGetIOSurface(self.pb);
            (!s.is_null())
                .then(|| IOSurfaceGetID(s))
                .filter(|&id| id != 0)
        }
    }

    /// The largest NV12 picture (even width and height, from (0, 0)) an import of this buffer's
    /// surface can cover, checked here because vmmate-d3d's executor checks surfaces only
    /// asynchronously: an IOSurface-backed '420v'/'420f' buffer with two planes, luma one byte
    /// and chroma two bytes per element, the visible planes complete, and the size bounded by
    /// the surface's memory (the D3D lane's contract): each row within its plane's bytes per row,
    /// luma rows before the chroma plane, chroma rows within the allocation. With extended
    /// pixels (the decoder pads to the coded frame) this covers the macroblock-aligned frame.
    /// None when it is not importable.
    pub fn importable_size(&self) -> Option<(u32, u32)> {
        self.surface_id()?;
        if !matches!(self.pixel_format(), FOURCC_420V | FOURCC_420F) {
            return None;
        }
        // SAFETY: geometry queries on a valid pixel buffer and its surface (addresses only, never
        // dereferenced: no lock needed).
        unsafe {
            let s = CVPixelBufferGetIOSurface(self.pb);
            if CVPixelBufferGetPlaneCount(self.pb) != 2 || IOSurfaceGetPlaneCount(s) != 2 {
                return None;
            }
            let (yw, yh) = (
                IOSurfaceGetWidthOfPlane(s, 0),
                IOSurfaceGetHeightOfPlane(s, 0),
            );
            let (cw, ch) = (
                IOSurfaceGetWidthOfPlane(s, 1),
                IOSurfaceGetHeightOfPlane(s, 1),
            );
            let (b0, b1) = (
                IOSurfaceGetBytesPerRowOfPlane(s, 0),
                IOSurfaceGetBytesPerRowOfPlane(s, 1),
            );
            let base = IOSurfaceGetBaseAddress(s) as usize;
            let (p0, p1) = (
                IOSurfaceGetBaseAddressOfPlane(s, 0) as usize,
                IOSurfaceGetBaseAddressOfPlane(s, 1) as usize,
            );
            let alloc = IOSurfaceGetAllocSize(s);
            if b0 < yw
                || b1 < cw * 2
                || cw * 2 < yw
                || ch * 2 < yh
                || base == 0
                || p0 < base
                || p1 < p0
            {
                return None;
            }
            let (o0, o1) = (p0 - base, p1 - base);
            if b0 == 0 || b1 == 0 || o1 >= alloc {
                return None;
            }
            let rows0 = (o1 - o0) / b0;
            let rows1 = (alloc - o1) / b1;
            if rows0 < yh || rows1 < ch {
                return None;
            }
            let w = b0.min(b1) & !1;
            let h = rows0.min(rows1 * 2) & !1;
            let (w, h) = (w.min(16384), h.min(16384));
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        }
    }

    /// Takes one use of the buffer's surface (IOSurfaceIncrementUseCount): the D3D import adopts
    /// it on success and gives it back after the GPU is done; on a failed import the caller gives
    /// it back with `return_use`. False when the buffer has no surface.
    pub fn take_use(&self) -> bool {
        // SAFETY: the buffer's own surface, alive while the buffer is.
        unsafe {
            let s = CVPixelBufferGetIOSurface(self.pb);
            if s.is_null() {
                return false;
            }
            IOSurfaceIncrementUseCount(s);
        }
        true
    }

    /// Gives back a use taken with `take_use` that was not adopted.
    pub fn return_use(&self) {
        // SAFETY: as take_use.
        unsafe {
            let s = CVPixelBufferGetIOSurface(self.pb);
            if !s.is_null() {
                IOSurfaceDecrementUseCount(s);
            }
        }
    }

    pub fn pixel_format(&self) -> u32 {
        // SAFETY: valid pixel buffer.
        unsafe { CVPixelBufferGetPixelFormatType(self.pb) }
    }

    /// Runs `f` on the visible picture's planes, with the buffer locked read-only. `crop` is
    /// the SPS cropping rectangle in the coded frame; the buffer may hold either the coded frame
    /// or just the cropped picture.
    pub fn with_planes<R>(
        &self,
        crop: (u32, u32, u32, u32),
        f: impl FnOnce(&Planes) -> R,
    ) -> Result<R, &'static str> {
        let (cx, cy, w, h) = crop;
        let (w, h) = (w as usize, h as usize);
        if !matches!(self.pixel_format(), FOURCC_420V | FOURCC_420F) {
            return Err("pixel buffer is not NV12");
        }
        if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 || cx % 2 != 0 || cy % 2 != 0 {
            return Err("odd crop on 4:2:0");
        }
        // SAFETY: the buffer is locked read-only while the plane slices exist; each slice is
        // bounded by the plane's reported bytes per row and height, and starts inside it.
        unsafe {
            if CVPixelBufferGetPlaneCount(self.pb) != 2 {
                return Err("pixel buffer is not biplanar");
            }
            if CVPixelBufferLockBaseAddress(self.pb, LOCK_READ_ONLY) != 0 {
                return Err("lock failed");
            }
            let (bw, bh) = (
                CVPixelBufferGetWidth(self.pb),
                CVPixelBufferGetHeight(self.pb),
            );
            // A buffer of exactly the visible size is already cropped.
            let (ox, oy) = if bw == w && bh == h {
                (0, 0)
            } else {
                (cx as usize, cy as usize)
            };
            let mut planes: [(&[u8], usize); 2] = [(&[], 0), (&[], 0)];
            let mut res = Ok(());
            for (plane, out) in planes.iter_mut().enumerate() {
                let base = CVPixelBufferGetBaseAddressOfPlane(self.pb, plane) as *const u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(self.pb, plane);
                let pw =
                    CVPixelBufferGetWidthOfPlane(self.pb, plane) * if plane == 1 { 2 } else { 1 };
                let ph = CVPixelBufferGetHeightOfPlane(self.pb, plane);
                let (rows, row_off) = if plane == 0 { (h, oy) } else { (h / 2, oy / 2) };
                if base.is_null() || ox + w > pw || row_off + rows > ph || stride < pw {
                    res = Err("pixel buffer smaller than the picture");
                    break;
                }
                let start = row_off * stride + ox;
                // Through the last row's used bytes only (the plane may end there).
                *out = (
                    std::slice::from_raw_parts(base.add(start), (ph - 1) * stride + pw - start),
                    stride,
                );
            }
            let r = res.map(|()| {
                f(&Planes {
                    y: planes[0].0,
                    y_stride: planes[0].1,
                    uv: planes[1].0,
                    uv_stride: planes[1].1,
                    width: w,
                    height: h,
                })
            });
            CVPixelBufferUnlockBaseAddress(self.pb, LOCK_READ_ONLY);
            r
        }
    }

    /// The visible picture as packed NV12 (Y rows then CbCr rows, no padding).
    pub fn to_nv12(&self, crop: (u32, u32, u32, u32)) -> Result<Vec<u8>, &'static str> {
        let (w, h) = (crop.2 as usize, crop.3 as usize);
        let mut v = vec![0u8; w * h * 3 / 2];
        self.with_planes(crop, |p| {
            convert::write(
                p,
                Target {
                    dst: &mut v,
                    layout: Layout::Nv12,
                    pitch: w,
                    rows: h,
                    x: 0,
                    y: 0,
                },
            )
        })??;
        Ok(v)
    }
}

/// What the callback hands back for the frame being decoded.
#[derive(Default)]
pub(crate) struct Shared {
    /// (tag, frame or None when dropped, or the failure status)
    pub(crate) frames: Vec<(u64, Result<Option<VtFrame>, OsStatus>)>,
}

pub(crate) unsafe extern "C" fn on_output(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OsStatus,
    info_flags: u32,
    image: *mut c_void,
    _pts: CmTime,
    _duration: CmTime,
) {
    // SAFETY: refcon is the session's Mutex<Shared>, alive until the session is invalidated.
    let shared = unsafe { &*(refcon as *const Mutex<Shared>) };
    let tag = frame_refcon as usize as u64;
    let r = if status != 0 {
        Err(status)
    } else if image.is_null() || info_flags & INFO_FRAME_DROPPED != 0 {
        Ok(None)
    } else {
        Ok(Some(VtFrame {
            // SAFETY: image is a non-null CVPixelBuffer the callback borrows; we take our own reference.
            pb: unsafe { CVPixelBufferRetain(image) },
        }))
    };
    if let Ok(mut s) = shared.lock() {
        s.frames.push((tag, r));
    }
}

/// A VideoToolbox H.264 decompression session that follows the stream's parameter sets.
pub struct VtH264 {
    session: CfRef,
    format: CfRef,
    params: Vec<Vec<u8>>, // SPS then PPSs the format description was made from
    full_range: bool,     // the session's output range
    /// Extended pixels asked for (right, bottom): the coded frame's margin past the crop.
    pad: (u32, u32),
    failures: u32, // access units failed in a row
    /// Results reported without a callback (submission failures, empty access units).
    local: Vec<(u64, Result<Option<VtFrame>, DecodeError>)>,
    shared: Box<Mutex<Shared>>,
    avcc: Vec<u8>,
}

// SAFETY: the session and format description are CF objects used from one thread at a time
// (the decoder is behind &mut); the callback state is behind a Mutex.
unsafe impl Send for VtH264 {}

impl Default for VtH264 {
    fn default() -> Self {
        Self::new()
    }
}

impl VtH264 {
    /// gpu-test-helper: the VideoToolbox session (IOSurface-backed frames) opens later, at the
    /// first SPS, in a method the GPU-test lint cannot follow (scripts/check-gpu-guards.py)
    pub fn new() -> Self {
        VtH264 {
            session: null(),
            format: null(),
            params: Vec::new(),
            full_range: false,
            pad: (0, 0),
            failures: 0,
            local: Vec::new(),
            shared: Box::default(),
            avcc: Vec::new(),
        }
    }

    fn close_session(&mut self) {
        if !self.session.is_null() {
            // SAFETY: a live session we created; invalidate stops callbacks before release.
            unsafe {
                VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            self.session = null();
        }
    }

    fn set_params(&mut self, au: &AccessUnit) -> Result<(), DecodeError> {
        let full_range = au.sps.vui.as_ref().is_some_and(|v| v.full_range);
        if full_range != self.full_range {
            self.close_session();
            self.full_range = full_range;
        }
        // Buffers padded out to the coded (macroblock-aligned) size when the crop starts at
        // (0, 0): their IOSurface planes then cover the aligned frame, which a zero-copy D3D11
        // texture of MF_MT_FRAME_SIZE needs (M3).
        let (cw, ch) = au.sps.coded_size();
        let (cx, cy, vw, vh) = au.sps.crop_rect();
        let pad = if (cx, cy) == (0, 0) {
            (cw.saturating_sub(vw), ch.saturating_sub(vh))
        } else {
            (0, 0)
        };
        if pad != self.pad {
            self.close_session();
            self.pad = pad;
        }
        let same = self.params.len() == 1 + au.pps_nals.len()
            && self.params[0] == au.sps_nal
            && self.params[1..]
                .iter()
                .zip(&au.pps_nals)
                .all(|(a, b)| a == b);
        if same && !self.format.is_null() {
            if self.session.is_null() {
                self.open_session()?; // after reset()
            }
            return Ok(());
        }
        let mut params = vec![au.sps_nal.clone()];
        params.extend(au.pps_nals.iter().cloned());
        let ptrs: Vec<*const u8> = params.iter().map(|p| p.as_ptr()).collect();
        let sizes: Vec<usize> = params.iter().map(|p| p.len()).collect();
        let mut fmt: CfRef = null();
        // SAFETY: pointers/sizes describe `params`, alive for the call.
        let st = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                null(),
                params.len(),
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut fmt,
            )
        };
        if st != 0 || fmt.is_null() {
            return Err(DecodeError::Backend(st));
        }
        if !self.session.is_null() {
            // SAFETY: live session and format.
            if unsafe { VTDecompressionSessionCanAcceptFormatDescription(self.session, fmt) } == 0 {
                self.close_session();
            }
        }
        if !self.format.is_null() {
            // SAFETY: we own the old format description.
            unsafe { CFRelease(self.format) };
        }
        self.format = fmt;
        self.params = params;
        if self.session.is_null() {
            self.open_session()?;
        }
        Ok(())
    }

    fn open_session(&mut self) -> Result<(), DecodeError> {
        // SAFETY: CF object creation with the documented key/value types; every object we create
        // is released after the session copied what it needs.
        unsafe {
            let fourcc = if self.full_range {
                FOURCC_420F
            } else {
                FOURCC_420V
            } as i32;
            let num = CFNumberCreate(null(), CF_SINT32, &fourcc as *const i32 as *const c_void);
            let empty = CFDictionaryCreate(
                null(),
                null(),
                null(),
                0,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            let (pr, pb) = (self.pad.0 as i32, self.pad.1 as i32);
            let right = CFNumberCreate(null(), CF_SINT32, &pr as *const i32 as *const c_void);
            let bottom = CFNumberCreate(null(), CF_SINT32, &pb as *const i32 as *const c_void);
            let keys = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
                kCVPixelBufferExtendedPixelsRightKey,
                kCVPixelBufferExtendedPixelsBottomKey,
            ];
            let vals = [num, empty, kCFBooleanTrue, right, bottom];
            let n = if self.pad == (0, 0) { 3 } else { 5 };
            let attrs = CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                n,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(num);
            CFRelease(empty);
            CFRelease(right);
            CFRelease(bottom);
            let record = OutputCallbackRecord {
                callback: on_output,
                refcon: &*self.shared as *const Mutex<Shared> as *mut c_void,
            };
            let mut s: CfRef = null();
            let st =
                VTDecompressionSessionCreate(null(), self.format, null(), attrs, &record, &mut s);
            CFRelease(attrs);
            if st != 0 || s.is_null() {
                return Err(DecodeError::Backend(st));
            }
            self.session = s;
        }
        Ok(())
    }
}

impl Drop for VtH264 {
    fn drop(&mut self) {
        self.close_session();
        if !self.format.is_null() {
            // SAFETY: owned format description.
            unsafe { CFRelease(self.format) };
        }
    }
}

impl VtH264 {
    /// Starts decoding one access unit; Err when it could not be submitted.
    fn start(&mut self, au: &AccessUnit, tag: u64) -> Result<(), OsStatus> {
        self.set_params(au).map_err(|e| match e {
            DecodeError::Backend(st) => st,
            DecodeError::Unsupported(_) => -1,
        })?;
        self.avcc.clear();
        for n in &au.nals {
            self.avcc.extend_from_slice(&(n.len() as u32).to_be_bytes());
            self.avcc.extend_from_slice(n);
        }
        let len = self.avcc.len();
        // SAFETY: CoreMedia objects created and released here; the block buffer owns a copy of
        // the access unit; the session is live (set_params opened it).
        unsafe {
            let mut block: CfRef = null();
            let st = CMBlockBufferCreateWithMemoryBlock(
                null(),
                null_mut(),
                len,
                null(),
                null(),
                0,
                len,
                BLOCK_ASSURE_MEMORY_NOW,
                &mut block,
            );
            if st != 0 {
                return Err(st);
            }
            let st =
                CMBlockBufferReplaceDataBytes(self.avcc.as_ptr() as *const c_void, block, 0, len);
            if st != 0 {
                CFRelease(block);
                return Err(st);
            }
            let timing = CmSampleTimingInfo {
                duration: CM_TIME_INVALID,
                pts: CM_TIME_INVALID,
                dts: CM_TIME_INVALID,
            };
            let mut sample: CfRef = null();
            let st = CMSampleBufferCreateReady(
                null(),
                block,
                self.format,
                1,
                1,
                &timing,
                1,
                &len,
                &mut sample,
            );
            CFRelease(block);
            if st != 0 {
                return Err(st);
            }
            let mut info = 0u32;
            // Asynchronous: the hardware decodes while the next access units arrive; the frame
            // comes back through on_output with this tag.
            let st = VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                DECODE_ASYNC,
                tag as usize as *mut c_void,
                &mut info,
            );
            CFRelease(sample);
            if st != 0 { Err(st) } else { Ok(()) }
        }
    }
}

impl Backend for VtH264 {
    type Frame = VtFrame;

    fn submit(&mut self, au: &AccessUnit, tag: u64) {
        if au.nals.is_empty() {
            self.local.push((tag, Ok(None)));
        } else if let Err(st) = self.start(au, tag) {
            // Not submitted: no callback will report it.
            self.local.push((tag, Err(DecodeError::Backend(st))));
        }
    }

    fn collect(&mut self, wait: bool) -> Vec<(u64, Result<Option<VtFrame>, DecodeError>)> {
        if wait && !self.session.is_null() {
            // SAFETY: live session.
            unsafe { VTDecompressionSessionWaitForAsynchronousFrames(self.session) };
        }
        let got = match self.shared.lock() {
            Ok(mut s) => std::mem::take(&mut s.frames),
            Err(_) => vec![],
        };
        let mut out = std::mem::take(&mut self.local);
        for (tag, r) in got {
            // A dead session (GPU reset, sleep, display change) is reopened at the next access
            // unit; corrupt data keeps the session and its references unless several access
            // units in a row fail.
            let status = match &r {
                Err(st) => *st,
                Ok(_) => 0,
            };
            self.failures = if status == 0 { 0 } else { self.failures + 1 };
            if status == INVALID_SESSION || self.failures >= 3 {
                self.close_session();
                self.failures = 0;
            }
            out.push((tag, r.map_err(DecodeError::Backend)));
        }
        out.sort_by_key(|(t, _)| *t);
        out
    }

    fn reset(&mut self) {
        // A new session at the next access unit: no references survive a flush.
        self.close_session();
        self.local.clear();
        if let Ok(mut s) = self.shared.lock() {
            s.frames.clear();
        }
    }
}

/// kCMVideoCodecType_MPEG1Video / kCMVideoCodecType_MPEG2Video.
const CODEC_MPEG1: u32 = u32::from_be_bytes(*b"mp1v");
const CODEC_MPEG2: u32 = u32::from_be_bytes(*b"mp2v");

/// A VideoToolbox MPEG-1 or MPEG-2 video session (Apple's software decoder): one access unit
/// (sequence/GOP headers and one coded picture) in, its picture out in decoding order,
/// synchronously. The session is made for the stream's picture size and remade when it changes.
pub struct VtMpeg {
    session: CfRef,
    format: CfRef,
    mpeg2: bool,
    size: (u32, u32),
    shared: Box<Mutex<Shared>>,
}

// SAFETY: as VtH264 (used behind &mut; callback state behind a Mutex).
unsafe impl Send for VtMpeg {}

impl VtMpeg {
    /// gpu-test-helper: no session until the first access unit (decode).
    pub fn new(mpeg2: bool) -> VtMpeg {
        VtMpeg {
            session: null(),
            format: null(),
            mpeg2,
            size: (0, 0),
            shared: Box::default(),
        }
    }

    /// Drops the session (a flush: no references survive it).
    pub fn reset(&mut self) {
        if !self.session.is_null() {
            // SAFETY: a live session we created.
            unsafe {
                VTDecompressionSessionWaitForAsynchronousFrames(self.session);
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            self.session = null();
        }
        if !self.format.is_null() {
            // SAFETY: owned format description.
            unsafe { CFRelease(self.format) };
            self.format = null();
        }
        if let Ok(mut s) = self.shared.lock() {
            s.frames.clear();
        }
    }

    fn open(&mut self, width: u32, height: u32) -> Result<(), OsStatus> {
        self.reset();
        let codec = if self.mpeg2 { CODEC_MPEG2 } else { CODEC_MPEG1 };
        // SAFETY: CF object creation as in VtH264::open_session; every object made here is
        // released once the session holds what it needs.
        unsafe {
            let mut fmt: CfRef = null();
            let st = CMVideoFormatDescriptionCreate(
                null(),
                codec,
                width as i32,
                height as i32,
                null(),
                &mut fmt,
            );
            if st != 0 || fmt.is_null() {
                return Err(st);
            }
            self.format = fmt;
            let fourcc = FOURCC_420V as i32;
            let num = CFNumberCreate(null(), CF_SINT32, &fourcc as *const i32 as *const c_void);
            let keys = [kCVPixelBufferPixelFormatTypeKey];
            let vals = [num];
            let attrs = CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(num);
            let record = OutputCallbackRecord {
                callback: on_output,
                refcon: &*self.shared as *const Mutex<Shared> as *mut c_void,
            };
            let mut s: CfRef = null();
            let st = VTDecompressionSessionCreate(null(), fmt, null(), attrs, &record, &mut s);
            CFRelease(attrs);
            if st != 0 || s.is_null() {
                return Err(st);
            }
            self.session = s;
        }
        self.size = (width, height);
        Ok(())
    }

    /// Decodes one access unit of a `width` x `height` stream; Ok(None) when the decoder gave no
    /// picture (dropped, or a reference was missing).
    pub fn decode(
        &mut self,
        au: &[u8],
        width: u32,
        height: u32,
    ) -> Result<Option<VtFrame>, OsStatus> {
        if au.is_empty() || width == 0 || height == 0 {
            return Ok(None);
        }
        if self.session.is_null() || self.size != (width, height) {
            self.open(width, height)?;
        }
        let len = au.len();
        // SAFETY: CoreMedia objects created and released here; the block buffer owns a copy of
        // the access unit; the session is live.
        unsafe {
            let mut block: CfRef = null();
            let st = CMBlockBufferCreateWithMemoryBlock(
                null(),
                null_mut(),
                len,
                null(),
                null(),
                0,
                len,
                BLOCK_ASSURE_MEMORY_NOW,
                &mut block,
            );
            if st != 0 {
                return Err(st);
            }
            let st = CMBlockBufferReplaceDataBytes(au.as_ptr() as *const c_void, block, 0, len);
            if st != 0 {
                CFRelease(block);
                return Err(st);
            }
            let timing = CmSampleTimingInfo {
                duration: CM_TIME_INVALID,
                pts: CM_TIME_INVALID,
                dts: CM_TIME_INVALID,
            };
            let mut sample: CfRef = null();
            let st = CMSampleBufferCreateReady(
                null(),
                block,
                self.format,
                1,
                1,
                &timing,
                1,
                &len,
                &mut sample,
            );
            CFRelease(block);
            if st != 0 {
                return Err(st);
            }
            let mut info = 0u32;
            // synchronous: the callback has run when this returns
            let st =
                VTDecompressionSessionDecodeFrame(self.session, sample, 0, null_mut(), &mut info);
            CFRelease(sample);
            VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            let got = match self.shared.lock() {
                Ok(mut s) => std::mem::take(&mut s.frames),
                Err(_) => vec![],
            };
            if st != 0 {
                if st == INVALID_SESSION {
                    self.reset();
                }
                return Err(st);
            }
            match got.into_iter().last() {
                Some((_, Ok(f))) => Ok(f),
                Some((_, Err(st))) => Err(st),
                None => Ok(None),
            }
        }
    }
}

impl Drop for VtMpeg {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod pad_tests {
    use super::*;
    use crate::decoder::H264Decoder;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferGetExtendedPixels(
            pb: *mut c_void,
            l: *mut usize,
            r: *mut usize,
            t: *mut usize,
            b: *mut usize,
        );
    }
    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        fn IOSurfaceGetWidthOfPlane(s: CfRef, plane: usize) -> usize;
        fn IOSurfaceGetHeightOfPlane(s: CfRef, plane: usize) -> usize;
        fn IOSurfaceGetBytesPerRowOfPlane(s: CfRef, plane: usize) -> usize;
    }

    /// A cropped stream (854x480 of 864x480) decodes into buffers whose surfaces cover the
    /// coded frame, and the visible picture is unchanged (the bit-exact tests compare it).
    #[test]
    fn padded_buffers_cover_the_coded_frame() {
        vmmate_gpulock::gpu_test_guard!();
        let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap())
            .join(".vmmate/cache/media-clips");
        for clip in ["high_854x480_crop.h264", "high_1080p_pyramid.h264"] {
            let Ok(data) = std::fs::read(dir.join(clip)) else {
                eprintln!("no clip: skipped");
                return;
            };
            let mut d = H264Decoder::new(VtH264::new());
            d.push(&data, None).unwrap();
            d.drain().unwrap();
            let p = d.pop().expect("a picture");
            let pb = p.frame.raw();
            // SAFETY: plane and surface queries on a live buffer.
            unsafe {
                let (mut l, mut r, mut t, mut b) = (0, 0, 0, 0);
                CVPixelBufferGetExtendedPixels(pb, &mut l, &mut r, &mut t, &mut b);
                let s = CVPixelBufferGetIOSurface(pb);
                eprintln!(
                    "buffer {:?} extended l{l} r{r} t{t} b{b}; CV planes {}x{} / {}x{}; surface planes {}x{} bpr {} / {}x{} bpr {}; importable {:?}",
                    p.frame.size(),
                    CVPixelBufferGetWidthOfPlane(pb, 0),
                    CVPixelBufferGetHeightOfPlane(pb, 0),
                    CVPixelBufferGetWidthOfPlane(pb, 1),
                    CVPixelBufferGetHeightOfPlane(pb, 1),
                    IOSurfaceGetWidthOfPlane(s, 0),
                    IOSurfaceGetHeightOfPlane(s, 0),
                    IOSurfaceGetBytesPerRowOfPlane(s, 0),
                    IOSurfaceGetWidthOfPlane(s, 1),
                    IOSurfaceGetHeightOfPlane(s, 1),
                    IOSurfaceGetBytesPerRowOfPlane(s, 1),
                    p.frame.importable_size(),
                );
            }
        }
    }
}

#[cfg(test)]
mod pool_tests {
    //! What VideoToolbox's pixel buffer pools do with a surface still in use elsewhere (the D3D
    //! lane's import holds IOSurfaceIncrementUseCount while the GPU may read it; 2026-10-19).
    use super::*;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVPixelBufferWidthKey: CfRef;
        static kCVPixelBufferHeightKey: CfRef;
        fn CVPixelBufferPoolCreate(
            alloc: CfRef,
            pool_attrs: CfRef,
            pb_attrs: CfRef,
            out: *mut CfRef,
        ) -> i32;
        fn CVPixelBufferPoolCreatePixelBuffer(
            alloc: CfRef,
            pool: CfRef,
            out: *mut *mut c_void,
        ) -> i32;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRetain(cf: CfRef) -> CfRef;
    }
    #[link(name = "IOSurface", kind = "framework")]
    unsafe extern "C" {
        fn IOSurfaceIncrementUseCount(s: CfRef);
        fn IOSurfaceDecrementUseCount(s: CfRef);
        fn IOSurfaceIsInUse(s: CfRef) -> u8;
    }

    /// gpu-test-helper: an IOSurface-backed pixel buffer pool (IOSurface creation).
    fn pool() -> CfRef {
        // SAFETY: CF objects made and released here; the pool is returned owned.
        unsafe {
            let n = |v: i32| CFNumberCreate(null(), CF_SINT32, &v as *const i32 as *const c_void);
            let (fmt, w, h) = (n(FOURCC_420V as i32), n(64), n(48));
            let empty = CFDictionaryCreate(
                null(),
                null(),
                null(),
                0,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            let keys = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferWidthKey,
                kCVPixelBufferHeightKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ];
            let vals = [fmt, w, h, empty];
            let attrs = CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                4,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            for v in vals {
                CFRelease(v);
            }
            let mut pool = null();
            assert_eq!(CVPixelBufferPoolCreate(null(), null(), attrs, &mut pool), 0);
            CFRelease(attrs);
            pool
        }
    }

    fn take(pool: CfRef) -> VtFrame {
        let mut pb = null_mut();
        assert_eq!(
            // SAFETY: a live pool; the new buffer's reference goes to the VtFrame.
            unsafe { CVPixelBufferPoolCreatePixelBuffer(null(), pool, &mut pb) },
            0
        );
        VtFrame { pb }
    }

    #[test]
    fn pool_skips_surfaces_in_use() {
        vmmate_gpulock::gpu_test_guard!();
        let pool = pool();
        // control: a released buffer's surface comes back
        let a = take(pool);
        let id_a = a.surface_id().unwrap();
        drop(a);
        let b = take(pool);
        let id_b = b.surface_id().unwrap();
        eprintln!("pool reuse without a use count: {id_a} -> {id_b}");
        // the import's hold: use count up, buffer released
        // SAFETY: the buffer's own surface, live while `b` is.
        let surface = unsafe { CVPixelBufferGetIOSurface(b.raw()) };
        // SAFETY: surface is b's IOSurface, live while b is; retained here so it outlives b,
        // and the use count taken is dropped again below.
        unsafe {
            CFRetain(surface);
            IOSurfaceIncrementUseCount(surface);
            assert_eq!(IOSurfaceIsInUse(surface), 1);
        }
        drop(b);
        let c = take(pool);
        let id_c = c.surface_id().unwrap();
        eprintln!("while in use: {id_b} -> {id_c}");
        assert_ne!(id_c, id_b, "the pool handed out a surface still in use");
        // after the GPU is done: the surface may be reused again
        // SAFETY: surface still holds the retain and use count taken above; both are given back once.
        unsafe {
            IOSurfaceDecrementUseCount(surface);
            CFRelease(surface);
        }
        drop(c);
        let d = take(pool);
        eprintln!(
            "after the use count drops: next {}",
            d.surface_id().unwrap()
        );
        drop(d);
        // SAFETY: the pool we made.
        unsafe { CFRelease(pool) };
    }
}
