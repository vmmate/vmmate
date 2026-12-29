//! The Windows side of [`crate::abi`]: calls into the engine's native media library through the
//! glue DLL `vmmmedia.dll` (`vmm_media_call`, one Wine unix call per call).

use crate::abi::{self, Call};
use std::sync::OnceLock;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_core::{s, w};

type CallFn = unsafe extern "C" fn(call: *mut Call) -> u32;

fn entry() -> Option<CallFn> {
    static ENTRY: OnceLock<Option<CallFn>> = OnceLock::new();
    *ENTRY.get_or_init(|| {
        // SAFETY: plain module/proc lookups; the signature is fixed by vmmmedia.spec.
        unsafe {
            let m = LoadLibraryW(w!("vmmmedia.dll")).ok()?;
            let p = GetProcAddress(m, s!("vmm_media_call"))?;
            Some(std::mem::transmute::<
                unsafe extern "system" fn() -> isize,
                CallFn,
            >(p))
        }
    })
}

/// Whether the engine has the native media library (else the classes refuse to be created).
pub fn available() -> bool {
    entry().is_some()
}

fn call(code: u32, handle: u64, params: u64) -> Call {
    let mut c = Call {
        code,
        status: abi::E_UNKNOWN_CALL,
        handle,
        params,
    };
    if let Some(f) = entry() {
        // SAFETY: c and the structure `params` points to live across the call.
        unsafe { f(&mut c) };
    }
    c
}

/// Whether this Mac can decode `codec` (abi::VIDEO_*: HEVC, VP9, AV1) through CREATE_VIDEO, asked
/// without making a decoder; false with an older native library.
pub fn video_decodes(codec: u32) -> bool {
    let mut p = abi::VideoCaps {
        codec,
        ..Default::default()
    };
    let c = call(abi::VIDEO_CAPS, 0, &mut p as *mut _ as usize as u64);
    c.status == abi::OK && p.decodes != 0
}

/// A native H.264 decoder (released on drop).
pub struct NativeDecoder {
    handle: u64,
}

// SAFETY: the handle is an opaque native pointer; calls on it are serialised by the owner's lock.
unsafe impl Send for NativeDecoder {}

impl NativeDecoder {
    pub fn new_h264() -> Option<NativeDecoder> {
        let p = abi::Create {
            version: abi::VERSION,
            _pad: 0,
        };
        let c = call(abi::CREATE_H264, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeDecoder { handle: c.handle })
    }

    /// An HEVC, VP9 or AV1 decoder on VideoToolbox (abi::CREATE_VIDEO, `codec` abi::VIDEO_*);
    /// None when this Mac cannot decode the codec or the native library is older.
    pub fn new_video(codec: u32, config: &[u8], size: (u32, u32)) -> Option<NativeDecoder> {
        let config = if config.len() as u64 <= abi::MAX_VIDEO_CONFIG {
            config
        } else {
            &[]
        };
        let p = abi::CreateVideo {
            version: abi::VERSION,
            codec,
            config: config.as_ptr() as usize as u64,
            config_len: config.len() as u64,
            width: size.0,
            height: size.1,
        };
        let c = call(abi::CREATE_VIDEO, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeDecoder { handle: c.handle })
    }

    /// An MPEG-1 (or MPEG-2) video decoder on VideoToolbox (abi::CREATE_MPEG_VIDEO); None when
    /// the engine's native library is older and does not have it.
    pub fn new_mpeg(mpeg2: bool) -> Option<NativeDecoder> {
        let p = abi::CreateMpeg {
            version: abi::VERSION,
            mpeg2: mpeg2 as u32,
        };
        let c = call(abi::CREATE_MPEG_VIDEO, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeDecoder { handle: c.handle })
    }

    /// Feeds Annex B bytes with the input sample's (time, duration), duration 0 when unknown.
    pub fn push(&mut self, data: &[u8], time: Option<(i64, i64)>) -> i32 {
        let p = abi::Push {
            data: data.as_ptr() as usize as u64,
            len: data.len() as u64,
            time: time.map_or(0, |t| t.0),
            duration: time.map_or(0, |t| t.1),
            has_time: time.is_some() as u32,
            _pad: 0,
        };
        call(abi::PUSH, self.handle, &p as *const _ as usize as u64).status
    }

