//! H.264 encoding on VideoToolbox (macOS): uncompressed frames in, an Annex B byte stream out
//! (parameter sets ahead of every key frame), for the H.264 encoder MFT. Written from Apple's SDK
//! headers (VideoToolbox VTCompressionSession, CoreMedia, CoreVideo).

use crate::color::{self, Format, Frame, FrameMut, Options};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

type CfRef = *const c_void;
type OsStatus = i32;

#[repr(C)]
#[derive(Clone, Copy)]
struct CmTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

const CM_TIME_INVALID: CmTime = CmTime {
    value: 0,
    timescale: 0,
    flags: 0,
    epoch: 0,
};

fn hns(t: i64) -> CmTime {
    CmTime {
        value: t,
        timescale: 10_000_000,
        flags: 1,
        epoch: 0,
    }
}

type OutputCallback = unsafe extern "C" fn(
    refcon: *mut c_void,
    frame_refcon: *mut c_void,
    status: OsStatus,
    info: u32,
    sample: CfRef,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    static kCFBooleanTrue: CfRef;
    static kCFBooleanFalse: CfRef;
    fn CFNumberCreate(alloc: CfRef, ty: isize, value: *const c_void) -> CfRef;
    fn CFDictionaryCreate(
        alloc: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        n: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> CfRef;
    fn CFDictionaryContainsKey(d: CfRef, key: CfRef) -> u8;
    fn CFArrayGetCount(a: CfRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CfRef, i: isize) -> CfRef;
    fn CFRelease(cf: CfRef);
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CfRef;
    fn CMSampleBufferGetDataBuffer(sb: CfRef) -> CfRef;
    fn CMSampleBufferGetFormatDescription(sb: CfRef) -> CfRef;
    fn CMSampleBufferGetPresentationTimeStamp(sb: CfRef) -> CmTime;
    fn CMSampleBufferGetDuration(sb: CfRef) -> CmTime;
    fn CMSampleBufferGetSampleAttachmentsArray(sb: CfRef, create: u8) -> CfRef;
    fn CMBlockBufferGetDataLength(b: CfRef) -> usize;
    fn CMBlockBufferCopyDataBytes(
        b: CfRef,
        offset: usize,
        len: usize,
        dst: *mut c_void,
    ) -> OsStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        fd: CfRef,
        index: usize,
        ptr: *mut *const u8,
        size: *mut usize,
        count: *mut usize,
        nal_header_len: *mut i32,
    ) -> OsStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CfRef;
    static kVTCompressionPropertyKey_ProfileLevel: CfRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CfRef;
    static kVTCompressionPropertyKey_AverageBitRate: CfRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CfRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CfRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CfRef;
    fn VTCompressionSessionCreate(
        alloc: CfRef,
        width: i32,
        height: i32,
        codec: u32,
        spec: CfRef,
        image_attrs: CfRef,
        data_alloc: CfRef,
        callback: OutputCallback,
        refcon: *mut c_void,
        out: *mut CfRef,
    ) -> OsStatus;
    fn VTSessionSetProperty(session: CfRef, key: CfRef, value: CfRef) -> OsStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: CfRef) -> OsStatus;
    fn VTCompressionSessionGetPixelBufferPool(session: CfRef) -> CfRef;
    fn VTCompressionSessionEncodeFrame(
        session: CfRef,
        image: *mut c_void,
        pts: CmTime,
        duration: CmTime,
        props: CfRef,
        frame_refcon: *mut c_void,
        info_out: *mut u32,
    ) -> OsStatus;
    fn VTCompressionSessionCompleteFrames(session: CfRef, until: CmTime) -> OsStatus;
    fn VTCompressionSessionInvalidate(session: CfRef);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CfRef;
    static kCVPixelBufferWidthKey: CfRef;
    static kCVPixelBufferHeightKey: CfRef;
    static kCVPixelBufferIOSurfacePropertiesKey: CfRef;
    fn CVPixelBufferPoolCreatePixelBuffer(alloc: CfRef, pool: CfRef, out: *mut *mut c_void) -> i32;
    fn CVPixelBufferRelease(pb: *mut c_void);
    fn CVPixelBufferLockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pb: *mut c_void, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddressOfPlane(pb: *mut c_void, plane: usize) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRowOfPlane(pb: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(pb: *mut c_void, plane: usize) -> usize;
    fn CVPixelBufferGetWidthOfPlane(pb: *mut c_void, plane: usize) -> usize;
}

