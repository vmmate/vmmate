//! The decoding parser: what winegstreamer's `decodebin_parser` is to quartz (one DirectShow
//! filter that demultiplexes and decodes; MEDIATYPE_Stream in, uncompressed video and PCM out),
//! registered by the controller under the same class ID (`CLSID_decodebin_parser`, merit
//! MERIT_NORMAL - 1) so `IGraphBuilder::RenderFile` finds it for MP4 and Matroska/WebM files.
//! vmmate engines have no GStreamer; without this filter a DirectShow game's MP4/WebM cutscene
//! renders nothing.
//!
//! The filter object, pins, seeking and delivery threads are `com::dshow`'s (`dshow::DECODEBIN`);
//! this module adds the parse step (the file side is `crate::splitter::decodebin`; here each
//! stream's decoded types are set and streams this Mac cannot decode are dropped) and the
//! decoding delivery loop: H.264 / HEVC / VP9 / AV1 on the native library's VideoToolbox
//! decoders (pictures in display order, written as I420 and converted with `crate::color` to the
//! connected YV12/YUY2/UYVY/RGB layout, as `com::mpegdec` does), AAC and Opus on AudioToolbox
//! to 16-bit PCM. Streams that are not decoded here (MP3 in MP4) go through `dshow::deliver`.
//! Written from Microsoft's DirectShow documentation; Wine's quartz tests are the oracle for the
//! shared filter, the cutscene panel's DirectShow probe for the decoding.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::S_FALSE;
use windows::Win32::Media::DirectShow::{
    IMediaSample_Vtbl, IMemAllocator_Vtbl, IMemInputPin_Vtbl, IPin_Vtbl,
};
use windows_core::{BOOL, GUID};

use super::dsbase::{Com, mt_delete, mt_read};
use super::dshow::{Seek, sync_read};
use super::native::{self, Ffdec, NativeAac, NativeDecoder};
use super::wmtypes;
use crate::color::{self, Format, Frame, FrameMut, Matrix, Options};
use crate::convert::Layout;
use crate::mp4::{Codec, Source};
use crate::splitter::raw::{OutFormat, out_format, raw_video_types};
use crate::splitter::{
    self, FORMAT_WAVEFORMATEX, MEDIATYPE_AUDIO, MediaType, Parsed, Stream, fourcc_guid,
};

/// winegstreamer's `decodebin_parser` (winegstreamer_classes.idl).
pub const CLSID_DECODEBIN_PARSER: GUID = GUID::from_u128(0xf9d8d64e_a144_47dc_8ee0_f53498372c29);

/// The largest picture side the decoding parser offers: the uncompressed types' own limit
/// (`splitter::raw`), so a stream it would offer no type for is dropped at connect and no larger
/// picture is ever copied.
const MAX_SIDE: u32 = crate::mpegvideo::MAX_SIDE;
/// Decoded audio per packet at most: AAC 2048 frames (HE-AAC), Opus 5760 (120 ms); 16-bit, at
/// most two channels.
const AAC_MAX_FRAMES: u32 = 2048;

fn video_codec(c: &Codec) -> Option<(u32, u32, u32)> {
    // (abi codec or 0 for H.264, width, height)
    match c {
        Codec::H264 { width, height, .. } => Some((0, *width, *height)),
        Codec::Hevc { width, height, .. } => Some((crate::abi::VIDEO_HEVC, *width, *height)),
        Codec::Video {
            format,
            width,
            height,
            ..
        } => {
            let k = if *format == u32::from_le_bytes(*b"VP90") {
                crate::abi::VIDEO_VP9
            } else if *format == u32::from_le_bytes(*b"AV01") {
                crate::abi::VIDEO_AV1
            } else if *format == u32::from_le_bytes(*b"VP80") && crate::gaps() {
                crate::abi::VIDEO_VP8
            } else {
                return None;
            };
            Some((k, *width, *height))
        }
        _ => None,
    }
}