    pub fn drain(&mut self) -> i32 {
        call(abi::DRAIN, self.handle, 0).status
    }

    pub fn flush(&mut self) {
        call(abi::FLUSH, self.handle, 0);
    }

    pub fn set_low_latency(&mut self, on: bool) {
        call(abi::SET_LOW_LATENCY, self.handle, on as u64);
    }

    /// The next picture's time and format, if one is ready.
    pub fn peek(&mut self) -> Option<abi::Peek> {
        let p = self.peek_wait(false);
        (p.available != 0).then_some(p)
    }

    /// PEEK's whole answer (`queued` too); `wait`: wait for the access units being decoded
    /// when no picture is ready yet.
    pub fn peek_wait(&mut self, wait: bool) -> abi::Peek {
        let mut p = abi::Peek {
            wait: wait as u32,
            ..Default::default()
        };
        let c = call(abi::PEEK, self.handle, &mut p as *mut _ as usize as u64);
        if c.status != abi::OK {
            p = abi::Peek::default();
        }
        p
    }

    /// A reference to the next picture's IOSurface (zero copy); the picture stays queued.
    pub fn peek_surface(&mut self) -> Option<abi::PopSurface> {
        let mut p = abi::PopSurface::default();
        let c = call(
            abi::PEEK_SURFACE,
            self.handle,
            &mut p as *mut _ as usize as u64,
        );
        (c.status == abi::OK && p.frame != 0 && p.surface != 0).then_some(p)
    }

    /// Writes the next picture into `dst` (or drops it when `dst` is None).
    pub fn pop(
        &mut self,
        dst: Option<&mut [u8]>,
        layout: u32,
        pitch: u32,
        rows: u32,
        x: u32,
        y: u32,
    ) -> i32 {
        let (ptr, len) = match dst {
            Some(d) => (d.as_mut_ptr() as usize as u64, d.len() as u64),
            None => (0, 0),
        };
        let p = abi::Pop {
            dst: ptr,
            dst_len: len,
            layout,
            pitch,
            rows,
            x,
            y,
            _pad: 0,
        };
        call(abi::POP, self.handle, &p as *const _ as usize as u64).status
    }
}

/// A native audio decoder, AAC or Opus (released on drop).
pub struct NativeAac {
    handle: u64,
}

// SAFETY: as NativeDecoder.
unsafe impl Send for NativeAac {}

impl NativeAac {
    /// A decoder for an AudioSpecificConfig, `channels` out, float32 or int16.
    pub fn new(asc: &[u8], channels: u32, float: bool) -> Option<NativeAac> {
        let p = abi::CreateAac {
            version: abi::VERSION,
            sample: if float { 0 } else { 1 },
            asc: asc.as_ptr() as usize as u64,
            asc_len: asc.len() as u64,
            channels,
            _pad: 0,
        };
        let c = call(abi::CREATE_AAC, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeAac { handle: c.handle })
    }

    /// An Opus decoder for an OpusHead, `channels` (1 or 2) out at 48 kHz, float32 or int16;
    /// it decodes one Opus packet per [`NativeAac::decode`].
    pub fn opus(head: &[u8], channels: u32, float: bool) -> Option<NativeAac> {
        let p = abi::CreateOpus {
            version: abi::VERSION,
            sample: if float { 0 } else { 1 },
            head: head.as_ptr() as usize as u64,
            head_len: head.len() as u64,
            channels,
            _pad: 0,
        };
        let c = call(abi::CREATE_OPUS, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeAac { handle: c.handle })
    }