const CF_SINT32: isize = 3;
const CF_DOUBLE: isize = 13;
const CODEC_H264: u32 = u32::from_be_bytes(*b"avc1");
const FOURCC_420V: u32 = u32::from_be_bytes(*b"420v");
/// kVTEncodeInfo_FrameDropped.
const INFO_FRAME_DROPPED: u32 = 1 << 1;

/// Largest frame accepted (H.264 level 6.2 allows 8192x4320; VideoToolbox's limit is below).
pub const MAX_DIMENSION: u32 = 8192;
/// Largest row stride accepted from a caller (four bytes per pixel at MAX_DIMENSION, padded).
pub const MAX_STRIDE: usize = 4 * MAX_DIMENSION as usize + 4096;

/// One encoded access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    pub time: i64,
    pub duration: i64,
    pub key: bool,
}

#[derive(Default)]
struct Shared {
    out: VecDeque<Packet>,
    failed: Option<OsStatus>,
    /// The latest key frame's parameter sets, Annex B (the sequence header).
    params: Vec<u8>,
}

/// Encoder settings.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: (u32, u32),
    pub bitrate: u32,
    /// Key frame every this many frames (0: VideoToolbox's default).
    pub gop: u32,
}

pub struct VtEncoder {
    session: CfRef,
    shared: Box<Mutex<Shared>>,
    settings: Settings,
    nv12: Vec<u8>,
    /// A frame was submitted: sequence_header() then never injects one.
    pushed: bool,
}

// SAFETY: the session is used from one thread at a time (&mut self); the callback state is
// behind a Mutex.
unsafe impl Send for VtEncoder {}

unsafe extern "C" fn on_encoded(
    refcon: *mut c_void,
    _frame: *mut c_void,
    status: OsStatus,
    info: u32,
    sample: CfRef,
) {
    // SAFETY: refcon is the encoder's Mutex<Shared>, alive until the session is invalidated.
    let shared = unsafe { &*(refcon as *const Mutex<Shared>) };
    let Ok(mut s) = shared.lock() else { return };
    if status != 0 {
        s.failed = Some(status);
        return;
    }
    if sample.is_null() || info & INFO_FRAME_DROPPED != 0 {
        return;
    }
    // SAFETY: a valid CMSampleBuffer for the duration of the callback.
    unsafe {
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample, 0);
        let key = attachments.is_null()
            || CFArrayGetCount(attachments) == 0
            || CFDictionaryContainsKey(
                CFArrayGetValueAtIndex(attachments, 0),
                kCMSampleAttachmentKey_NotSync,
            ) == 0;
        let block = CMSampleBufferGetDataBuffer(sample);
        if block.is_null() {
            return;
        }
        let len = CMBlockBufferGetDataLength(block);
        let mut avcc = vec![0u8; len];
        if CMBlockBufferCopyDataBytes(block, 0, len, avcc.as_mut_ptr() as *mut c_void) != 0 {
            return;
        }
        let mut data = Vec::with_capacity(len + 128);
        let mut nal_len = 4i32;
        if key {
            let fd = CMSampleBufferGetFormatDescription(sample);
            let (mut count, mut i) = (0usize, 0usize);
            loop {
                let (mut p, mut n) = (null(), 0usize);
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fd,
                    i,
                    &mut p,
                    &mut n,
                    &mut count,
                    &mut nal_len,
                ) != 0
                {
                    break;
                }
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(std::slice::from_raw_parts(p, n));
                i += 1;
                if i >= count {
                    break;
                }
            }
            s.params = data.clone();
        }
        // length-prefixed NAL units to Annex B
        let l = nal_len.clamp(1, 4) as usize;
        let mut p = 0;
        while p + l <= avcc.len() {
            let n = avcc[p..p + l]
                .iter()
                .fold(0usize, |a, &b| (a << 8) | b as usize);
            p += l;
            if n > avcc.len() - p {
                break;
            }
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend_from_slice(&avcc[p..p + n]);
            p += n;
        }
        let pts = CMSampleBufferGetPresentationTimeStamp(sample);
        let dur = CMSampleBufferGetDuration(sample);
        let to_hns = |t: CmTime| {
            if t.flags & 1 != 0 && t.timescale > 0 {
                (t.value as i128 * 10_000_000 / t.timescale as i128) as i64
            } else {
                0
            }
        };
        s.out.push_back(Packet {
            data,
            time: to_hns(pts),
            duration: to_hns(dur),
            key,
        });
    }
}

