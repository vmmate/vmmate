//! The native side of [`crate::abi`]: decoders behind handles, called from the engine glue
//! (`vmmmedia.so`, one Wine unix call per [`abi::Call`]).

use crate::aac::AudioConfig;
use crate::abi::{self, Call, Format, Peek, Pop, Push};
use crate::at::{AtAac, AtOpus, Sample};
use crate::convert::{self, Layout, Target};
use crate::decoder::Picture;
use crate::decoder::{DecodeError, FrameFormat, H264Decoder};
use crate::h264::Stamp;
use crate::vidcodec::VideoCodec;
use crate::vt::{VtFrame, VtH264};
use crate::vtenc::{self, Settings, VtEncoder};
use crate::vtvideo::VtVideo;

type Decoder = H264Decoder<VtH264>;

/// The calls a video decoder handle answers: the H.264 decoder's, also made by HEVC, VP9 and
/// AV1 (`vtvideo`).
trait VideoDec: Send {
    fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Result<(), DecodeError>;
    fn drain(&mut self) -> Result<(), DecodeError>;
    fn flush(&mut self);
    fn set_low_latency(&mut self, on: bool);
    /// Pictures the hardware finished since the last call.
    fn poll(&mut self);
    /// Waits for the samples being decoded.
    fn wait(&mut self);
    fn peek(&self) -> Option<&Picture<VtFrame>>;
    fn pop(&mut self) -> Option<Picture<VtFrame>>;
    fn queued(&self) -> usize;
    fn format(&self) -> Option<FrameFormat>;
}

impl VideoDec for Decoder {
    fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Result<(), DecodeError> {
        H264Decoder::push(self, data, time)
    }
    fn drain(&mut self) -> Result<(), DecodeError> {
        H264Decoder::drain(self)
    }
    fn flush(&mut self) {
        H264Decoder::flush(self)
    }
    fn set_low_latency(&mut self, on: bool) {
        H264Decoder::set_low_latency(self, on)
    }
    fn poll(&mut self) {
        H264Decoder::poll(self)
    }
    fn wait(&mut self) {
        H264Decoder::wait(self)
    }
    fn peek(&self) -> Option<&Picture<VtFrame>> {
        H264Decoder::peek(self)
    }
    fn pop(&mut self) -> Option<Picture<VtFrame>> {
        H264Decoder::pop(self)
    }
    fn queued(&self) -> usize {
        H264Decoder::queued(self)
    }
    fn format(&self) -> Option<FrameFormat> {
        H264Decoder::format(self)
    }
}

impl VideoDec for VtVideo {
    fn push(&mut self, data: &[u8], time: Option<Stamp>) -> Result<(), DecodeError> {
        VtVideo::push(self, data, time)
    }
    fn drain(&mut self) -> Result<(), DecodeError> {
        VtVideo::drain(self)
    }
    fn flush(&mut self) {
        VtVideo::flush(self)
    }
    fn set_low_latency(&mut self, _: bool) {} // no reordering beyond the stream's own
    fn poll(&mut self) {}
    fn wait(&mut self) {} // synchronous
    fn peek(&self) -> Option<&Picture<VtFrame>> {
        VtVideo::peek(self)
    }
    fn pop(&mut self) -> Option<Picture<VtFrame>> {
        VtVideo::pop(self)
    }
    fn queued(&self) -> usize {
        VtVideo::queued(self)
    }
    fn format(&self) -> Option<FrameFormat> {
        VtVideo::format(self)
    }
}

/// An audio decoder handle: one packet (access unit) in, interleaved PCM out.
trait AudioDec: Send {
    fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> Result<usize, i32>;
    fn reset(&mut self);
}

impl AudioDec for AtAac {
    fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
        AtAac::decode(self, src, dst)
    }
    fn reset(&mut self) {
        AtAac::reset(self)
    }
}

impl AudioDec for crate::vorbis::Vorbis {
    fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
        crate::vorbis::Vorbis::decode(self, src, dst).ok_or(-50)
    }
    fn reset(&mut self) {
        crate::vorbis::Vorbis::reset(self)
    }
}

impl AudioDec for AtOpus {
    fn decode(&mut self, src: &[u8], dst: &mut [u8]) -> Result<usize, i32> {
        AtOpus::decode(self, src, dst)
    }
    fn reset(&mut self) {
        AtOpus::reset(self)
    }
}

/// What a handle owns.
enum Obj {
    Video(Box<dyn VideoDec>),
    Audio(Box<dyn AudioDec>),
    Enc(VtEncoder),
    Mpeg(Box<dyn MpegDec>),
}

/// Access units an encoder keeps ready before ENC_PUSH refuses more input (the MFT drains them
/// with ENC_POP; a caller that never does cannot grow the queue without bound).
const MAX_ENC_QUEUED: usize = 16;

fn format(f: &FrameFormat) -> Format {
    let (p, t, m) = f
        .colour
        .map(|(p, t, m)| (p as u32, t as u32, m as u32))
        .unwrap_or((2, 2, 2));
    let (rn, rd) = f.frame_rate.unwrap_or((0, 0));
    Format {
        coded_width: f.coded.0,
        coded_height: f.coded.1,
        crop_x: f.crop.0,
        crop_y: f.crop.1,
        crop_width: f.crop.2,
        crop_height: f.crop.3,
        sar_num: f.sar.0,
        sar_den: f.sar.1,
        rate_num: rn,
        rate_den: rd,
        full_range: f.full_range as u32,
        primaries: p,
        transfer: t,
        matrix: m,
        profile: f.profile_idc as u32,
        level: f.level_idc as u32,
    }
}

fn status(e: DecodeError) -> i32 {
    match e {
        DecodeError::Unsupported(_) => abi::E_UNSUPPORTED,
        DecodeError::Backend(_) => abi::E_BACKEND,
    }
}