/// WMV1/WMV2 and MPEG-4 Part 2 video (an AVI file's stream, or MP4's 'mp4v') for the FFmpeg
/// subset's decoders, behind the gaps switch: (ffdec codec, width, height).
fn ff_codec(c: &Codec) -> Option<(u32, u32, u32)> {
    if !crate::gaps() {
        return None;
    }
    match c {
        Codec::Video {
            format,
            width,
            height,
            ..
        } if splitter::is_mpeg4(*format) => Some((crate::abi::ffdec::MPEG4, *width, *height)),
        Codec::Video {
            format,
            width,
            height,
            ..
        } => wmtypes::wmv_codec(&wmtypes::fourcc(*format)).map(|k| (k, *width, *height)),
        Codec::Mp4v { width, height, .. } => Some((crate::abi::ffdec::MPEG4, *width, *height)),
        _ => None,
    }
}

fn new_ffdec(codec: u32, c: &Codec, (width, height): (u32, u32)) -> Option<Ffdec> {
    let extra: &[u8] = match c {
        Codec::Video { extra, .. } => extra,
        Codec::Mp4v { config, .. } => config,
        _ => &[],
    };
    Ffdec::new(&crate::abi::ffdec::Create {
        version: crate::abi::ffdec::VERSION,
        codec,
        width,
        height,
        extra: extra.as_ptr() as usize as u64,
        extra_len: extra.len() as u64,
        ..Default::default()
    })
}

/// A video stream's decoder: the native library's, or the FFmpeg subset's (WMV1/WMV2, MPEG-4
/// Part 2).
enum VideoDec {
    Native(NativeDecoder),
    /// With a reorderer for decode-order times (an AVI file's stream).
    Ff(Ffdec, Option<splitter::Reorder>),
}

/// The next picture: its even size, time if known, matrix and range.
struct Pic {
    pw: usize,
    ph: usize,
    time: Option<i64>,
    matrix: Matrix,
    limited: bool,
}

impl VideoDec {
    fn push(&mut self, data: &[u8], time: (i64, i64)) {
        match self {
            VideoDec::Native(d) => {
                d.push(data, Some(time));
            }
            VideoDec::Ff(d, r) => {
                // a packet the decoder refused gives no picture, so its time is not kept
                let st = d.push(data, Some(time));
                if let Some(r) = r.as_mut().filter(|_| st == crate::abi::ffdec::OK) {
                    r.push(data.len(), time.0);
                }
            }
        }
    }

    fn drain(&mut self) {
        match self {
            VideoDec::Native(d) => {
                d.drain();
            }
            VideoDec::Ff(d, _) => d.drain(),
        }
    }

    fn peek(&mut self) -> Option<Pic> {
        // written and converted at the even size covering the picture (4:2:0 needs even
        // sides; an odd 853x480 picture would otherwise fail the conversion); the copy is
        // cropped to the picture again by the conversion's rectangles
        let even = |x: u32| (x as usize + 1) & !1;
        match self {
            VideoDec::Native(d) => {
                let pk = d.peek_wait(true);
                if pk.available == 0 {
                    return None;
                }
                let ph = even(pk.format.crop_height);
                Some(Pic {
                    pw: even(pk.format.crop_width),
                    ph,
                    time: (pk.has_time != 0).then_some(pk.time),
                    matrix: if pk.format.matrix == 1 || (pk.format.matrix == 2 && ph >= 720) {
                        Matrix::Bt709
                    } else {
                        Matrix::Bt601
                    },
                    limited: pk.format.full_range == 0,
                })
            }
            VideoDec::Ff(d, r) => d.peek().map(|p| Pic {
                pw: even(p.width),
                ph: even(p.height),
                time: match r {
                    Some(r) => r.next((p.has_pts != 0).then_some(p.pts), p.reorder != 0),
                    None => (p.has_pts != 0).then_some(p.pts),
                },
                matrix: Matrix::Bt601,
                limited: true,
            }),
        }
    }