    /// A Vorbis decoder for a Matroska CodecPrivate (the three headers), `channels` (1 or 2)
    /// out at the stream's rate, float32 or int16; one packet per [`NativeAac::decode`], which
    /// needs room for `crate::vorbis::Vorbis::max_output` (half a long block).
    pub fn vorbis(private: &[u8], channels: u32, float: bool) -> Option<NativeAac> {
        let p = abi::CreateOpus {
            version: abi::VERSION,
            sample: if float { 0 } else { 1 },
            head: private.as_ptr() as usize as u64,
            head_len: private.len() as u64,
            channels,
            _pad: 0,
        };
        let c = call(abi::CREATE_VORBIS, 0, &p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeAac { handle: c.handle })
    }

    /// Decodes one raw access unit into `dst`; the bytes written, or None on failure.
    pub fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> Option<usize> {
        let mut p = abi::AacDecode {
            src: src.as_ptr() as usize as u64,
            src_len: src.len() as u64,
            dst: dst.as_mut_ptr() as usize as u64,
            dst_len: dst.len() as u64,
            written: 0,
        };
        let c = call(
            abi::AAC_DECODE,
            self.handle,
            &mut p as *mut _ as usize as u64,
        );
        (c.status == abi::OK).then_some(p.written.min(dst.len() as u64) as usize)
    }

    pub fn flush(&mut self) {
        call(abi::FLUSH, self.handle, 0);
    }
}

/// A native H.264 encoder (released on drop).
pub struct NativeEncoder {
    handle: u64,
}

// SAFETY: as NativeDecoder.
unsafe impl Send for NativeEncoder {}

impl NativeEncoder {
    pub fn new(p: &abi::CreateEnc) -> Option<NativeEncoder> {
        let c = call(abi::CREATE_H264_ENC, 0, p as *const _ as usize as u64);
        (c.status == abi::OK && c.handle != 0).then_some(NativeEncoder { handle: c.handle })
    }

    /// Encodes one frame (`layout` abi::ENC_*, rows of `stride` bytes, negative: bottom-up).
    pub fn push(
        &mut self,
        data: &[u8],
        stride: isize,
        layout: u32,
        time: i64,
        duration: i64,
    ) -> i32 {
        let p = abi::EncPush {
            data: data.as_ptr() as usize as u64,
            len: data.len() as u64,
            stride: stride as i64,
            time,
            duration,
            layout,
            _pad: 0,
        };
        call(abi::ENC_PUSH, self.handle, &p as *const _ as usize as u64).status
    }

    /// The next access unit's size, time and kind, if one is ready (and how many are).
    pub fn peek(&mut self) -> abi::EncPeek {
        let mut p = abi::EncPeek::default();
        let c = call(abi::ENC_PEEK, self.handle, &mut p as *mut _ as usize as u64);
        if c.status != abi::OK {
            p = abi::EncPeek::default();
        }
        p
    }

    /// Copies the next access unit into `dst`; the bytes written.
    pub fn pop(&mut self, dst: &mut [u8]) -> Result<usize, i32> {
        let mut p = abi::EncPop {
            dst: dst.as_mut_ptr() as usize as u64,
            dst_len: dst.len() as u64,
            written: 0,
        };
        let c = call(abi::ENC_POP, self.handle, &mut p as *mut _ as usize as u64);
        if c.status == abi::OK {
            Ok(p.written.min(dst.len() as u64) as usize)
        } else {
            Err(c.status)
        }
    }

    pub fn drain(&mut self) {
        call(abi::DRAIN, self.handle, 0);
    }

    /// The sequence header (SPS and PPS, Annex B); encodes a frame on a fresh encoder.
    pub fn sequence_header(&mut self) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; abi::MAX_SEQUENCE_HEADER];
        let mut p = abi::EncPop {
            dst: buf.as_mut_ptr() as usize as u64,
            dst_len: buf.len() as u64,
            written: 0,
        };
        let c = call(
            abi::ENC_SEQUENCE_HEADER,
            self.handle,
            &mut p as *mut _ as usize as u64,
        );
        if c.status != abi::OK || p.written == 0 {
            return None;
        }
        buf.truncate((p.written as usize).min(abi::MAX_SEQUENCE_HEADER));
        Some(buf)
    }
}