/// Handles one call.
///
/// # Safety
/// `call` points to a valid [`Call`]; its `params` points to the structure its code names (or is
/// 0 where none is used) and every buffer it names is valid for its length; `handle` is 0 or a
/// handle CREATE_H264 returned and DESTROY has not released. The Windows side serialises calls
/// on one handle (the MFT's lock).
pub unsafe fn dispatch(call: &mut Call) {
    let t0 = profile().then(std::time::Instant::now);
    // SAFETY: dispatch's contract (call, its params and handle valid) is what dispatch_inner needs.
    call.status = unsafe { dispatch_inner(call) };
    if let Some(t0) = t0 {
        record(call.code, t0.elapsed());
    }
    if trace() {
        let extra = match call.code {
            abi::PEEK if call.params != 0 => {
                // SAFETY: the Peek dispatch_inner just filled (params non-null, checked), valid per dispatch's
                // contract.
                let p = unsafe { &*(call.params as *const Peek) };
                format!(
                    " avail {} queued {} {}x{}",
                    p.available, p.queued, p.format.coded_width, p.format.coded_height
                )
            }
            abi::PUSH if call.params != 0 => {
                // SAFETY: the Push dispatch_inner just read (params non-null, checked), valid per dispatch's contract.
                format!(" len {}", unsafe { &*(call.params as *const Push) }.len)
            }
            abi::POP if call.params != 0 => {
                // SAFETY: the Pop dispatch_inner just used (params non-null, checked), valid per dispatch's contract.
                let p = unsafe { &*(call.params as *const Pop) };
                format!(" dst_len {} pitch {} rows {}", p.dst_len, p.pitch, p.rows)
            }
            _ => String::new(),
        };
        eprintln!(
            "vmmate-media: call {} handle {:#x} -> {}{extra}",
            call.code, call.handle, call.status
        );
    }
}

/// VMMATE_MEDIA_PROFILE=1: time spent per call code, printed to stderr every 600 calls.
fn profile() -> bool {
    static P: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *P.get_or_init(|| std::env::var_os("VMMATE_MEDIA_PROFILE").is_some_and(|v| v != "0"))
}

fn record(code: u32, d: std::time::Duration) {
    static T: std::sync::Mutex<[(u64, u64); 16]> = std::sync::Mutex::new([(0, 0); 16]);
    let Ok(mut t) = T.lock() else { return };
    let i = (code as usize).min(15);
    t[i].0 += 1;
    t[i].1 += d.as_micros() as u64;
    let total: u64 = t.iter().map(|x| x.0).sum();
    if total.is_multiple_of(600) {
        let parts: Vec<String> = t
            .iter()
            .enumerate()
            .filter(|(_, x)| x.0 > 0)
            .map(|(c, x)| format!("{c}:{}x/{}ms", x.0, x.1 / 1000))
            .collect();
        eprintln!("vmmate-media profile: {}", parts.join(" "));
    }
}

/// VMMATE_MEDIA_TRACE=1: one stderr line per call (debugging the Windows side's sequence).
fn trace() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("VMMATE_MEDIA_TRACE").is_some_and(|v| v != "0"))
}

