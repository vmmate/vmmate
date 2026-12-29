//! HEVC, VP9 and AV1 decoding on VideoToolbox (macOS), behind `abi::CREATE_VIDEO`: one sample
//! (an access unit or a VP9/AV1 temporal unit) in, pictures out in display order with the stamp
//! of the sample they came from. Written from Apple's SDK headers.
//!
//! - HEVC: the input is Annex B (MFVideoFormat_HEVC). VPS/SPS/PPS seen in the stream make the
//!   format description (CMVideoFormatDescriptionCreateFromHEVCParameterSets); the other NAL
//!   units go to VideoToolbox length-prefixed. VideoToolbox returns pictures in decoding order
//!   (measured: kVTDecodeFrame_EnableTemporalProcessing does not reorder a synchronous session),
//!   so a buffer of the SPS's sps_max_num_reorder_pics puts them in display order by time.
//! - VP9: VideoToolbox's VP9 decoder is supplemental (VTRegisterSupplementalVideoDecoder-
//!   IfAvailable, hardware on every Apple silicon chip); the session takes a 'vpcC' extension,
//!   the caller's (MP4) or one built from the first key frame's header (WebM has none).
//! - AV1: hardware only (M3 and later; VTIsHardwareDecodeSupported says), with the stream's
//!   av1C as the 'av1C' extension; refused elsewhere (no software decoder in VideoToolbox).
//!
//! Decoding is synchronous apart from HEVC's delayed (reordered) output.

use crate::decoder::{DecodeError, FrameFormat, Picture};
use crate::h264::Stamp;
use crate::vidcodec::{self, VideoCodec};
use crate::vt::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;

const CODEC_HEVC: u32 = u32::from_be_bytes(*b"hvc1");
const CODEC_VP9: u32 = u32::from_be_bytes(*b"vp09");
const CODEC_AV1: u32 = u32::from_be_bytes(*b"av01");
/// kCFStringEncodingASCII.
const CF_ASCII: u32 = 0x0600;
/// Pictures kept for the caller (each holds a decoder surface); the oldest goes first. Room
/// for a whole display-order buffer (an SPS reorder depth is at most 16) released by `drain`
/// on top of the few the MFT lets wait, so only a caller that never pops loses pictures.
const MAX_OUT: usize = 8 + 16;
/// Parameter sets kept per kind, and the largest one (an SPS is tens of bytes).
const MAX_PARAMS: usize = 16;
const MAX_PARAM_BYTES: usize = 4096;
/// The largest sample pushed (a 16K intra picture stays below).
pub const MAX_SAMPLE: usize = 64 << 20;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFDataCreate(alloc: CfRef, bytes: *const u8, len: isize) -> CfRef;
    fn CFStringCreateWithCString(alloc: CfRef, s: *const std::ffi::c_char, encoding: u32) -> CfRef;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CfRef;
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        alloc: CfRef,
        count: usize,
        pointers: *const *const u8,
        sizes: *const usize,
        nal_header_length: i32,
        extensions: CfRef,
        out: *mut CfRef,
    ) -> OsStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    fn VTDecompressionSessionFinishDelayedFrames(session: CfRef) -> OsStatus;
    fn VTIsHardwareDecodeSupported(codec: u32) -> u8;
    fn VTRegisterSupplementalVideoDecoderIfAvailable(codec: u32);
}

fn register_vp9() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: a plain registration call (macOS 11+; the floor is newer).
    ONCE.call_once(|| unsafe { VTRegisterSupplementalVideoDecoderIfAvailable(CODEC_VP9) });
}

/// Whether VideoToolbox decodes `codec` in hardware on this Mac (VP9 after registering its
/// supplemental decoder). HEVC also has a software decoder; AV1 has none.
pub fn hardware(codec: VideoCodec) -> bool {
    let c = match codec {
        VideoCodec::Hevc => CODEC_HEVC,
        VideoCodec::Vp9 => {
            register_vp9();
            CODEC_VP9
        }
        VideoCodec::Av1 => CODEC_AV1,
    };
    // SAFETY: a query with a codec FOURCC.
    unsafe { VTIsHardwareDecodeSupported(c) != 0 }
}