impl Drop for NativeEncoder {
    fn drop(&mut self) {
        call(abi::DESTROY, self.handle, 0);
    }
}

impl Drop for NativeAac {
    fn drop(&mut self) {
        call(abi::DESTROY, self.handle, 0);
    }
}

impl Drop for NativeDecoder {
    fn drop(&mut self) {
        call(abi::DESTROY, self.handle, 0);
    }
}

/// Tells the native side a frame's surface use was adopted by a successful import (it then
/// refuses RETURN_USE for that frame).
pub fn frame_adopted(frame: u64) {
    call(abi::FRAME_ADOPTED, 0, frame);
}

/// Gives back the surface use `peek_surface` took, after a failed import.
pub fn return_use(frame: u64) {
    call(abi::RETURN_USE, 0, frame);
}

/// Releases a frame handle from `peek_surface` (its pixel buffer may then be reused).
pub fn release_frame(frame: u64) {
    call(abi::RELEASE_FRAME, 0, frame);
}

/// A WMV1/WMV2/MPEG-4 Part 2/WMA decoder of the engine's LGPL FFmpeg subset (released on drop).
/// The engine glue loads that backend on first use; without it, creation fails.
pub struct Ffdec {
    handle: u64,
}

// SAFETY: as NativeDecoder.
unsafe impl Send for Ffdec {}

impl Ffdec {
    pub fn new(p: &abi::ffdec::Create) -> Option<Ffdec> {
        let c = call(abi::ffdec::CREATE, 0, p as *const _ as usize as u64);
        (c.status == abi::ffdec::OK && c.handle != 0).then_some(Ffdec { handle: c.handle })
    }

    /// Feeds one packet with its (time, duration) in 100 ns, if known.
    pub fn push(&mut self, data: &[u8], time: Option<(i64, i64)>) -> i32 {
        let p = abi::ffdec::Push {
            data: data.as_ptr() as usize as u64,
            len: data.len() as u64,
            pts: time.map_or(0, |t| t.0),
            duration: time.map_or(0, |t| t.1),
            has_pts: time.is_some() as u32,
            _pad: 0,
        };
        call(
            abi::ffdec::PUSH,
            self.handle,
            &p as *const _ as usize as u64,
        )
        .status
    }

    /// End of stream: the frames the decoder still holds follow.
    pub fn drain(&mut self) {
        call(abi::ffdec::DRAIN, self.handle, 0);
    }

    pub fn flush(&mut self) {
        call(abi::ffdec::FLUSH, self.handle, 0);
    }

    /// The next decoded frame's description, if one is ready.
    pub fn peek(&mut self) -> Option<abi::ffdec::Peek> {
        let mut p = abi::ffdec::Peek::default();
        let c = call(
            abi::ffdec::PEEK,
            self.handle,
            &mut p as *mut _ as usize as u64,
        );
        (c.status == abi::ffdec::OK && p.available != 0).then_some(p)
    }

    /// Writes the next frame into `dst` (video: `layout` abi::ffdec::{NV12,I420,YV12} at
    /// `pitch`, `rows` lines; audio: interleaved samples) and drops it; None drops it unread.
    /// The bytes written.
    pub fn pop(
        &mut self,
        dst: Option<&mut [u8]>,
        layout: u32,
        pitch: u32,
        rows: u32,
    ) -> Result<usize, i32> {
        let (ptr, len) = match dst {
            Some(d) => (d.as_mut_ptr() as usize as u64, d.len() as u64),
            None => (0, 0),
        };
        let mut p = abi::ffdec::Pop {
            dst: ptr,
            dst_len: len,
            layout,
            pitch,
            rows,
            _pad: 0,
            written: 0,
        };
        let c = call(
            abi::ffdec::POP,
            self.handle,
            &mut p as *mut _ as usize as u64,
        );
        if c.status == abi::ffdec::OK {
            Ok(p.written.min(len) as usize)
        } else {
            Err(c.status)
        }
    }
}

impl Drop for Ffdec {
    fn drop(&mut self) {
        call(abi::ffdec::DESTROY, self.handle, 0);
    }
}