unsafe fn dispatch_inner(call: &mut Call) -> i32 {
    if matches!(
        call.code,
        abi::IMAGE_CAPS | abi::IMAGE_DECODE | abi::IMAGE_INFO
    ) {
        // SAFETY: params points to the structure the code names (dispatch's contract)
        return unsafe { crate::imageio::call(call.code, call.params) };
    }
    if call.code == abi::CREATE_H264 {
        // SAFETY: params is 0 (None) or points to the Create its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::Create).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION {
            return abi::E_ARGS;
        }
        call.handle =
            Box::into_raw(Box::new(Obj::Video(Box::new(Decoder::new(VtH264::new()))))) as u64;
        return abi::OK;
    }
    if call.code == abi::CREATE_VIDEO {
        // SAFETY: params is 0 (None) or points to the CreateVideo its code names (dispatch's
        // contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateVideo).as_ref() }) else {
            return abi::E_ARGS;
        };
        // codec 4 is unknown (E_ARGS below) without VMMATE_MEDIA_GAPS=1, as before A5
        if c.codec == abi::VIDEO_VP8 && crate::gaps() {
            if c.version != abi::VERSION {
                return abi::E_ARGS;
            }
            let d: Box<dyn MpegDec> = Box::new(crate::vp8dec::Vp8Decoder::new());
            call.handle = Box::into_raw(Box::new(Obj::Mpeg(d))) as u64;
            return abi::OK;
        }
        let Some(codec) = VideoCodec::from_u32(c.codec) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION
            || c.config_len > abi::MAX_VIDEO_CONFIG
            || (c.config == 0 && c.config_len != 0)
            || c.width > 16384
            || c.height > 16384
        {
            return abi::E_ARGS;
        }
        let config: &[u8] = if c.config_len == 0 {
            &[]
        } else {
            // SAFETY: the caller's buffer of config_len bytes (non-null, checked above).
            unsafe { std::slice::from_raw_parts(c.config as *const u8, c.config_len as usize) }
        };
        return match VtVideo::new(codec, config, (c.width, c.height)) {
            Ok(d) => {
                call.handle = Box::into_raw(Box::new(Obj::Video(Box::new(d)))) as u64;
                abi::OK
            }
            Err(e) => status(e),
        };
    }
    if call.code == abi::VIDEO_CAPS {
        // SAFETY: params is 0 (None) or points to a writable VideoCaps (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *mut abi::VideoCaps).as_mut() }) else {
            return abi::E_ARGS;
        };
        if c.codec == abi::VIDEO_VP8 && crate::gaps() {
            // software: no Apple VP8 decoder on any chip
            c.hardware = 0;
            c.decodes = 1;
            return abi::OK;
        }
        let Some(codec) = VideoCodec::from_u32(c.codec) else {
            return abi::E_ARGS;
        };
        let hw = crate::vtvideo::hardware(codec);
        c.hardware = hw as u32;
        // HEVC and VP9 always (VP9 through its supplemental decoder, HEVC also in software);
        // AV1 only on hardware
        c.decodes = (codec != VideoCodec::Av1 || hw) as u32;
        return abi::OK;
    }
    if call.code == abi::CREATE_AAC {
        // SAFETY: params is 0 (None) or points to the CreateAac its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateAac).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION
            || c.asc == 0
            || c.asc_len == 0
            || c.asc_len > 64
            || !(1..=8).contains(&c.channels)
        {
            return abi::E_ARGS;
        }
        // SAFETY: the caller's buffer of asc_len bytes.
        let asc = unsafe { std::slice::from_raw_parts(c.asc as *const u8, c.asc_len as usize) };
        let Some(config) = AudioConfig::parse(asc) else {
            return abi::E_UNSUPPORTED;
        };
        let sample = if c.sample == 1 {
            Sample::I16
        } else {
            Sample::F32
        };
        return match AtAac::new(&config, c.channels, sample) {
            Ok(d) => {
                call.handle = Box::into_raw(Box::new(Obj::Audio(Box::new(d)))) as u64;
                abi::OK
            }
            Err(_) => abi::E_UNSUPPORTED,
        };
    }
    if call.code == abi::CREATE_OPUS {
        // SAFETY: params is 0 (None) or points to the CreateOpus its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateOpus).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION
            || c.head == 0
            || c.head_len == 0
            || c.head_len > abi::MAX_OPUS_HEAD
            || !(1..=2).contains(&c.channels)
            || c.sample > 1
        {
            return abi::E_ARGS;
        }
        // SAFETY: the caller's buffer of head_len bytes.
        let head = unsafe { std::slice::from_raw_parts(c.head as *const u8, c.head_len as usize) };
        let Some(head) = crate::opus::Head::parse(head) else {
            return abi::E_UNSUPPORTED;
        };
        let sample = if c.sample == 1 {
            Sample::I16
        } else {
            Sample::F32
        };
        return match AtOpus::new(&head, c.channels, sample) {
            Ok(d) => {
                call.handle = Box::into_raw(Box::new(Obj::Audio(Box::new(d)))) as u64;
                abi::OK
            }
            Err(_) => abi::E_UNSUPPORTED,
        };
    }
    if call.code == abi::CREATE_VORBIS {
        // SAFETY: params is 0 (None) or points to the CreateOpus its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateOpus).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION
            || c.head == 0
            || c.head_len == 0
            || c.head_len > abi::MAX_VORBIS_PRIVATE
            || !(1..=2).contains(&c.channels)
            || c.sample > 1
        {
            return abi::E_ARGS;
        }
        // SAFETY: the caller's buffer of head_len bytes.
        let head = unsafe { std::slice::from_raw_parts(c.head as *const u8, c.head_len as usize) };
        return match crate::vorbis::Vorbis::new(head, c.channels, c.sample == 0) {
            Some(d) => {
                call.handle = Box::into_raw(Box::new(Obj::Audio(Box::new(d)))) as u64;
                abi::OK
            }
            None => abi::E_UNSUPPORTED,
        };
    }
    if call.code == abi::CREATE_MPEG_VIDEO {
        // SAFETY: params is 0 (None) or points to the CreateMpeg its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateMpeg).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION || c.mpeg2 > 1 {
            return abi::E_ARGS;
        }
        // MPEG-2 on the built-in decoder under VMMATE_MEDIA_GAPS=1, else VideoToolbox
        let d: Box<dyn MpegDec> = if c.mpeg2 == 1 && crate::gaps() {
            Box::new(crate::mpeg2dec::Mpeg2Decoder::new())
        } else {
            Box::new(crate::vtmpegdec::MpegDecoder::new(c.mpeg2 == 1))
        };
        call.handle = Box::into_raw(Box::new(Obj::Mpeg(d))) as u64;
        return abi::OK;
    }
    if call.code == abi::CREATE_H264_ENC {
        // SAFETY: params is 0 (None) or points to the CreateEnc its code names (dispatch's contract).
        let Some(c) = (unsafe { (call.params as *const abi::CreateEnc).as_ref() }) else {
            return abi::E_ARGS;
        };
        if c.version != abi::VERSION {
            return abi::E_ARGS;
        }
        let settings = Settings {
            width: c.width,
            height: c.height,
            fps: (c.rate_num, c.rate_den),
            bitrate: c.bitrate,
            gop: c.gop,
        };
        if c.width == 0
            || c.height == 0
            || c.width > vtenc::MAX_DIMENSION
            || c.height > vtenc::MAX_DIMENSION
            || c.width % 2 != 0
            || c.height % 2 != 0
        {
            return abi::E_ARGS;
        }
        return match VtEncoder::new(settings) {
            Ok(e) => {
                call.handle = Box::into_raw(Box::new(Obj::Enc(e))) as u64;
                abi::OK
            }
            Err(_) => abi::E_UNSUPPORTED,
        };
    }
    if call.code == abi::FRAME_ADOPTED {
        let Ok(mut t) = frames().lock() else {
            return abi::E_BACKEND;
        };
        return match t.map.get_mut(&call.params) {
            Some(f) if f.1 => {
                f.1 = false;
                abi::OK
            }
            _ => abi::E_ARGS,
        };
    }
    if call.code == abi::RETURN_USE {
        let Ok(mut t) = frames().lock() else {
            return abi::E_BACKEND;
        };
        return match t.map.get_mut(&call.params) {
            Some(f) if f.1 => {
                f.0.return_use();
                f.1 = false;
                abi::OK
            }
            _ => abi::E_ARGS,
        };
    }
    if call.code == abi::RELEASE_FRAME {
        // Frame handles are table keys, never pointers: a stale or forged one finds nothing.
        let released = frames()
            .lock()
            .ok()
            .and_then(|mut t| t.map.remove(&call.params));
        return if released.is_some() {
            abi::OK
        } else {
            abi::E_ARGS
        };
    }
    if call.code == abi::DESTROY {
        if call.handle == 0 {
            return abi::E_ARGS;
        }
        // SAFETY: the handle came from Box::into_raw in a CREATE call and is released once.
        drop(unsafe { Box::from_raw(call.handle as *mut Obj) });
        call.handle = 0;
        return abi::OK;
    }
    // SAFETY: handle is 0 (None) or a live Obj from Box::into_raw in a CREATE call (dispatch's
    // contract); calls on one handle are serialised, so this is the only reference.
    let Some(obj) = (unsafe { (call.handle as *mut Obj).as_mut() }) else {
        return abi::E_ARGS;
    };
    let dec = match obj {
        Obj::Video(d) => d,
        // SAFETY: params as dispatch's contract requires, passed on.
        Obj::Audio(a) => return unsafe { audio_call(a.as_mut(), call) },
        // SAFETY: params as dispatch's contract requires, passed on.
        Obj::Enc(e) => return unsafe { enc_call(e, call) },
        // SAFETY: params as dispatch's contract requires, passed on.
        Obj::Mpeg(m) => return unsafe { mpeg_call(m.as_mut(), call) },
    };
    match call.code {
        abi::PUSH => {
            // SAFETY: params is 0 (None) or points to a Push (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *const Push).as_ref() }) else {
                return abi::E_ARGS;
            };
            if p.data == 0 && p.len != 0 {
                return abi::E_ARGS;
            }
            let data: &[u8] = if p.len == 0 {
                &[]
            } else {
                // SAFETY: data is non-null here (checked above for len != 0) and the caller's buffer of len
                // bytes (dispatch's contract).
                unsafe { std::slice::from_raw_parts(p.data as *const u8, p.len as usize) }
            };
            let stamp = (p.has_time != 0).then_some(Stamp {
                time: p.time,
                duration: p.duration.max(0),
            });
            match dec.push(data, stamp) {
                Ok(()) => abi::OK,
                Err(e) => status(e),
            }
        }
        abi::DRAIN => match dec.drain() {
            Ok(()) => abi::OK,
            Err(e) => status(e),
        },
        abi::FLUSH => {
            dec.flush();
            abi::OK
        }
        abi::SET_LOW_LATENCY => {
            dec.set_low_latency(call.params != 0);
            abi::OK
        }
        abi::PEEK | abi::STREAM_FORMAT => {
            // SAFETY: params is 0 (None) or points to a writable Peek (dispatch's contract).
            let Some(out) = (unsafe { (call.params as *mut Peek).as_mut() }) else {
                return abi::E_ARGS;
            };
            let wait = out.wait != 0;
            *out = Peek::default();
            if call.code == abi::PEEK {
                // Frames the hardware finished since the last call.
                dec.poll();
                if wait && dec.peek().is_none() {
                    dec.wait();
                }
                out.queued = dec.queued() as u32;
                if let Some(p) = dec.peek() {
                    out.available = 1;
                    out.has_time = p.time.is_some() as u32;
                    out.time = p.time.map_or(0, |s| s.time);
                    out.duration = p.time.map_or(0, |s| s.duration);
                    out.format = format(&p.format);
                }
            } else if let Some(f) = dec.format() {
                out.available = 1;
                out.format = format(&f);
            }
            abi::OK
        }
        abi::PEEK_SURFACE => {
            // SAFETY: params is 0 (None) or points to a writable PopSurface (dispatch's contract).
            let Some(out) = (unsafe { (call.params as *mut abi::PopSurface).as_mut() }) else {
                return abi::E_ARGS;
            };
            *out = abi::PopSurface::default();
            let Some(pic) = dec.peek() else {
                return abi::E_NO_FRAME;
            };
            let Some(surface) = pic.frame.surface_id() else {
                return abi::E_UNSUPPORTED;
            };
            // what an import can cover (validated here: the executor would make a bad surface a
            // black texture without an error)
            let Some((w, h)) = pic.frame.importable_size() else {
                return abi::E_UNSUPPORTED;
            };
            let Ok(mut t) = frames().lock() else {
                return abi::E_BACKEND;
            };
            if t.map.len() >= abi::MAX_FRAMES {
                // the caller holds too many: it copies (POP) until it returns some
                return abi::E_UNSUPPORTED;
            }
            let crop = pic.format.crop;
            t.next += 1;
            let id = t.next;
            *out = abi::PopSurface {
                frame: id,
                surface,
                fourcc: pic.frame.pixel_format(),
                width: w,
                height: h,
                crop_x: crop.0,
                crop_y: crop.1,
                crop_width: crop.2,
                crop_height: crop.3,
            };
            let frame = pic.frame.clone();
            // the import's use (the D3D lane's contract); RETURN_USE gives it back on failure
            let used = frame.take_use();
            t.map.insert(id, (frame, used));
            abi::OK
        }
        abi::POP => {
            // SAFETY: params is 0 (None) or points to a Pop (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *const Pop).as_ref() }) else {
                return abi::E_ARGS;
            };
            let Some(pic) = dec.peek() else {
                return abi::E_NO_FRAME;
            };
            if p.dst == 0 {
                dec.pop();
                return abi::OK;
            }
            let Some(layout) = Layout::from_u32(p.layout) else {
                return abi::E_ARGS;
            };
            let dst =
                // SAFETY: dst is non-null (checked above) and the caller's writable buffer of dst_len bytes
                // (dispatch's contract); convert::write checks it holds the frame.
                unsafe { std::slice::from_raw_parts_mut(p.dst as *mut u8, p.dst_len as usize) };
            let r = pic.frame.with_planes(pic.format.crop, |planes| {
                convert::write(
                    planes,
                    Target {
                        dst,
                        layout,
                        pitch: p.pitch as usize,
                        rows: p.rows as usize,
                        x: p.x as usize,
                        y: p.y as usize,
                    },
                )
            });
            // The picture leaves the queue only once written (the caller may retry with a
            // correct buffer); a picture whose planes cannot be read at all is dropped.
            match r {
                Ok(Ok(())) => {
                    dec.pop();
                    abi::OK
                }
                Ok(Err(_)) => abi::E_ARGS,
                Err(_) => {
                    dec.pop();
                    abi::E_BACKEND
                }
            }
        }
        _ => abi::E_UNKNOWN_CALL,
    }
}