    fn skip(&mut self) {
        match self {
            VideoDec::Native(d) => {
                d.pop(None, 0, 0, 0, 0, 0);
            }
            VideoDec::Ff(d, r) => {
                let _ = d.pop(None, 0, 0, 0);
                if let Some(r) = r {
                    r.take();
                }
            }
        }
    }

    /// Writes the next picture as I420 at pw x ph; false when it could not be read.
    fn write_i420(&mut self, dst: &mut [u8], pw: usize, ph: usize) -> bool {
        match self {
            VideoDec::Native(d) => {
                let st = d.pop(Some(dst), Layout::Iyuv as u32, pw as u32, ph as u32, 0, 0);
                if st != crate::abi::OK
                    && st != crate::abi::E_BACKEND
                    && st != crate::abi::E_NO_FRAME
                {
                    d.pop(None, 0, 0, 0, 0, 0);
                }
                st == crate::abi::OK
            }
            VideoDec::Ff(d, r) => {
                let ok = d
                    .pop(Some(dst), crate::abi::ffdec::I420, pw as u32, ph as u32)
                    .is_ok();
                // ffdec keeps a frame it refuses (E_ARGS): dropped so the loop cannot spin on it
                if !ok {
                    let _ = d.pop(None, 0, 0, 0);
                }
                if let Some(r) = r {
                    r.take();
                }
                ok
            }
        }
    }
}

/// An audio codec the decoding parser decodes (besides AAC).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Audio {
    Aac,
    Opus,
    Vorbis,
}

fn audio_kind(c: &Codec) -> Option<Audio> {
    match c {
        Codec::Aac { .. } => Some(Audio::Aac),
        Codec::Audio { wfx } if wfx.len() > 18 => match u16::from_le_bytes([wfx[0], wfx[1]]) {
            crate::mkv::WAVE_FORMAT_OPUS => Some(Audio::Opus),
            crate::mkv::WAVE_FORMAT_VORBIS => Some(Audio::Vorbis),
            _ => None,
        },
        _ => None,
    }
}

/// PCM output of a decoded audio stream: (channels, rate, frames per packet at most).
fn audio_out(c: &Codec) -> Option<(u32, u32, u32)> {
    match (c, audio_kind(c)?) {
        (
            Codec::Aac {
                config, channels, ..
            },
            _,
        ) => Some(((*channels).clamp(1, 2), config.sample_rate, AAC_MAX_FRAMES)),
        (Codec::Audio { wfx }, Audio::Vorbis) => {
            let (ch, rate) = crate::vorbis::stream_layout(&wfx[18..])?;
            Some((ch.min(2), rate, crate::vorbis::MAX_PACKET_FRAMES))
        }
        (Codec::Audio { wfx }, _) => {
            let h = crate::opus::Head::parse(&wfx[18..])?;
            Some((
                h.channels as u32,
                crate::opus::RATE,
                crate::opus::MAX_PACKET_FRAMES,
            ))
        }
        _ => None,
    }
}

/// WAVEFORMATEX for 16-bit PCM.
fn pcm_type(channels: u32, rate: u32) -> MediaType {
    let align = channels * 2;
    let mut f = Vec::with_capacity(18);
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&(channels as u16).to_le_bytes());
    f.extend_from_slice(&rate.to_le_bytes());
    f.extend_from_slice(&(rate * align).to_le_bytes());
    f.extend_from_slice(&(align as u16).to_le_bytes());
    f.extend_from_slice(&16u16.to_le_bytes());
    f.extend_from_slice(&0u16.to_le_bytes());
    MediaType {
        major: MEDIATYPE_AUDIO,
        sub: fourcc_guid(1),
        fixed: true,
        temporal: false,
        sample_size: align,
        format_type: FORMAT_WAVEFORMATEX,
        format: f,
    }
}