/// A decoder for one stream.
pub struct VtVideo {
    codec: VideoCodec,
    session: CfRef,
    format: CfRef,
    shared: Box<Mutex<Shared>>,
    /// The configuration record from the media type (vpcC, av1C), if any.
    config: Vec<u8>,
    /// The frame size from the media type (AV1's format description; VP9 before a key frame).
    type_size: (u32, u32),
    /// HEVC parameter sets in force (VPS, SPS, PPS NAL units, in arrival order per kind).
    params: Vec<Vec<u8>>,
    /// The parameter sets or VP9 key frame setup the session was made for.
    made_for: Vec<u8>,
    full_range: bool,
    /// Samples in flight (tag, stamp), until their picture comes back.
    stamps: VecDeque<(u64, Option<Stamp>)>,
    next_tag: u64,
    out: VecDeque<Picture<VtFrame>>,
    /// Pictures waiting for their display turn (at most `depth`).
    held: Vec<Picture<VtFrame>>,
    depth: usize,
    /// The stream must restart at a key frame (start, flush, a failed session).
    need_key: bool,
    format_seen: Option<FrameFormat>,
    /// The last OSStatus a decode or session call failed with (diagnostics, the codec probe).
    last_error: Option<OsStatus>,
}

// SAFETY: as VtH264 (used behind &mut; callback state behind a Mutex).
unsafe impl Send for VtVideo {}

impl VtVideo {
    /// A decoder; `config`: MF_MT_USER_DATA's record (vpcC for VP9, required av1C for AV1; HEVC
    /// takes its parameter sets from the stream). Err when this Mac cannot decode the codec.
    pub fn new(codec: VideoCodec, config: &[u8], size: (u32, u32)) -> Result<VtVideo, DecodeError> {
        match codec {
            VideoCodec::Av1 if !vidcodec::av1c_ok(config) => {
                return Err(DecodeError::Unsupported("AV1 without an av1C record"));
            }
            VideoCodec::Av1 if !hardware(codec) => {
                return Err(DecodeError::Unsupported("no AV1 decoder on this Mac"));
            }
            VideoCodec::Av1 if size.0 == 0 || size.1 == 0 => {
                return Err(DecodeError::Unsupported("AV1 without a frame size"));
            }
            VideoCodec::Vp9 => register_vp9(),
            _ => {}
        }
        Ok(VtVideo {
            codec,
            session: null(),
            format: null(),
            shared: Box::default(),
            config: config.to_vec(),
            type_size: size,
            params: vec![],
            made_for: vec![],
            full_range: false,
            stamps: VecDeque::new(),
            next_tag: 1,
            out: VecDeque::new(),
            held: vec![],
            depth: 0,
            need_key: true,
            format_seen: None,
            last_error: None,
        })
    }

    fn close(&mut self) {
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
        self.stamps.clear();
        self.made_for.clear();
    }