/// Pictures handed out by reference (POP_SURFACE), by handle.
struct Frames {
    next: u64,
    /// (the frame, whether it holds a surface use not yet adopted or returned)
    map: std::collections::HashMap<u64, (crate::vt::VtFrame, bool)>,
}

fn frames() -> &'static std::sync::Mutex<Frames> {
    static F: std::sync::OnceLock<std::sync::Mutex<Frames>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        std::sync::Mutex::new(Frames {
            next: 0,
            map: std::collections::HashMap::new(),
        })
    })
}

/// Largest access unit an MPEG video PUSH takes.
const MAX_MPEG_AU: u64 = crate::mpegvideo::MAX_AU as u64;

/// An MPEG video decoder handle: VideoToolbox's MPEG-1/MPEG-2 (vtmpegdec) or the built-in
/// MPEG-2 decoder (mpeg2dec).
/// A queued picture: width, height, frame rate and time.
type NextPicture = (u32, u32, Option<(u32, u32)>, Option<(i64, i64)>);

trait MpegDec: Send {
    fn push(&mut self, au: &[u8], time: Option<(i64, i64)>);
    fn drain(&mut self);
    fn flush(&mut self);
    fn queued(&self) -> usize;
    /// The next picture's (width, height, frame rate, time), both sizes even.
    fn next(&self) -> Option<NextPicture>;
    /// Writes the next picture; the outer Err: its frame cannot be read (it is dropped).
    fn write(&self, t: Target) -> Result<Result<(), &'static str>, &'static str>;
    fn pop(&mut self);
}