/// Sets a decoded stream's output types and buffer size; false when this Mac cannot decode it.
fn finish(s: &mut Stream) -> bool {
    let Some(c) = s.decode.clone() else {
        return true;
    };
    let video = match (video_codec(&c), ff_codec(&c)) {
        (Some((codec, w, h)), _) => Some((w, h, codec == 0 || native::video_decodes(codec))),
        // a decoder made and dropped: the engine's FFmpeg subset may be missing
        (None, Some((k, w, h))) => Some((w, h, new_ffdec(k, &c, (w, h)).is_some())),
        (None, None) => None,
    };
    if let Some((w, h, decodes)) = video {
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || !decodes {
            return false;
        }
        let avg = splitter::decodebin_frame_duration(s);
        s.types = raw_video_types(w, h, avg, (0, 0));
        s.max_size = s.types.iter().map(|t| t.sample_size).max().unwrap_or(0);
        return !s.types.is_empty();
    }
    let Some((ch, rate, frames)) = audio_out(&c) else {
        return false;
    };
    if rate == 0 {
        return false;
    }
    s.types = vec![pcm_type(ch, rate)];
    s.max_size = frames * ch * 2;
    true
}

/// `dshow::DECODEBIN`'s parse step: the file's streams with the decoded types; refused (so
/// the graph builder tries the next filter) when no stream is left.
pub fn parse(src: &mut dyn Source) -> Result<Parsed, splitter::Error> {
    let mut p = splitter::decodebin(src)?;
    p.streams.retain_mut(finish);
    if p.streams.is_empty() {
        return Err(splitter::Error::Invalid("no stream this Mac decodes"));
    }
    for (i, s) in p.streams.iter_mut().enumerate() {
        s.name = format!("Stream {i:02}");
        s.label = s.name.clone();
    }
    Ok(p)
}

/// What a sample hand-over did.
enum Flow {
    Go,
    /// Downstream refused (S_FALSE) or the stream ran out: stop, EndOfStream still goes.
    End,
    /// Quit, no buffer (stopping, flushing) or an error: stop without EndOfStream.
    Quit,
}

/// Gets a buffer, lets `fill` write it (its length, or None to drop the sample), times and
/// flags it and hands it downstream. `fill` also gets the type the sample carries (a dynamic
/// format change asked for by the downstream filter).
unsafe fn send(
    alloc: &Com,
    input: &Com,
    times: (i64, i64),
    sync: bool,
    disc: bool,
    fill: impl FnOnce(&mut [u8], Option<MediaType>) -> Option<usize>,
) -> Flow {
    // SAFETY: live allocator and peer pin (the delivery thread holds references); buffers are
    // bounded by GetSize.
    unsafe {
        let mut raw = std::ptr::null_mut();
        let a = alloc.vt::<IMemAllocator_Vtbl>();
        if (a.GetBuffer)(alloc.raw(), &mut raw, std::ptr::null(), std::ptr::null(), 0).is_err() {
            return Flow::Quit;
        }
        let Some(sample) = Com::adopt(raw) else {
            return Flow::Quit;
        };
        let sv = sample.vt::<IMediaSample_Vtbl>();
        let mut pmt = std::ptr::null_mut();
        let asked = if (sv.GetMediaType)(sample.raw(), &mut pmt).is_ok() && !pmt.is_null() {
            let m = mt_read(pmt);
            mt_delete(pmt);
            Some(m)
        } else {
            None
        };
        let mut data = std::ptr::null_mut();
        if (sv.GetPointer)(sample.raw(), &mut data).is_err() || data.is_null() {
            return Flow::Quit;
        }
        let cap = (sv.GetSize)(sample.raw()).max(0) as usize;
        let buf = std::slice::from_raw_parts_mut(data, cap);
        let Some(n) = fill(buf, asked) else {
            return Flow::Go; // dropped: the buffer goes back with the sample
        };
        let _ = (sv.SetActualDataLength)(sample.raw(), n.min(cap) as i32);
        let _ = (sv.SetTime)(sample.raw(), &times.0, &times.1);
        let _ = (sv.SetSyncPoint)(sample.raw(), BOOL::from(sync));
        let _ = (sv.SetDiscontinuity)(sample.raw(), BOOL::from(disc));
        let hr = (input.vt::<IMemInputPin_Vtbl>().Receive)(input.raw(), sample.raw());
        drop(sample);
        if hr == S_FALSE {
            Flow::End
        } else if hr.is_err() {
            Flow::Quit
        } else {
            Flow::Go
        }
    }
}