    /// `{ SampleDescriptionExtensionAtoms: { atom: record } }` (caller releases).
    unsafe fn atoms(atom: &[u8; 5], record: &[u8]) -> CfRef {
        // SAFETY: CF object creation with valid buffers; intermediates released here.
        unsafe {
            let key = CFStringCreateWithCString(
                null(),
                atom.as_ptr() as *const std::ffi::c_char,
                CF_ASCII,
            );
            let data = CFDataCreate(null(), record.as_ptr(), record.len() as isize);
            let inner = CFDictionaryCreate(
                null(),
                [key].as_ptr(),
                [data].as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(key);
            CFRelease(data);
            let outer = CFDictionaryCreate(
                null(),
                [kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms].as_ptr(),
                [inner].as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(inner);
            outer
        }
    }

    /// Makes the format description (`self.format`) and the session for it.
    fn open(&mut self, width: u32, height: u32, record: &[u8]) -> Result<(), DecodeError> {
        self.close();
        // SAFETY: CoreMedia/VideoToolbox object creation as VtH264::open_session; every object
        // made here is released once the session holds what it needs.
        unsafe {
            let mut fmt: CfRef = null();
            let st = match self.codec {
                VideoCodec::Hevc => {
                    let ptrs: Vec<*const u8> = self.params.iter().map(|p| p.as_ptr()).collect();
                    let sizes: Vec<usize> = self.params.iter().map(Vec::len).collect();
                    CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                        null(),
                        ptrs.len(),
                        ptrs.as_ptr(),
                        sizes.as_ptr(),
                        4,
                        null(),
                        &mut fmt,
                    )
                }
                VideoCodec::Vp9 | VideoCodec::Av1 => {
                    let (codec, atom) = if self.codec == VideoCodec::Vp9 {
                        (CODEC_VP9, b"vpcC\0")
                    } else {
                        (CODEC_AV1, b"av1C\0")
                    };
                    let ext = Self::atoms(atom, record);
                    let st = CMVideoFormatDescriptionCreate(
                        null(),
                        codec,
                        width as i32,
                        height as i32,
                        ext,
                        &mut fmt,
                    );
                    CFRelease(ext);
                    st
                }
            };
            if st != 0 || fmt.is_null() {
                return Err(DecodeError::Backend(st));
            }
            self.format = fmt;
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
            let keys = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ];
            let vals = [num, empty, kCFBooleanTrue];
            let attrs = CFDictionaryCreate(
                null(),
                keys.as_ptr(),
                vals.as_ptr(),
                3,
                &kCFTypeDictionaryKeyCallBacks as *const c_void,
                &kCFTypeDictionaryValueCallBacks as *const c_void,
            );
            CFRelease(num);
            CFRelease(empty);
            let record = OutputCallbackRecord {
                callback: on_output,
                refcon: &*self.shared as *const Mutex<Shared> as *mut c_void,
            };
            let mut s: CfRef = null();
            let st = VTDecompressionSessionCreate(null(), fmt, null(), attrs, &record, &mut s);
            CFRelease(attrs);
            if st != 0 || s.is_null() {
                return Err(DecodeError::Backend(st));
            }
            self.session = s;
        }
        Ok(())
    }

    /// HEVC: collects parameter sets; returns the sample length-prefixed without them, and
    /// whether it holds an IRAP picture (a random access point).
    fn hevc_sample(&mut self, data: &[u8]) -> (Vec<u8>, bool) {
        let mut out = Vec::with_capacity(data.len() + 16);
        let mut irap = false;
        let mut fresh: Vec<Vec<u8>> = vec![];
        for nal in vidcodec::annexb_units(data) {
            let ty = vidcodec::hevc_type(nal);
            match ty {
                vidcodec::HEVC_VPS | vidcodec::HEVC_SPS | vidcodec::HEVC_PPS => {
                    if nal.len() <= MAX_PARAM_BYTES && fresh.len() < 3 * MAX_PARAMS {
                        fresh.push(nal.to_vec());
                    }
                }
                vidcodec::HEVC_AUD => {}
                _ => {
                    irap |= (16..=23).contains(&ty);
                    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    out.extend_from_slice(nal);
                }
            }
        }
        if !fresh.is_empty() {
            // a set replaces the one of its kind and ID (others stay: a stream may use SPS 0
            // and 1 and resend only one); IDs are bounded, so the list is too
            let key = |p: &[u8]| (vidcodec::hevc_type(p), vidcodec::hevc_param_id(p));
            for p in fresh {
                let k = key(&p);
                if k.1.is_none() {
                    continue; // does not parse: VideoToolbox would refuse it anyway
                }
                self.params.retain(|o| key(o) != k);
                self.params.push(p);
            }
            self.params.sort_by_key(|p| vidcodec::hevc_type(p));
            self.depth = self
                .params
                .iter()
                .filter(|p| vidcodec::hevc_type(p) == vidcodec::HEVC_SPS)
                .filter_map(|p| vidcodec::hevc_reorder_depth(p))
                .max()
                .unwrap_or(4) as usize;
        }
        (out, irap)
    }