impl MpegDec for crate::vtmpegdec::MpegDecoder {
    fn push(&mut self, au: &[u8], time: Option<(i64, i64)>) {
        crate::vtmpegdec::MpegDecoder::push(self, au, time)
    }
    fn drain(&mut self) {
        crate::vtmpegdec::MpegDecoder::drain(self)
    }
    fn flush(&mut self) {
        crate::vtmpegdec::MpegDecoder::flush(self)
    }
    fn queued(&self) -> usize {
        crate::vtmpegdec::MpegDecoder::queued(self)
    }
    fn next(&self) -> Option<NextPicture> {
        self.peek().map(|p| (p.width, p.height, p.rate, p.time))
    }
    fn write(&self, t: Target) -> Result<Result<(), &'static str>, &'static str> {
        let Some(pic) = self.peek() else {
            return Err("no picture");
        };
        pic.frame
            .with_planes((0, 0, pic.width, pic.height), |planes| {
                convert::write(planes, t)
            })
    }
    fn pop(&mut self) {
        crate::vtmpegdec::MpegDecoder::pop(self);
    }
}

impl MpegDec for crate::vp8dec::Vp8Decoder {
    fn push(&mut self, au: &[u8], time: Option<(i64, i64)>) {
        crate::vp8dec::Vp8Decoder::push(self, au, time);
        // a picture under 2x2 has no 4:2:0 output: dropped so it cannot block the queue
        while self.peek().is_some_and(|f| f.width < 2 || f.height < 2) {
            Self::pop(self);
        }
    }
    fn drain(&mut self) {}
    fn flush(&mut self) {
        crate::vp8dec::Vp8Decoder::flush(self)
    }
    fn queued(&self) -> usize {
        crate::vp8dec::Vp8Decoder::queued(self)
    }
    fn next(&self) -> Option<NextPicture> {
        self.peek()
            .map(|f| (f.width & !1, f.height & !1, f.rate, f.time))
            .filter(|n| n.0 > 0 && n.1 > 0)
    }
    fn write(&self, t: Target) -> Result<Result<(), &'static str>, &'static str> {
        let Some(f) = self.peek() else {
            return Err("no picture");
        };
        let uv = f.nv12_uv();
        Ok(convert::write(&f.planes(&uv), t))
    }
    fn pop(&mut self) {
        crate::vp8dec::Vp8Decoder::pop(self);
    }
}

impl MpegDec for crate::mpeg2dec::Mpeg2Decoder {
    fn push(&mut self, au: &[u8], time: Option<(i64, i64)>) {
        crate::mpeg2dec::Mpeg2Decoder::push(self, au, time);
        // a picture under 2x2 has no 4:2:0 output: dropped so it cannot block the queue
        while self.peek().is_some_and(|f| f.width < 2 || f.height < 2) {
            Self::pop(self);
        }
    }
    fn drain(&mut self) {
        crate::mpeg2dec::Mpeg2Decoder::drain(self);
        // a picture under 2x2 has no 4:2:0 output: dropped so it cannot block the queue
        while self.peek().is_some_and(|f| f.width < 2 || f.height < 2) {
            Self::pop(self);
        }
    }
    fn flush(&mut self) {
        crate::mpeg2dec::Mpeg2Decoder::flush(self)
    }
    fn queued(&self) -> usize {
        crate::mpeg2dec::Mpeg2Decoder::queued(self)
    }
    fn next(&self) -> Option<NextPicture> {
        self.peek()
            .map(|f| (f.width & !1, f.height & !1, f.rate, f.time))
            .filter(|n| n.0 > 0 && n.1 > 0)
    }
    fn write(&self, t: Target) -> Result<Result<(), &'static str>, &'static str> {
        let Some(f) = self.peek() else {
            return Err("no picture");
        };
        let uv = f.nv12_uv();
        Ok(convert::write(&f.planes(&uv), t))
    }
    fn pop(&mut self) {
        crate::mpeg2dec::Mpeg2Decoder::pop(self);
    }
}