/// One decoded stream's delivery (`dshow::Pin::start_worker`): NewSegment, the decoded samples
/// from the segment start (decoding from the sync point before it; earlier pictures and audio
/// are decoded and dropped), EndOfStream. `mt`: the connected output type.
#[allow(
    clippy::too_many_arguments,
    reason = "dshow::deliver's arguments plus the connected type"
)]
pub(super) fn deliver(
    stream: &Stream,
    mt: &MediaType,
    reader: &Com,
    peer: &Com,
    input: &Com,
    alloc: &Com,
    seek: Seek,
    seek_of: *const Mutex<Seek>,
    quit: &AtomicBool,
) {
    let Some(codec) = &stream.decode else { return };
    let rate = if seek.rate > 0.0 { seek.rate } else { 1.0 };
    // SAFETY: the peer pin is live (this thread holds a reference).
    unsafe {
        let pin = peer.vt::<IPin_Vtbl>();
        if (pin.NewSegment)(peer.raw(), seek.start, seek.stop, rate).is_err() {
            return;
        }
    }
    let ctx = Ctx {
        stream,
        codec,
        reader,
        input,
        alloc,
        seek,
        seek_of,
        quit,
        rate,
    };
    let end = if stream.video {
        ctx.video(mt)
    } else {
        ctx.audio()
    };
    if end && !quit.load(Ordering::Acquire) {
        // SAFETY: as above.
        unsafe {
            let _ = (peer.vt::<IPin_Vtbl>().EndOfStream)(peer.raw());
        }
    }
}

struct Ctx<'a> {
    stream: &'a Stream,
    codec: &'a Codec,
    reader: &'a Com,
    input: &'a Com,
    alloc: &'a Com,
    seek: Seek,
    seek_of: *const Mutex<Seek>,
    quit: &'a AtomicBool,
    rate: f64,
}