    /// Decodes one sample. Samples before the first random access point (and after a flush)
    /// are dropped, as are samples the decoder rejects (the stream goes on).
    pub fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Result<(), DecodeError> {
        if data.is_empty() || data.len() > MAX_SAMPLE {
            return Ok(());
        }
        let (sample, key, setup, size) = match self.codec {
            VideoCodec::Hevc => {
                let (s, irap) = self.hevc_sample(data);
                let setup: Vec<u8> = self.params.concat();
                (s, irap, setup, (0, 0))
            }
            VideoCodec::Vp9 => {
                let h = vidcodec::vp9_header(data);
                let key = h.is_some_and(|h| h.key);
                let (setup, size) = match h.filter(|h| h.key) {
                    Some(h) => {
                        self.full_range = h.full_range;
                        // Built from the key frame, never taken from the media type: user data
                        // may be an MP4 vpcC or a Matroska CodecPrivate feature list (ID, length,
                        // value: also 12 bytes from 0x01), and the bitstream is authoritative.
                        (vidcodec::vpcc(&h), (h.width, h.height))
                    }
                    None => (self.made_for.clone(), (0, 0)),
                };
                (data.to_vec(), key, setup, size)
            }
            // av1C fixed by the type; a key frame is not detected here (the decoder conceals
            // a start without one), so the first sample starts the stream
            VideoCodec::Av1 => (data.to_vec(), true, self.config.clone(), self.type_size),
        };
        if sample.is_empty() || (self.need_key && !key) {
            return Ok(());
        }
        if self.codec == VideoCodec::Hevc && self.params.is_empty() {
            return Ok(());
        }
        if self.session.is_null() || (key && setup != self.made_for) {
            let (w, h) = if size.0 > 0 { size } else { self.type_size };
            if self.codec == VideoCodec::Vp9 && (w == 0 || h == 0) {
                return Ok(());
            }
            self.drain_session();
            if let Err(e) = self.open(w, h, &setup) {
                if let DecodeError::Backend(st) = e {
                    self.last_error = Some(st);
                }
                self.need_key = true;
                return match self.codec {
                    // a stream this Mac cannot decode at all: refuse the type
                    VideoCodec::Av1 => Err(DecodeError::Unsupported("AV1 session")),
                    _ => Err(e),
                };
            }
            self.made_for = setup;
        }
        self.need_key = false;
        let tag = self.next_tag;
        self.next_tag += 1;
        self.stamps.push_back((tag, time));
        if self.stamps.len() > 64 {
            self.stamps.pop_front(); // a decoder that never answers cannot grow this
        }
        let st = self.decode(&sample, tag, time, 0);
        if st != 0 {
            self.last_error = Some(st);
        }
        self.collect();
        if st == INVALID_SESSION {
            self.close();
            self.need_key = true;
        }
        Ok(())
    }