/// The calls an MPEG video decoder handle takes.
unsafe fn mpeg_call(dec: &mut dyn MpegDec, call: &mut Call) -> i32 {
    match call.code {
        abi::PUSH => {
            // SAFETY: params is 0 (None) or points to a Push (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *const Push).as_ref() }) else {
                return abi::E_ARGS;
            };
            if p.data == 0 || p.len == 0 || p.len > MAX_MPEG_AU {
                return abi::E_ARGS;
            }
            // SAFETY: the caller's buffer of len bytes.
            let data = unsafe { std::slice::from_raw_parts(p.data as *const u8, p.len as usize) };
            dec.push(
                data,
                (p.has_time != 0).then_some((p.time, p.duration.max(0))),
            );
            abi::OK
        }
        abi::DRAIN => {
            dec.drain();
            abi::OK
        }
        abi::FLUSH => {
            dec.flush();
            abi::OK
        }
        // the calls the VPx MFT makes (VP8, only under VMMATE_MEDIA_GAPS=1)
        abi::SET_LOW_LATENCY if crate::gaps() => abi::OK,
        abi::PEEK_SURFACE if crate::gaps() => abi::E_UNSUPPORTED,
        abi::PEEK | abi::STREAM_FORMAT if call.code == abi::PEEK || crate::gaps() => {
            // SAFETY: params is 0 (None) or points to a writable Peek (dispatch's contract).
            let Some(out) = (unsafe { (call.params as *mut Peek).as_mut() }) else {
                return abi::E_ARGS;
            };
            *out = Peek {
                queued: dec.queued() as u32,
                ..Default::default()
            };
            if let Some((width, height, rate, time)) = dec.next() {
                let (rn, rd) = rate.unwrap_or((0, 0));
                out.available = 1;
                out.has_time = time.is_some() as u32;
                out.time = time.map_or(0, |t| t.0);
                out.duration = time.map_or(0, |t| t.1);
                out.format = Format {
                    coded_width: width,
                    coded_height: height,
                    crop_width: width,
                    crop_height: height,
                    sar_num: 1,
                    sar_den: 1,
                    rate_num: rn,
                    rate_den: rd,
                    primaries: 2,
                    transfer: 2,
                    matrix: 2,
                    ..Default::default()
                };
            }
            abi::OK
        }
        abi::POP => {
            // SAFETY: params is 0 (None) or points to a Pop (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *const Pop).as_ref() }) else {
                return abi::E_ARGS;
            };
            if dec.next().is_none() {
                return abi::E_NO_FRAME;
            }
            if p.dst == 0 {
                dec.pop();
                return abi::OK;
            }
            let Some(layout) = Layout::from_u32(p.layout) else {
                return abi::E_ARGS;
            };
            // SAFETY: the caller's buffer of dst_len bytes; write checks it holds the frame.
            let dst =
                unsafe { std::slice::from_raw_parts_mut(p.dst as *mut u8, p.dst_len as usize) };
            let r = dec.write(Target {
                dst,
                layout,
                pitch: p.pitch as usize,
                rows: p.rows as usize,
                x: p.x as usize,
                y: p.y as usize,
            });
            match r {
                Ok(Ok(())) => {
                    dec.pop();
                    abi::OK
                }
                Ok(Err(_)) => abi::E_ARGS,
                Err(_) => {
                    dec.pop();
                    abi::E_BACKEND
                }
            }
        }
        _ => abi::E_UNKNOWN_CALL,
    }
}

/// The calls an audio decoder handle (AAC, Opus) takes.
unsafe fn audio_call(dec: &mut dyn AudioDec, call: &mut Call) -> i32 {
    match call.code {
        abi::FLUSH => {
            dec.reset();
            abi::OK
        }
        abi::AAC_DECODE => {
            // SAFETY: params is 0 (None) or points to a writable AacDecode (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *mut abi::AacDecode).as_mut() }) else {
                return abi::E_ARGS;
            };
            p.written = 0;
            if p.src == 0 || p.dst == 0 || p.src_len == 0 {
                return abi::E_ARGS;
            }
            // SAFETY: the caller's buffers of the given lengths.
            let (src, dst) = unsafe {
                (
                    std::slice::from_raw_parts(p.src as *const u8, p.src_len as usize),
                    std::slice::from_raw_parts_mut(p.dst as *mut u8, p.dst_len as usize),
                )
            };
            match dec.decode(src, dst) {
                Ok(n) => {
                    p.written = n as u64;
                    abi::OK
                }
                Err(_) => abi::E_BACKEND,
            }
        }
        _ => abi::E_UNKNOWN_CALL,
    }
}

/// The calls an H.264 encoder handle takes.
unsafe fn enc_call(enc: &mut VtEncoder, call: &mut Call) -> i32 {
    use crate::color::Format as F;
    match call.code {
        abi::ENC_PUSH => {
            // SAFETY: params is 0 (None) or points to an EncPush (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *const abi::EncPush).as_ref() }) else {
                return abi::E_ARGS;
            };
            let format = match p.layout {
                abi::ENC_NV12 => F::Nv12,
                abi::ENC_I420 => F::I420,
                abi::ENC_YV12 => F::Yv12,
                abi::ENC_YUY2 => F::Yuy2,
                _ => return abi::E_ARGS,
            };
            if p.data == 0 || p.len == 0 || p.stride.unsigned_abs() > vtenc::MAX_STRIDE as u64 {
                return abi::E_ARGS;
            }
            if enc.queued() >= MAX_ENC_QUEUED {
                return abi::E_ARGS;
            }
            // SAFETY: the caller's buffer of len bytes; encode checks it holds every row.
            let src = unsafe { std::slice::from_raw_parts(p.data as *const u8, p.len as usize) };
            match enc.encode(src, format, p.stride as isize, p.time, p.duration) {
                Ok(()) => abi::OK,
                Err(-2) => abi::E_ARGS,
                Err(_) => abi::E_BACKEND,
            }
        }
        abi::ENC_PEEK => {
            // SAFETY: params is 0 (None) or points to a writable EncPeek (dispatch's contract).
            let Some(out) = (unsafe { (call.params as *mut abi::EncPeek).as_mut() }) else {
                return abi::E_ARGS;
            };
            *out = abi::EncPeek {
                queued: enc.queued() as u32,
                ..Default::default()
            };
            if let Some((len, time, duration, key)) = enc.peek_len() {
                out.available = 1;
                out.len = len as u64;
                out.time = time;
                out.duration = duration;
                out.key = key as u32;
            }
            abi::OK
        }
        abi::ENC_POP => {
            // SAFETY: params is 0 (None) or points to a writable EncPop (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *mut abi::EncPop).as_mut() }) else {
                return abi::E_ARGS;
            };
            p.written = 0;
            let Some((len, ..)) = enc.peek_len() else {
                return abi::E_NO_FRAME;
            };
            if p.dst == 0 || (p.dst_len as usize) < len {
                return abi::E_ARGS;
            }
            let Some(packet) = enc.pop() else {
                return abi::E_NO_FRAME;
            };
            // SAFETY: the caller's buffer of dst_len >= len bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(packet.data.as_ptr(), p.dst as *mut u8, len);
            }
            p.written = len as u64;
            abi::OK
        }
        abi::ENC_SEQUENCE_HEADER => {
            // SAFETY: params is 0 (None) or points to a writable EncPop (dispatch's contract).
            let Some(p) = (unsafe { (call.params as *mut abi::EncPop).as_mut() }) else {
                return abi::E_ARGS;
            };
            p.written = 0;
            let Some(h) = enc.sequence_header() else {
                return abi::E_BACKEND;
            };
            if h.len() > abi::MAX_SEQUENCE_HEADER {
                return abi::E_UNSUPPORTED;
            }
            if p.dst == 0 || (p.dst_len as usize) < h.len() {
                return abi::E_ARGS;
            }
            // SAFETY: the caller's buffer of dst_len >= h.len() bytes.
            unsafe { std::ptr::copy_nonoverlapping(h.as_ptr(), p.dst as *mut u8, h.len()) };
            p.written = h.len() as u64;
            abi::OK
        }
        abi::DRAIN => {
            enc.drain();
            abi::OK
        }
        abi::FLUSH => {
            enc.drain();
            while enc.pop().is_some() {}
            abi::OK
        }
        _ => abi::E_UNKNOWN_CALL,
    }
}