impl Ctx<'_> {
    fn rel(&self, t: i64) -> i64 {
        ((t.saturating_sub(self.seek.start)) as f64 / self.rate) as i64
    }

    /// The stop position now (SetPositions may move it while playing).
    fn stop(&self) -> i64 {
        // SAFETY: the seek state outlives the delivery threads (dshow::SendPtr).
        unsafe {
            (*self.seek_of)
                .lock()
                .map(|s| s.stop)
                .unwrap_or(self.seek.stop)
        }
    }

    fn quit(&self) -> bool {
        self.quit.load(Ordering::Acquire)
    }

    /// A packet's bytes; None ends the stream (the file shrank or the reader failed).
    fn read(&self, p: &splitter::Packet) -> Option<Vec<u8>> {
        let mut raw = vec![0u8; p.size as usize];
        sync_read(self.reader, p.offset, &mut raw).then_some(raw)
    }

    /// Video: true when EndOfStream should follow.
    fn video(&self, mt: &MediaType) -> bool {
        let dec = if let Some((k, w, h)) = ff_codec(self.codec) {
            let reorder = matches!(self.codec, Codec::Video { .. })
                .then(|| splitter::Reorder::new(splitter::decodebin_frame_duration(self.stream)));
            new_ffdec(k, self.codec, (w, h)).map(|d| VideoDec::Ff(d, reorder))
        } else {
            let Some((codec, w, h)) = video_codec(self.codec) else {
                return false;
            };
            if codec == 0 {
                NativeDecoder::new_h264()
            } else {
                let config: &[u8] = match self.codec {
                    Codec::Video { extra, .. } => extra,
                    _ => &[],
                };
                NativeDecoder::new_video(codec, config, (w, h))
            }
            .map(VideoDec::Native)
        };
        let Some(mut dec) = dec else {
            // no decoder after all (refused at run time): the stream ends empty, with
            // EndOfStream, so the graph still completes
            return true;
        };
        let mut v = VideoOut {
            avg: splitter::decodebin_frame_duration(self.stream),
            format: out_format(mt),
            last: None,
            first: true,
            i420: vec![],
            scratch: vec![],
        };
        let first = self.stream.first_packet(self.seek.start);
        for p in &self.stream.packets[first..] {
            if self.quit() {
                return false;
            }
            // decode order: B pictures after a later-presented packet may still show before the stop,
            // so the walk ends at a key frame at or after it (pictures() drops the rest)
            if p.sync && p.start >= self.stop() {
                break;
            }
            let Some(raw) = self.read(p) else { break };
            let Ok(data) = splitter::decoder_input(self.codec, raw, p.sync) else {
                continue; // a malformed sample: skipped, the decoder resyncs at a key frame
            };
            let dur = (p.stop - p.start).max(0);
            dec.push(&data, (p.start, dur));
            match self.pictures(&mut dec, &mut v) {
                Flow::Go => {}
                Flow::End => return true,
                Flow::Quit => return false,
            }
        }
        dec.drain();
        !matches!(self.pictures(&mut dec, &mut v), Flow::Quit)
    }

    /// Delivers every picture the decoder has ready (waiting for the ones being decoded).
    fn pictures(&self, dec: &mut VideoDec, v: &mut VideoOut) -> Flow {
        let mut retry = WriteRetry::default();
        loop {
            if self.quit() {
                return Flow::Quit;
            }
            let Some(Pic {
                pw,
                ph,
                time,
                matrix,
                limited,
            }) = dec.peek()
            else {
                return Flow::Go;
            };
            let time = time.unwrap_or_else(|| {
                v.last
                    .map_or(self.seek.start, |t: i64| t.saturating_add(v.avg))
            });
            v.last = Some(time);
            // pictures before the segment start (decoded from the key frame before it) and
            // after its stop are dropped
            // a picture larger than any type offered (the bitstream's size, not the container's)
            // is not converted: its I420 copy would be up to 400 MB in a 32-bit process
            let oversize = pw > MAX_SIDE as usize || ph > MAX_SIDE as usize;
            if time < self.seek.start || time >= self.stop() || pw == 0 || ph == 0 || oversize {
                dec.skip();
                continue;
            }
            v.i420.resize(pw * ph * 3 / 2, 0);
            if !dec.write_i420(&mut v.i420, pw, ph) {
                // a picture peek reports but pop cannot read (E_NO_FRAME, E_BACKEND) stays
                // queued: dropped after a few tries, and the loop ends rather than spin
                match retry.failed() {
                    Retry::Again => {}
                    Retry::Drop => dec.skip(),
                    Retry::GiveUp => return Flow::Go,
                }
                continue;
            }
            retry = WriteRetry::default();
            let times = (self.rel(time), self.rel(time.saturating_add(v.avg)));
            let disc = v.first;
            // SAFETY: send's contract (live allocator and peer).
            let flow = unsafe {
                send(self.alloc, self.input, times, true, disc, |buf, asked| {
                    if let Some(o) = asked.as_ref().and_then(out_format) {
                        v.format = Some(o);
                    }
                    let of = v.format?;
                    v.write(buf, pw, ph, of, matrix, limited)
                })
            };
            v.first = false;
            if !matches!(flow, Flow::Go) {
                return flow;
            }
        }
    }

    /// Audio: true when EndOfStream should follow.
    fn audio(&self) -> bool {
        let Some((ch, rate, frames)) = audio_out(self.codec) else {
            return false;
        };
        let kind = audio_kind(self.codec);
        let dec = match (self.codec, kind) {
            (Codec::Aac { config, .. }, _) => NativeAac::new(&config.raw, ch, false),
            (Codec::Audio { wfx }, Some(Audio::Opus)) => NativeAac::opus(&wfx[18..], ch, false),
            (Codec::Audio { wfx }, Some(Audio::Vorbis)) => NativeAac::vorbis(&wfx[18..], ch, false),
            _ => None,
        };
        let Some(mut dec) = dec else {
            // no decoder after all (refused at run time): the stream ends empty, with
            // EndOfStream, so the graph still completes
            return true;
        };
        let mut out = vec![0u8; (frames * ch * 2) as usize];
        let frame_bytes = (ch * 2) as usize;
        let mut first = true;
        // pre-roll: Vorbis decodes its first packet to nothing, Opus converges within 80 ms;
        // what decodes before the segment start (and Opus priming, negative times) is dropped
        let (back, preroll) = match kind {
            Some(Audio::Vorbis) => (1, 0),
            Some(Audio::Opus) => (0, 800_000),
            _ => (0, 0),
        };
        let start = splitter::audio_start(self.stream, self.seek.start, back, preroll);
        for p in &self.stream.packets[start..] {
            if self.quit() {
                return false;
            }
            if p.start >= self.stop() {
                break;
            }
            let Some(raw) = self.read(p) else { break };
            let Some(n) = dec.decode(&raw, &mut out) else {
                continue; // a packet the decoder refused: skipped
            };
            let n = n.min(out.len());
            let n = n - n % frame_bytes;
            let (skip, at) = splitter::trim_front(p.start, n / frame_bytes, rate, self.seek.start);
            let pcm = &out[skip * frame_bytes..n];
            if pcm.is_empty() {
                continue;
            }
            let dur = (pcm.len() / frame_bytes) as i64 * 10_000_000 / rate as i64;
            let times = (self.rel(at), self.rel(at.saturating_add(dur)));
            // SAFETY: send's contract.
            let flow = unsafe {
                send(self.alloc, self.input, times, true, first, |buf, _| {
                    let k = pcm.len().min(buf.len());
                    buf[..k].copy_from_slice(&pcm[..k]);
                    Some(k)
                })
            };
            first = false;
            match flow {
                Flow::Go => {}
                Flow::End => return true,
                Flow::Quit => return false,
            }
        }
        true
    }
}