    fn decode(&mut self, sample: &[u8], tag: u64, time: Option<Stamp>, flags: u32) -> OsStatus {
        let len = sample.len();
        // SAFETY: CoreMedia objects created and released here; the block buffer owns a copy of
        // the sample; the session is live.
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
                return st;
            }
            let st = CMBlockBufferReplaceDataBytes(sample.as_ptr() as *const c_void, block, 0, len);
            if st != 0 {
                CFRelease(block);
                return st;
            }
            // the presentation time orders delayed (HEVC) output; the tag stands in when the
            // sample has none
            let pts = CmTime {
                value: time.map_or(tag as i64, |t| t.time),
                timescale: 10_000_000,
                flags: 1, // kCMTimeFlags_Valid
                epoch: 0,
            };
            let timing = CmSampleTimingInfo {
                duration: CM_TIME_INVALID,
                pts,
                dts: CM_TIME_INVALID,
            };
            let mut s: CfRef = null();
            let st = CMSampleBufferCreateReady(
                null(),
                block,
                self.format,
                1,
                1,
                &timing,
                1,
                &len,
                &mut s,
            );
            CFRelease(block);
            if st != 0 {
                return st;
            }
            let mut info = 0u32;
            let st = VTDecompressionSessionDecodeFrame(
                self.session,
                s,
                flags,
                tag as usize as *mut c_void,
                &mut info,
            );
            CFRelease(s);
            st
        }
    }

    /// Moves the pictures the callback produced to the output queue.
    fn collect(&mut self) {
        let got = match self.shared.lock() {
            Ok(mut s) => std::mem::take(&mut s.frames),
            Err(_) => vec![],
        };
        for (tag, r) in got {
            let stamp = match self.stamps.iter().position(|&(t, _)| t == tag) {
                Some(i) => self.stamps.remove(i).and_then(|s| s.1),
                None => None,
            };
            let Ok(Some(frame)) = r else { continue };
            let (w, h) = frame.size();
            let format = FrameFormat {
                coded: (w, h),
                crop: (0, 0, w & !1, h & !1),
                sar: (1, 1),
                full_range: self.full_range,
                colour: None,
                frame_rate: None,
                profile_idc: 0,
                level_idc: 0,
            };
            self.format_seen = Some(format.clone());
            self.held.push(Picture {
                frame,
                time: stamp,
                format,
            });
            while self.held.len() > self.depth {
                self.release_one();
            }
        }
    }

    /// The held picture shown first (earliest time; arrival order among equal or missing
    /// times) to the output queue.
    fn release_one(&mut self) {
        let key = |p: &Picture<VtFrame>| p.time.map_or(i64::MAX, |t| t.time);
        let Some(i) = (0..self.held.len()).min_by_key(|&i| (key(&self.held[i]), i)) else {
            return;
        };
        let p = self.held.remove(i);
        if self.out.len() >= MAX_OUT {
            self.out.pop_front();
        }
        self.out.push_back(p);
    }

    /// Delayed pictures out (end of stream or before a new session).
    fn drain_session(&mut self) {
        if !self.session.is_null() {
            // SAFETY: a live session.
            unsafe {
                VTDecompressionSessionFinishDelayedFrames(self.session);
                VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            }
            self.collect();
        }
    }

    pub fn drain(&mut self) -> Result<(), DecodeError> {
        self.drain_session();
        while !self.held.is_empty() {
            self.release_one();
        }
        Ok(())
    }

    /// Drops every picture and reference (seek); the next sample must be a key frame.
    pub fn flush(&mut self) {
        let params = std::mem::take(&mut self.params);
        self.close();
        self.params = params;
        self.out.clear();
        self.held.clear();
        self.need_key = true;
    }

    pub fn peek(&self) -> Option<&Picture<VtFrame>> {
        self.out.front()
    }

    pub fn pop(&mut self) -> Option<Picture<VtFrame>> {
        self.out.pop_front()
    }

    pub fn queued(&self) -> usize {
        self.out.len()
    }

    pub fn last_error(&self) -> Option<i32> {
        self.last_error
    }

    pub fn format(&self) -> Option<FrameFormat> {
        self.format_seen.clone()
    }
}

impl Drop for VtVideo {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parameter sets replace by kind and ID: resending SPS 1 keeps SPS 0 (no session is made;
    /// hevc_sample only collects).
    #[test]
    fn hevc_params_replace_by_id() {
        // no session is made, but scripts/check-gpu-guards.py resolves hevc_sample's Vec::push to
        // VideoDec::push (name-based): guarded like the module's other tests
        vmmate_gpulock::gpu_test_guard!();
        let mut v = VtVideo::new(VideoCodec::Hevc, &[], (0, 0)).unwrap();
        let sc = [0u8, 0, 0, 1];
        // VPS 0, PPS 0 (ue 1), PPS 1 (ue 010), then PPS 1 again with other contents
        let vps0 = [0x40u8, 0x01, 0x0c];
        let pps0 = [0x44u8, 0x01, 0b1000_0000];
        let pps1 = [0x44u8, 0x01, 0b0100_0000];
        let pps1b = [0x44u8, 0x01, 0b0101_0000];
        let au = [&sc[..], &vps0, &sc, &pps0, &sc, &pps1].concat();
        v.hevc_sample(&au);
        assert_eq!(v.params.len(), 3);
        v.hevc_sample(&[&sc[..], &pps1b].concat());
        assert_eq!(v.params.len(), 3);
        assert!(v.params.iter().any(|p| p[..] == pps0[..]), "PPS 0 kept");
        assert!(
            v.params.iter().any(|p| p[..] == pps1b[..]),
            "PPS 1 replaced"
        );
        assert!(!v.params.iter().any(|p| p[..] == pps1[..]));
    }
}