/// The version of the C boundary the engine glue checks before using this library
/// (`engine/media/vmmate_media.h` VMMATE_MEDIA_ABI): the entry points' names and signatures and
/// the demultiplexer structures in `dmo.rs`. Bump both together.
/// 2 (media-mf lane, 2026-10-20): `vmmate_demux_mime`, stream kind 2 (audio with a complete
/// WAVEFORMATEX), AVI containers.
pub const GLUE_ABI: u32 = 2;

/// The boundary version (the glue loads this library at run time and refuses another version).
#[unsafe(no_mangle)]
pub extern "C" fn vmmate_media_abi_version() -> u32 {
    GLUE_ABI
}

/// The C entry the engine glue calls (from its Wine unix-call table, 64-bit and WoW64 alike).
///
/// # Safety
/// `call` is null or points to a [`Call`] as [`dispatch`] requires.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_media_unix_call(call: *mut Call) -> u32 {
    // SAFETY: call is null (None) or a valid, exclusive Call (this function's contract).
    match unsafe { call.as_mut() } {
        Some(c) => {
            // A panic must not unwind into Wine (panic = abort in release; tests unwind).
            // SAFETY: c meets dispatch's contract (this function's contract).
            unsafe { dispatch(c) };
            0
        }
        None => 0xC000_000D, // STATUS_INVALID_PARAMETER
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(code: u32, handle: u64, params: u64) -> Call {
        let mut c = Call {
            code,
            status: -1,
            handle,
            params,
        };
        // SAFETY: a local Call; the tests pass params pointing to live local structures (or 0) and
        // handles from CREATE calls not yet destroyed.
        unsafe { dispatch(&mut c) };
        c
    }

    #[test]
    fn lifecycle_and_bad_args() {
        // gpu-test-guard: cpu-only: the decoder's VideoToolbox session opens at an SPS (vt.rs
        // open_session); this test pushes an access-unit delimiter only
        let create = abi::Create {
            version: abi::VERSION,
            _pad: 0,
        };
        let c = call(abi::CREATE_H264, 0, &create as *const _ as u64);
        assert_eq!(c.status, abi::OK);
        let h = c.handle;
        assert_ne!(h, 0);
        assert_eq!(call(abi::PUSH, h, 0).status, abi::E_ARGS);
        let data = [0u8, 0, 1, 9, 0xf0];
        let push = Push {
            data: data.as_ptr() as u64,
            len: data.len() as u64,
            ..Default::default()
        };
        assert_eq!(call(abi::PUSH, h, &push as *const _ as u64).status, abi::OK);
        let mut peek = Peek::default();
        assert_eq!(
            call(abi::PEEK, h, &mut peek as *mut _ as u64).status,
            abi::OK
        );
        assert_eq!(peek.available, 0);
        let pop = Pop::default();
        assert_eq!(
            call(abi::POP, h, &pop as *const _ as u64).status,
            abi::E_NO_FRAME
        );
        assert_eq!(call(abi::DRAIN, h, 0).status, abi::OK);
        assert_eq!(call(abi::FLUSH, h, 0).status, abi::OK);
        assert_eq!(call(99, h, 0).status, abi::E_UNKNOWN_CALL);
        assert_eq!(call(abi::DESTROY, h, 0).status, abi::OK);
        let bad = abi::Create {
            version: 0,
            _pad: 0,
        };
        assert_eq!(
            call(abi::CREATE_H264, 0, &bad as *const _ as u64).status,
            abi::E_ARGS
        );
        assert_eq!(call(abi::PUSH, 0, 0).status, abi::E_ARGS);
    }

    /// Zero copy: a decoded picture handed out as its IOSurface plus a frame handle; handles are
    /// released once, and stale or forged ones are refused.
    #[test]
    fn pictures_by_surface() {
        vmmate_gpulock::gpu_test_guard!();
        // a short stream from the encoder
        let mut enc = VtEncoder::new(Settings {
            width: 64,
            height: 48,
            fps: (30, 1),
            bitrate: 0,
            gop: 0,
        })
        .unwrap();
        let frame = vec![90u8; 64 * 48 * 3 / 2];
        for t in 0..3 {
            enc.encode(&frame, crate::color::Format::Nv12, 64, t * 333_333, 333_333)
                .unwrap();
        }
        enc.drain();
        let mut stream = vec![];
        while let Some(p) = enc.pop() {
            stream.extend_from_slice(&p.data);
        }
        let create = abi::Create {
            version: abi::VERSION,
            _pad: 0,
        };
        let h = call(abi::CREATE_H264, 0, &create as *const _ as u64).handle;
        let push = Push {
            data: stream.as_ptr() as u64,
            len: stream.len() as u64,
            ..Default::default()
        };
        assert_eq!(call(abi::PUSH, h, &push as *const _ as u64).status, abi::OK);
        assert_eq!(call(abi::DRAIN, h, 0).status, abi::OK);
        let mut ps = abi::PopSurface::default();
        assert_eq!(call(abi::PEEK_SURFACE, h, 0).status, abi::E_ARGS);
        assert_eq!(
            call(abi::PEEK_SURFACE, h, &mut ps as *mut _ as u64).status,
            abi::OK
        );
        assert_ne!(ps.surface, 0);
        assert_ne!(ps.frame, 0);
        assert_eq!((ps.crop_width, ps.crop_height), (64, 48));
        assert!(ps.width >= 64 && ps.height >= 48);
        // the picture stays queued until POP removes it
        let mut peek = Peek::default();
        assert_eq!(
            call(abi::PEEK, h, &mut peek as *mut _ as u64).status,
            abi::OK
        );
        assert_eq!(peek.available, 1);
        let drop_it = Pop::default();
        assert_eq!(
            call(abi::POP, h, &drop_it as *const _ as u64).status,
            abi::OK
        );
        // the decoder can be destroyed while the frame lives
        assert_eq!(call(abi::DESTROY, h, 0).status, abi::OK);
        // an adopted use is never given back
        let mut ps2 = abi::PopSurface::default();
        let h2 = call(abi::CREATE_H264, 0, &create as *const _ as u64).handle;
        assert_eq!(
            call(abi::PUSH, h2, &push as *const _ as u64).status,
            abi::OK
        );
        assert_eq!(call(abi::DRAIN, h2, 0).status, abi::OK);
        assert_eq!(
            call(abi::PEEK_SURFACE, h2, &mut ps2 as *mut _ as u64).status,
            abi::OK
        );
        assert_eq!(call(abi::FRAME_ADOPTED, 0, ps2.frame).status, abi::OK);
        assert_eq!(
            call(abi::RETURN_USE, 0, ps2.frame).status,
            abi::E_ARGS,
            "adopted"
        );
        // (the test gives the adopted use back itself, standing in for the D3D executor)
        frames().lock().unwrap().map[&ps2.frame].0.return_use();
        assert_eq!(call(abi::RELEASE_FRAME, 0, ps2.frame).status, abi::OK);
        assert_eq!(call(abi::DESTROY, h2, 0).status, abi::OK);
        // a failed import gives the use back once
        assert_eq!(call(abi::RETURN_USE, 0, ps.frame).status, abi::OK);
        assert_eq!(
            call(abi::RETURN_USE, 0, ps.frame).status,
            abi::E_ARGS,
            "once"
        );
        assert_eq!(call(abi::RELEASE_FRAME, 0, ps.frame).status, abi::OK);
        assert_eq!(
            call(abi::RETURN_USE, 0, ps.frame).status,
            abi::E_ARGS,
            "after release"
        );
        assert_eq!(
            call(abi::RELEASE_FRAME, 0, ps.frame).status,
            abi::E_ARGS,
            "twice"
        );
        assert_eq!(
            call(abi::RELEASE_FRAME, 0, 0xdead_beef).status,
            abi::E_ARGS,
            "forged"
        );
    }

    #[test]
    fn encoder_calls() {
        vmmate_gpulock::gpu_test_guard!();
        let mut create = abi::CreateEnc {
            version: abi::VERSION,
            width: 9000,
            height: 64,
            rate_num: 30,
            rate_den: 1,
            ..Default::default()
        };
        assert_eq!(
            call(abi::CREATE_H264_ENC, 0, &create as *const _ as u64).status,
            abi::E_ARGS
        );
        create.width = 64;
        let c = call(abi::CREATE_H264_ENC, 0, &create as *const _ as u64);
        assert_eq!(c.status, abi::OK);
        let h = c.handle;
        let frame = vec![100u8; 64 * 64 * 3 / 2];
        let mut push = abi::EncPush {
            data: frame.as_ptr() as u64,
            len: frame.len() as u64 - 1,
            stride: 64,
            layout: abi::ENC_NV12,
            ..Default::default()
        };
        assert_eq!(
            call(abi::ENC_PUSH, h, &push as *const _ as u64).status,
            abi::E_ARGS,
            "short"
        );
        push.len += 1;
        push.stride = 1 << 40;
        assert_eq!(
            call(abi::ENC_PUSH, h, &push as *const _ as u64).status,
            abi::E_ARGS,
            "stride"
        );
        push.stride = 32;
        assert_eq!(
            call(abi::ENC_PUSH, h, &push as *const _ as u64).status,
            abi::E_ARGS,
            "narrow"
        );
        push.stride = 64;
        push.layout = 77;
        assert_eq!(
            call(abi::ENC_PUSH, h, &push as *const _ as u64).status,
            abi::E_ARGS,
            "layout"
        );
        push.layout = abi::ENC_NV12;
        assert_eq!(
            call(abi::ENC_PUSH, h, &push as *const _ as u64).status,
            abi::OK
        );
        assert_eq!(call(abi::DRAIN, h, 0).status, abi::OK);
        let mut peek = abi::EncPeek::default();
        assert_eq!(
            call(abi::ENC_PEEK, h, &mut peek as *mut _ as u64).status,
            abi::OK
        );
        assert_eq!((peek.available, peek.key), (1, 1));
        let mut buf = vec![0u8; peek.len as usize];
        let mut pop = abi::EncPop {
            dst: buf.as_mut_ptr() as u64,
            dst_len: peek.len - 1,
            written: 0,
        };
        assert_eq!(
            call(abi::ENC_POP, h, &mut pop as *mut _ as u64).status,
            abi::E_ARGS
        );
        pop.dst_len = peek.len;
        assert_eq!(
            call(abi::ENC_POP, h, &mut pop as *mut _ as u64).status,
            abi::OK
        );
        assert_eq!(pop.written, peek.len);
        assert_eq!(&buf[..4], &[0, 0, 0, 1]);
        assert_eq!(
            call(abi::ENC_POP, h, &mut pop as *mut _ as u64).status,
            abi::E_NO_FRAME
        );
        assert_eq!(call(abi::PEEK, h, 0).status, abi::E_UNKNOWN_CALL);
        assert_eq!(call(abi::DESTROY, h, 0).status, abi::OK);
    }
}