/// A video stream's output state.
struct VideoOut {
    avg: i64,
    /// The connected layout (or the one a downstream sample last asked for).
    format: Option<OutFormat>,
    last: Option<i64>,
    first: bool,
    i420: Vec<u8>,
    scratch: Vec<u8>,
}

impl VideoOut {
    /// Converts the I420 picture (`pw` x `ph`) into `buf` as `of`; the bytes written.
    fn write(
        &mut self,
        buf: &mut [u8],
        pw: usize,
        ph: usize,
        of: OutFormat,
        matrix: Matrix,
        limited: bool,
    ) -> Option<usize> {
        let stride = of.format.min_stride(of.width) as isize;
        let src = Frame {
            data: &self.i420,
            format: Format::I420,
            width: pw,
            height: ph,
            stride: pw as isize,
        };
        let opts = Options {
            matrix,
            limited,
            dst_rect: Some((0, 0, of.width.min(pw) & !1, of.height.min(ph) & !1)),
            src_rect: Some((0, 0, of.width.min(pw) & !1, of.height.min(ph) & !1)),
            ..Options::default()
        };
        let dst_stride = if of.top_down { stride } else { -stride };
        let target: &mut [u8] = if buf.len() >= of.size {
            &mut buf[..of.size]
        } else {
            // a buffer smaller than the picture gets its first bytes
            self.scratch.resize(of.size, 0);
            &mut self.scratch
        };
        if let Some(fill) = cover_gap(of, pw, ph) {
            // the type is larger than what is converted (a larger type, or an odd RGB side, the
            // conversion writing the even size): the rest is black, not old buffer contents
            fill_black(target, fill);
        }
        color::convert(
            &src,
            &mut FrameMut {
                data: target,
                format: of.format,
                width: of.width,
                height: of.height,
                stride: dst_stride,
            },
            &opts,
        )
        .ok()?;
        if buf.len() < of.size {
            let n = buf.len();
            buf.copy_from_slice(&self.scratch[..n]);
            return Some(n);
        }
        Some(of.size)
    }
}