fn number(v: i32) -> CfRef {
    // SAFETY: a CFNumber from a local value.
    unsafe { CFNumberCreate(null(), CF_SINT32, &v as *const i32 as *const c_void) }
}

impl VtEncoder {
    /// gpu-test-helper: opens a VideoToolbox compression session (IOSurface-backed pixel buffers).
    pub fn new(settings: Settings) -> Result<VtEncoder, OsStatus> {
        let Settings { width, height, .. } = settings;
        if width == 0
            || height == 0
            || width > MAX_DIMENSION
            || height > MAX_DIMENSION
            || width % 2 != 0
            || height % 2 != 0
        {
            return Err(-1);
        }
        let shared: Box<Mutex<Shared>> = Box::default();
        let mut session: CfRef = null();
        // SAFETY: CF objects created for the call and released after; the callback refcon is the
        // boxed Mutex, which outlives the session (Drop invalidates the session first).
        unsafe {
            let (fmt, w, h) = (
                number(FOURCC_420V as i32),
                number(width as i32),
                number(height as i32),
            );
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
            let st = VTCompressionSessionCreate(
                null(),
                width as i32,
                height as i32,
                CODEC_H264,
                null(),
                attrs,
                null(),
                on_encoded,
                &*shared as *const Mutex<Shared> as *mut c_void,
                &mut session,
            );
            CFRelease(attrs);
            if st != 0 || session.is_null() {
                return Err(st);
            }
            VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_Main_AutoLevel,
            );
            // No B-frames: output order is input order, as the MFT hands samples back.
            VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse,
            );
            if settings.bitrate > 0 {
                let b = number(settings.bitrate.min(i32::MAX as u32) as i32);
                VTSessionSetProperty(session, kVTCompressionPropertyKey_AverageBitRate, b);
                CFRelease(b);
            }
            if settings.fps.0 > 0 && settings.fps.1 > 0 {
                // kCFNumberDoubleType: 30000/1001 stays 29.97, not 29.
                let fps = settings.fps.0 as f64 / settings.fps.1 as f64;
                let f = CFNumberCreate(null(), CF_DOUBLE, &fps as *const f64 as *const c_void);
                VTSessionSetProperty(session, kVTCompressionPropertyKey_ExpectedFrameRate, f);
                CFRelease(f);
            }
            if settings.gop > 0 {
                let g = number(settings.gop.min(i32::MAX as u32) as i32);
                VTSessionSetProperty(session, kVTCompressionPropertyKey_MaxKeyFrameInterval, g);
                CFRelease(g);
            }
            VTCompressionSessionPrepareToEncodeFrames(session);
        }
        Ok(VtEncoder {
            session,
            shared,
            settings,
            nv12: Vec::new(),
            pushed: false,
        })
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Encodes one frame (`src` in `format`, rows of `stride` bytes, negative: bottom-up).
    pub fn encode(
        &mut self,
        src: &[u8],
        format: Format,
        stride: isize,
        time: i64,
        duration: i64,
    ) -> Result<(), OsStatus> {
        let (w, h) = (self.settings.width as usize, self.settings.height as usize);
        self.pushed = true;
        // Caller-supplied stride: at least one row of the layout, at most MAX_STRIDE; the frame
        // must hold every row (color::convert checks the length against stride and height).
        let s = stride.unsigned_abs();
        if s < format.bpp() * w || s > MAX_STRIDE {
            return Err(-2);
        }
        // NV12 top-down is used as it is; any other layout is converted into a packed NV12 frame.
        let (nv12, ystride): (&[u8], usize) = if format == Format::Nv12 && stride > 0 {
            if src.len() < s * h + s * (h / 2) {
                return Err(-2);
            }
            (src, s)
        } else {
            self.nv12.resize(Format::Nv12.frame_size(w, h), 0);
            let input = Frame {
                data: src,
                format,
                width: w,
                height: h,
                stride,
            };
            let mut out = FrameMut {
                data: &mut self.nv12,
                format: Format::Nv12,
                width: w,
                height: h,
                stride: w as isize,
            };
            color::convert(&input, &mut out, &Options::default()).map_err(|_| -2)?;
            (&self.nv12, w)
        };
        // SAFETY: a pool buffer is locked while its planes are written within their reported
        // sizes, then handed to the session (which retains it) and released.
        unsafe {
            let pool = VTCompressionSessionGetPixelBufferPool(self.session);
            if pool.is_null() {
                return Err(-3);
            }
            let mut pb = null_mut();
            let st = CVPixelBufferPoolCreatePixelBuffer(null(), pool, &mut pb);
            if st != 0 || pb.is_null() {
                return Err(st);
            }
            if CVPixelBufferLockBaseAddress(pb, 0) != 0 {
                CVPixelBufferRelease(pb);
                return Err(-4);
            }
            let mut ok = true;
            for (plane, (off, rows)) in [(0usize, h), (ystride * h, h / 2)].into_iter().enumerate()
            {
                let base = CVPixelBufferGetBaseAddressOfPlane(pb, plane) as *mut u8;
                let stride = CVPixelBufferGetBytesPerRowOfPlane(pb, plane);
                let pw = CVPixelBufferGetWidthOfPlane(pb, plane) * if plane == 1 { 2 } else { 1 };
                let ph = CVPixelBufferGetHeightOfPlane(pb, plane);
                if base.is_null() || pw < w || ph < rows || stride < w {
                    ok = false;
                    break;
                }
                for r in 0..rows {
                    std::ptr::copy_nonoverlapping(
                        nv12.as_ptr().add(off + r * ystride),
                        base.add(r * stride),
                        w,
                    );
                }
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);
            if !ok {
                CVPixelBufferRelease(pb);
                return Err(-5);
            }
            let mut info = 0u32;
            let d = if duration > 0 {
                hns(duration)
            } else {
                CM_TIME_INVALID
            };
            let st = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                hns(time),
                d,
                null(),
                null_mut(),
                &mut info,
            );
            CVPixelBufferRelease(pb);
            if st != 0 {
                return Err(st);
            }
        }
        match self.shared.lock().ok().and_then(|mut s| s.failed.take()) {
            Some(st) => Err(st),
            None => Ok(()),
        }
    }

    /// Finishes every frame submitted (end of stream).
    pub fn drain(&mut self) {
        // SAFETY: live session.
        unsafe { VTCompressionSessionCompleteFrames(self.session, CM_TIME_INVALID) };
    }

    /// The next encoded access unit.
    pub fn pop(&mut self) -> Option<Packet> {
        self.shared.lock().ok()?.out.pop_front()
    }

    pub fn peek_len(&self) -> Option<(usize, i64, i64, bool)> {
        let s = self.shared.lock().ok()?;
        s.out
            .front()
            .map(|p| (p.data.len(), p.time, p.duration, p.key))
    }

    /// The stream's sequence header (SPS and PPS, Annex B) for MF_MT_MPEG_SEQUENCE_HEADER. VideoToolbox
    /// makes the parameter sets with the first frame: before one has been encoded, a mid-grey frame
    /// is encoded and its output dropped (so call this on an encoder kept for the purpose only).
    pub fn sequence_header(&mut self) -> Option<Vec<u8>> {
        let have = |e: &Self| {
            e.shared
                .lock()
                .ok()
                .map(|s| s.params.clone())
                .filter(|p| !p.is_empty())
        };
        if let Some(p) = have(self) {
            return Some(p);
        }
        // never inject a frame into a stream the caller is encoding (its next frames would
        // depend on a key frame it never received)
        if self.pushed {
            return None;
        }
        let (w, h) = (self.settings.width as usize, self.settings.height as usize);
        let mut grey = vec![128u8; Format::Nv12.frame_size(w, h)];
        grey[..w * h].fill(126);
        self.encode(&grey, Format::Nv12, w as isize, 0, 0).ok()?;
        self.drain();
        while self.pop().is_some() {}
        have(self)
    }

    pub fn queued(&self) -> usize {
        self.shared.lock().map(|s| s.out.len()).unwrap_or(0)
    }
}