/// Failed reads of the picture at the head of the decoder's queue, in a row.
#[derive(Default)]
struct WriteRetry(u32);

#[derive(Debug, PartialEq, Eq)]
enum Retry {
    Again,
    Drop,
    GiveUp,
}

impl WriteRetry {
    /// Tries left before the picture is dropped, and before the loop gives up for this packet
    /// (a decoder that cannot drop it either).
    const DROP_AFTER: u32 = 3;
    const GIVE_UP_AFTER: u32 = 8;

    fn failed(&mut self) -> Retry {
        self.0 += 1;
        if self.0 >= Self::GIVE_UP_AFTER {
            Retry::GiveUp
        } else if self.0 >= Self::DROP_AFTER {
            Retry::Drop
        } else {
            Retry::Again
        }
    }
}

/// What the conversion leaves unwritten in a picture of layout `of` from a `pw` x `ph` source:
/// it writes the even rectangle covering both, so a larger type or an odd type side (RGB only:
/// subsampled layouts are never odd, `splitter::raw::out_format`) has a gap. Some((layout, the
/// bytes of the luma plane)) to fill black.
fn cover_gap(of: OutFormat, pw: usize, ph: usize) -> Option<(Format, usize)> {
    let (w, h) = (of.width.min(pw) & !1, of.height.min(ph) & !1);
    (w < of.width || h < of.height).then(|| (of.format, of.format.min_stride(of.width) * of.height))
}

/// Black in a layout: zero for RGB; Y 16 and chroma 128 for YUV (YV12 planar: `luma` bytes of Y,
/// then chroma; YUY2/UYVY packed).
fn fill_black(d: &mut [u8], (f, luma): (Format, usize)) {
    match f {
        Format::Yv12 | Format::I420 => {
            let y = luma.min(d.len());
            d[..y].fill(16);
            d[y..].fill(128);
        }
        Format::Yuy2 => {
            for c in d.as_chunks_mut::<2>().0 {
                c[0] = 16;
                c[1] = 128;
            }
        }
        Format::Uyvy => {
            for c in d.as_chunks_mut::<2>().0 {
                c[0] = 128;
                c[1] = 16;
            }
        }
        _ => d.fill(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_retries_are_capped() {
        let mut r = WriteRetry::default();
        let steps: Vec<Retry> = (0..9).map(|_| r.failed()).collect();
        assert_eq!(steps[..2], [Retry::Again, Retry::Again]);
        assert!(steps[2..7].iter().all(|s| *s == Retry::Drop));
        assert_eq!(steps[7], Retry::GiveUp);
    }

    #[test]
    fn odd_rgb_sides_are_black_filled() {
        // an 853x481 RGB24 type from an 854x482 (even) decoded picture: the conversion writes
        // 852x480, so the last column and row are black, with rows padded to 4 bytes
        let of = OutFormat {
            format: Format::Rgb24,
            width: 853,
            height: 481,
            top_down: false,
            size: Format::Rgb24.frame_size(853, 481),
        };
        assert_eq!(of.size, 2560 * 481);
        let fill = cover_gap(of, 854, 482).unwrap();
        let mut buf = vec![0xaau8; of.size];
        fill_black(&mut buf, fill);
        assert!(buf.iter().all(|&b| b == 0));
        // an even YV12 type the picture covers needs no fill; a smaller picture's gap is black YUV
        let even = OutFormat {
            format: Format::Yv12,
            width: 64,
            height: 48,
            top_down: true,
            size: Format::Yv12.frame_size(64, 48),
        };
        assert!(cover_gap(even, 64, 48).is_none());
        let fill = cover_gap(even, 32, 48).unwrap();
        let mut buf = vec![0u8; even.size];
        fill_black(&mut buf, fill);
        assert!(buf[..64 * 48].iter().all(|&b| b == 16));
        assert!(buf[64 * 48..].iter().all(|&b| b == 128));
    }
}