impl Drop for VtEncoder {
    fn drop(&mut self) {
        // SAFETY: the session we created; invalidated (no more callbacks) before release.
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, CM_TIME_INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decoder::H264Decoder;
    use crate::vt::VtH264;

    /// A moving gradient, NV12.
    fn frame(w: usize, h: usize, t: usize) -> Vec<u8> {
        let mut f = vec![128u8; Format::Nv12.frame_size(w, h)];
        for y in 0..h {
            for x in 0..w {
                f[y * w + x] = ((x + y + 4 * t) % 220 + 16) as u8;
            }
        }
        f
    }

    #[test]
    fn encodes_frames_our_decoder_reads() {
        vmmate_gpulock::gpu_test_guard!();
        let (w, h) = (320, 240);
        let mut enc = VtEncoder::new(Settings {
            width: w as u32,
            height: h as u32,
            fps: (30, 1),
            bitrate: 2_000_000,
            gop: 15,
        })
        .expect("VideoToolbox H.264 encoder");
        let mut stream = Vec::new();
        let mut packets = 0;
        for t in 0..30 {
            enc.encode(
                &frame(w, h, t),
                Format::Nv12,
                w as isize,
                t as i64 * 333_333,
                333_333,
            )
            .unwrap();
            while let Some(p) = enc.pop() {
                assert!(packets > 0 || p.key, "the first packet is a key frame");
                stream.extend_from_slice(&p.data);
                packets += 1;
            }
        }
        enc.drain();
        while let Some(p) = enc.pop() {
            stream.extend_from_slice(&p.data);
            packets += 1;
        }
        assert_eq!(packets, 30);
        let mut dec = H264Decoder::new(VtH264::new());
        dec.push(&stream, None).unwrap();
        dec.drain().unwrap();
        let mut n = 0;
        while let Some(p) = dec.pop() {
            let y = p.frame.to_nv12(p.format.crop).unwrap();
            let src = frame(w, h, n);
            let mse: f64 = y[..w * h]
                .iter()
                .zip(&src[..w * h])
                .map(|(a, b)| (*a as f64 - *b as f64).powi(2))
                .sum::<f64>()
                / (w * h) as f64;
            let psnr = 10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10();
            assert!(psnr > 30.0, "frame {n}: PSNR {psnr:.1} dB");
            n += 1;
        }
        assert_eq!(n, 30);
    }

    /// The throw-away encoder's header is the one a real encoder with the same settings puts
    /// before its first key frame (what MF_MT_MPEG_SEQUENCE_HEADER promises).
    #[test]
    fn sequence_header_matches_the_stream() {
        vmmate_gpulock::gpu_test_guard!();
        let settings = Settings {
            width: 320,
            height: 240,
            fps: (30000, 1001),
            bitrate: 1_000_000,
            gop: 0,
        };
        let header = VtEncoder::new(settings)
            .unwrap()
            .sequence_header()
            .expect("header");
        // NAL types (nal_ref_idc varies: VideoToolbox writes 0x27/0x28)
        assert_eq!(
            (&header[..4], header[4] & 0x1f),
            (&[0u8, 0, 0, 1][..], 7),
            "SPS first"
        );
        assert!(
            header
                .windows(5)
                .any(|w| w[..4] == [0, 0, 0, 1] && w[4] & 0x1f == 8),
            "then PPS"
        );
        let mut enc = VtEncoder::new(settings).unwrap();
        enc.encode(&frame(320, 240, 0), Format::Nv12, 320, 0, 333_667)
            .unwrap();
        enc.drain();
        let first = enc.pop().expect("a key frame");
        assert!(first.key);
        assert!(
            first.data.starts_with(&header),
            "stream starts with the same parameter sets"
        );
    }

    /// A stream already being encoded never gets a frame injected for its header.
    #[test]
    fn no_header_injection_into_a_running_stream() {
        vmmate_gpulock::gpu_test_guard!();
        let settings = Settings {
            width: 64,
            height: 64,
            fps: (30, 1),
            bitrate: 0,
            gop: 0,
        };
        let mut enc = VtEncoder::new(settings).unwrap();
        // a refused frame still counts: nothing was produced, so no header exists yet
        assert!(enc.encode(&[0u8; 10], Format::Nv12, 64, 0, 0).is_err());
        assert_eq!(enc.sequence_header(), None);
        assert_eq!(enc.queued(), 0);
    }

    #[test]
    fn refuses_bad_sizes() {
        vmmate_gpulock::gpu_test_guard!();
        for (w, h) in [(0, 16), (16, 0), (9000, 16), (17, 16)] {
            assert!(
                VtEncoder::new(Settings {
                    width: w,
                    height: h,
                    fps: (30, 1),
                    bitrate: 0,
                    gop: 0
                })
                .is_err()
            );
        }
        let mut enc = VtEncoder::new(Settings {
            width: 64,
            height: 64,
            fps: (30, 1),
            bitrate: 0,
            gop: 0,
        })
        .unwrap();
        assert!(
            enc.encode(&[0u8; 10], Format::Nv12, 64, 0, 0).is_err(),
            "short frame refused"
        );
    }
}
