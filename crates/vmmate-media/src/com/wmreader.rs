//! The Windows Media Format SDK sync reader (`WMCreateSyncReader`, and the inner object Wine's
//! wmvcore async reader aggregates for `WMCreateReader`): IWMSyncReader2 with IWMProfile3,
//! IWMHeaderInfo3, IWMLanguageList, IWMPacketSize2, IWMReaderPlaylistBurn and IWMReaderTimecode
//! faces, aggregatable. Written from the Windows Media Format SDK documentation; Wine's wmvcore
//! and qasf tests are the oracle for the details it leaves open (error codes and orders, which
//! attributes a reader reports, buffer protocols).
//!
//! Pipeline: `wmdemux` (Wine's winedmo over the engine's ASF demuxer, on a worker thread) splits
//! the file into packets; per stream they are either delivered as they are (SetReadStreamSamples)
//! or decoded by the engine's FFmpeg-subset decoders (`native::Ffdec`, as the Windows Media
//! decoder classes use them) and converted to the output type (`crate::color` for pictures,
//! channel selection, linear rate conversion and sample formats for sound). With stream number 0
//! GetNextSample returns the earliest sample over the selected streams, reading ahead and
//! queueing the other streams' packets (bounded).
//!
//! Output numbering: output n is stream n + 1 (the file's stream order).
//!
//! Limits: outputs are the uncompressed types listed by GetOutputFormat (PCM 8/16-bit at the
//! stream's rate, the decoder's picture layouts); a different audio rate is converted linearly
//! (no anti-alias filter); header attributes are Duration and Seekable; no DRM, no network, no
//! timecode ranges, no frame-based ranges.

use super::native::Ffdec;
use super::wmdemux::{self, Demux, MAJOR_AUDIO, MAJOR_VIDEO, Packet, Source};
use super::wmobj::{self, ASF_E_BUFFERTOOSMALL};
use super::wmtypes::{self, DmoType, VideoIn, VideoOut, WMV_OUTPUTS, fourcc};
use crate::abi::ffdec;
use crate::color::{self, Format, Frame, FrameMut, Options};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use windows::Win32::Foundation::{
    E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, E_UNEXPECTED, S_OK,
};
use windows::Win32::Media::MediaFoundation::{
    FORMAT_VideoInfo, FORMAT_WaveFormatEx, MEDIASUBTYPE_IEEE_FLOAT, MEDIASUBTYPE_PCM,
};
use windows::Win32::Media::WindowsMediaFormat::*;
use windows::Win32::System::Com::{IStream, STATFLAG_NONAME, STATSTG};
use windows_core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};

const NS_E_NO_MORE_SAMPLES: HRESULT = HRESULT(0xC00D_0BCF_u32 as i32);
const NS_E_INVALID_REQUEST: HRESULT = HRESULT(0xC00D_002B_u32 as i32);
const NS_E_NO_STREAM: HRESULT = HRESULT(0xC00D_0033_u32 as i32);
const NS_E_INVALID_OUTPUT_FORMAT: HRESULT = HRESULT(0xC00D_0BBB_u32 as i32);
const NS_E_AUDIO_CODEC_NOT_INSTALLED: HRESULT = HRESULT(0xC00D_0BC2_u32 as i32);
const NS_E_INCOMPATIBLE_FORMAT: HRESULT = HRESULT(0xC00D_0041_u32 as i32);
const ASF_E_NOTFOUND: HRESULT = HRESULT(0xC00D_07F0_u32 as i32);

const SEL_OFF: i32 = 0;
const SEL_ON: i32 = 2;
const SF_CLEANPOINT: u32 = 1;
const SF_DISCONTINUITY: u32 = 2;

/// Packets of not-yet-requested streams held while reading ahead (bytes).
const MAX_QUEUED: usize = 64 << 20;
/// Largest decoded frame taken (bytes).
const MAX_FRAME: usize = 64 << 20;
const MAX_SIDE: u32 = 4096;
const HNS: i64 = 10_000_000;

// ---- streams ----

#[derive(Debug, Clone)]
struct AudioSrc {
    tag: u16,
    channels: u32,
    rate: u32,
    block_align: u32,
    avg_bytes: u32,
    extra: Vec<u8>,
}

#[derive(Debug, Clone)]
struct VideoSrc {
    fourcc: u32,
    width: u32,
    height: u32,
    extra: Vec<u8>,
}

#[derive(Debug, Clone)]
enum Src {
    Audio(AudioSrc),
    Video(VideoSrc),
    Other,
}

/// An audio output: PCM (8/16/24/32-bit) or 32-bit float.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pcm {
    float: bool,
    bits: u32,
    channels: u32,
    rate: u32,
}

impl Pcm {
    fn block(&self) -> usize {
        (self.bits / 8 * self.channels) as usize
    }
}

#[derive(Debug, Clone, Copy)]
enum Out {
    Audio(Pcm),
    Video(VideoOut),
    /// Not decodable here: samples are delivered as stored.
    Passthrough,
}

struct Ready {
    data: Vec<u8>,
    pts: i64,
    dur: i64,
    flags: u32,
}

/// Channel selection and linear rate conversion of decoded float audio.
struct AudioConv {
    in_ch: usize,
    out_ch: usize,
    step: f64,
    pos: f64,
    hist: Vec<f32>,
}

impl AudioConv {
    fn new(in_ch: u32, in_rate: u32, out: &Pcm) -> AudioConv {
        AudioConv {
            in_ch: in_ch.max(1) as usize,
            out_ch: out.channels.max(1) as usize,
            step: in_rate.max(1) as f64 / out.rate.max(1) as f64,
            pos: 0.0,
            hist: vec![],
        }
    }

    fn run(&mut self, src: &[f32]) -> Vec<f32> {
        let (ic, oc) = (self.in_ch, self.out_ch);
        let frames = src.len() / ic;
        let mut mixed = Vec::with_capacity(frames * oc);
        for f in src.chunks_exact(ic) {
            if oc == 1 && ic > 1 {
                mixed.push(f.iter().sum::<f32>() / ic as f32);
            } else {
                for c in 0..oc {
                    mixed.push(f[c.min(ic - 1)]);
                }
            }
        }
        if self.step == 1.0 {
            return mixed;
        }
        self.hist.extend_from_slice(&mixed);
        let n = self.hist.len() / oc;
        let mut out = vec![];
        while self.pos + 1.0 < n as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            for c in 0..oc {
                let a = self.hist[i * oc + c];
                let b = self.hist[(i + 1) * oc + c];
                out.push(a + (b - a) * t);
            }
            self.pos += self.step;
        }
        let drop = (self.pos as usize).min(n);
        self.hist.drain(..drop * oc);
        self.pos -= drop as f64;
        out
    }
}

fn encode(samples: &[f32], out: &Pcm) -> Vec<u8> {
    let mut v = Vec::with_capacity(samples.len() * (out.bits / 8) as usize);
    for &s in samples {
        let s = s.clamp(-1.0, 1.0);
        match (out.float, out.bits) {
            (true, _) => v.extend_from_slice(&s.to_le_bytes()),
            (false, 8) => v.push(((s * 127.0) + 128.0) as u8),
            (false, 16) => v.extend_from_slice(&((s * 32767.0) as i16).to_le_bytes()),
            (false, 24) => v.extend_from_slice(&((s * 8_388_607.0) as i32).to_le_bytes()[..3]),
            _ => v.extend_from_slice(&((s as f64 * 2_147_483_647.0) as i32).to_le_bytes()),
        }
    }
    v
}

struct Stm {
    number: u16,
    src: Src,
    /// The stream's own (compressed) type.
    native: DmoType,
    bitrate: u32,
    /// The current output type as set, and what it means.
    out_type: DmoType,
    out: Out,
    selected: i32,
    compressed: bool,
    stream_alloc: Option<IUnknown>,
    output_alloc: Option<IUnknown>,
    queue: VecDeque<Packet>,
    ready: VecDeque<Ready>,
    eos: bool,
    dec: Option<Ffdec>,
    dec_failed: bool,
    drained: bool,
    first: bool,
    last_pts: i64,
    audio_base: Option<i64>,
    audio_frames: u64,
    conv: Option<AudioConv>,
    scratch: Vec<u8>,
}

impl Stm {
    fn reset(&mut self) {
        self.queue.clear();
        self.ready.clear();
        self.eos = false;
        if let Some(d) = self.dec.as_mut() {
            d.flush();
        }
        self.drained = false;
        self.first = true;
        self.last_pts = 0;
        self.audio_base = None;
        self.audio_frames = 0;
        self.conv = None;
    }

    /// The uncompressed output changed: decoded data in the old layout goes.
    fn output_changed(&mut self) {
        self.ready.clear();
        self.conv = None;
    }

    fn can_decode(&self) -> bool {
        match &self.src {
            Src::Audio(a) => wmtypes::wma_codec(&fourcc(a.tag as u32)).is_some(),
            Src::Video(v) => wmtypes::wmv_codec(&fourcc(v.fourcc)).is_some(),
            Src::Other => false,
        }
    }

    fn decodes(&self) -> bool {
        !self.compressed && !matches!(self.out, Out::Passthrough)
    }

    fn formats(&self) -> Vec<DmoType> {
        if !self.can_decode() {
            return match &self.src {
                Src::Other => vec![],
                _ => vec![self.native.clone()],
            };
        }
        match &self.src {
            Src::Audio(a) => {
                let mut v = vec![];
                // 16-bit PCM at the stream's shape (and a stereo downmix of multichannel
                // streams), as Windows' reader lists them
                let mut shapes = vec![(a.channels, 16)];
                if a.channels > 2 {
                    shapes.push((2, 16));
                }
                for (ch, bits) in shapes {
                    v.push(pcm_type(&Pcm {
                        float: false,
                        bits,
                        channels: ch,
                        rate: a.rate,
                    }));
                }
                v
            }
            Src::Video(vs) => WMV_OUTPUTS
                .iter()
                .filter(|f| f.format.is_some())
                .map(|f| wmtypes::dmo_video(f, vs.width, vs.height as i32, 0))
                .collect(),
            Src::Other => vec![],
        }
    }

    fn max_output_size(&self) -> u32 {
        match (&self.out, &self.src) {
            (Out::Video(v), _) => v.frame_bytes().max(1),
            (Out::Audio(p), Src::Audio(a)) => {
                let samples = wmtypes::wma_frame_samples(&fourcc(a.tag as u32)) as u64;
                let ratio = (p.rate as u64).div_ceil(a.rate.max(1) as u64).max(1) + 1;
                (samples * ratio * p.block() as u64).min(u32::MAX as u64) as u32
            }
            _ => self.max_stream_size(),
        }
    }

    fn max_stream_size(&self) -> u32 {
        match &self.src {
            Src::Audio(a) if a.block_align > 0 => a.block_align,
            Src::Video(v) => (v.width * v.height * 3).max(64 << 10),
            _ => 1 << 20,
        }
    }
}

fn pcm_type(p: &Pcm) -> DmoType {
    let block = p.block() as u32;
    DmoType {
        major: MAJOR_AUDIO,
        subtype: if p.float {
            MEDIASUBTYPE_IEEE_FLOAT
        } else {
            MEDIASUBTYPE_PCM
        },
        fixed: true,
        temporal: false,
        sample_size: block,
        formattype: FORMAT_WaveFormatEx,
        format: wmtypes::wfx(
            if p.float { 3 } else { 1 },
            p.channels,
            p.rate,
            block * p.rate,
            block,
            p.bits,
            &[],
        ),
    }
}

fn u16_at(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

/// A stream from winedmo's description.
fn stream_of(index: usize, d: &wmdemux::StreamDesc) -> Stm {
    let number = index as u16 + 1;
    let f = &d.format;
    let mut bitrate = 0u32;
    let src = if d.major == MAJOR_AUDIO && f.len() >= wmtypes::WFX_LEN {
        let a = AudioSrc {
            tag: u16_at(f, 0) as u16,
            channels: u16_at(f, 2),
            rate: u32_at(f, 4),
            avg_bytes: u32_at(f, 8),
            block_align: u16_at(f, 12),
            extra: f[wmtypes::WFX_LEN..].to_vec(),
        };
        bitrate = a.avg_bytes.saturating_mul(8);
        if (1..=8).contains(&a.channels) && (1..=192_000).contains(&a.rate) {
            Src::Audio(a)
        } else {
            Src::Other
        }
    } else if d.major == MAJOR_VIDEO
        && f.len() >= size_of::<windows::Win32::Media::MediaFoundation::MFVIDEOFORMAT>()
    {
        // SAFETY: the block holds a whole MFVIDEOFORMAT (checked); read unaligned.
        let m = unsafe {
            std::ptr::read_unaligned(
                f.as_ptr() as *const windows::Win32::Media::MediaFoundation::MFVIDEOFORMAT
            )
        };
        let hdr = size_of::<windows::Win32::Media::MediaFoundation::MFVIDEOFORMAT>();
        let v = VideoSrc {
            fourcc: m.guidFormat.data1,
            width: m.videoInfo.dwWidth,
            height: m.videoInfo.dwHeight,
            extra: f[hdr..].iter().copied().take(64 << 10).collect(),
        };
        bitrate = m.compressedInfo.AvgBitrate.clamp(0, u32::MAX as i64) as u32;
        if (1..=MAX_SIDE).contains(&v.width) && (1..=MAX_SIDE).contains(&v.height) {
            Src::Video(v)
        } else {
            Src::Other
        }
    } else {
        Src::Other
    };
    let native = match &src {
        Src::Audio(a) => DmoType {
            major: MAJOR_AUDIO,
            subtype: fourcc(a.tag as u32),
            fixed: true,
            temporal: false,
            sample_size: a.block_align,
            formattype: FORMAT_WaveFormatEx,
            format: f.clone(),
        },
        Src::Video(v) => DmoType {
            major: MAJOR_VIDEO,
            subtype: fourcc(v.fourcc),
            fixed: false,
            temporal: true,
            sample_size: 0,
            formattype: FORMAT_VideoInfo,
            format: wmtypes::vih(v.width, v.height as i32, 0, 24, v.fourcc, 0, 0, &v.extra),
        },
        Src::Other => DmoType {
            major: d.major,
            subtype: GUID::zeroed(),
            fixed: false,
            temporal: false,
            sample_size: 0,
            formattype: GUID::zeroed(),
            format: vec![],
        },
    };
    let (out_type, out) = match &src {
        Src::Audio(a) if wmtypes::wma_codec(&fourcc(a.tag as u32)).is_some() => {
            let p = Pcm {
                float: false,
                bits: 16,
                channels: a.channels,
                rate: a.rate,
            };
            (pcm_type(&p), Out::Audio(p))
        }
        Src::Video(v) if wmtypes::wmv_codec(&fourcc(v.fourcc)).is_some() => {
            let rgb24 = &WMV_OUTPUTS[9];
            let t = wmtypes::dmo_video(rgb24, v.width, v.height as i32, 0);
            let vo = VideoOut {
                index: 9,
                width: v.width,
                height: v.height,
                bottom_up: true,
                given_stride: None,
                frame_time: 0,
            };
            (t, Out::Video(vo))
        }
        _ => (native.clone(), Out::Passthrough),
    };
    Stm {
        number,
        src,
        native,
        bitrate,
        out_type,
        out,
        selected: SEL_ON,
        compressed: false,
        stream_alloc: None,
        output_alloc: None,
        queue: VecDeque::new(),
        ready: VecDeque::new(),
        eos: false,
        dec: None,
        dec_failed: false,
        drained: false,
        first: true,
        last_pts: 0,
        audio_base: None,
        audio_frames: 0,
        conv: None,
        scratch: vec![],
    }
}

/// An open file.
struct Opened {
    /// Read without the reader's lock (Demux has its own): the application's IStream runs
    /// during a read.
    demux: Arc<Demux>,
    /// Bumped by SetRange; a packet read from an older position is dropped.
    generation: u64,
    duration: i64,
    streams: Vec<Stm>,
    demux_eof: bool,
    /// Bytes of packets held in the streams' queues.
    queued: usize,
    end: Option<i64>,
}

impl Opened {
    fn stream_index(&self, number: u16) -> Option<usize> {
        (number >= 1 && (number as usize) <= self.streams.len()).then(|| number as usize - 1)
    }

    /// Files a packet read from the demuxer under its stream (deselected or ended streams'
    /// packets are not kept).
    fn route(&mut self, p: Packet) {
        let Some(st) = self.streams.get_mut(p.stream as usize) else {
            return;
        };
        if st.selected == SEL_OFF || st.eos {
            return;
        }
        self.queued = self.queued.saturating_add(p.data.len());
        st.queue.push_back(p);
    }

    /// Whether more packets may be read ahead (the queues' memory bound).
    fn may_read(&self) -> bool {
        self.queued < MAX_QUEUED
    }

    /// Makes at least one sample ready for stream `i` from the packets already read, or marks
    /// it ended. True when it needs the demuxer's next packet.
    fn produce(&mut self, i: usize) -> bool {
        let mut need = false;
        while self.streams[i].ready.is_empty() && !self.streams[i].eos {
            let decodes = self.streams[i].decodes();
            if decodes {
                if self.streams[i].dec_failed {
                    self.streams[i].eos = true;
                    break;
                }
                collect(&mut self.streams[i]);
                if !self.streams[i].ready.is_empty() {
                    break;
                }
            }
            if let Some(p) = self.streams[i].queue.pop_front() {
                self.queued = self.queued.saturating_sub(p.data.len());
                let s = &mut self.streams[i];
                if decodes {
                    feed(s, &p);
                } else {
                    deliver_compressed(s, p);
                }
                continue;
            }
            if !self.demux_eof {
                need = true;
                break;
            }
            let s = &mut self.streams[i];
            if decodes && !s.drained {
                s.drained = true;
                if let Some(d) = s.dec.as_mut() {
                    d.drain();
                }
                collect(s);
            } else {
                s.eos = true;
            }
        }
        if let Some(end) = self.end {
            let s = &mut self.streams[i];
            if s.ready.front().is_some_and(|r| r.pts >= end) {
                s.ready.clear();
                s.eos = true;
                need = false;
            }
        }
        if self.streams[i].eos {
            // an ended stream holds no packets
            let s = &mut self.streams[i];
            let held: usize = s.queue.iter().map(|p| p.data.len()).sum();
            s.queue.clear();
            self.queued = self.queued.saturating_sub(held);
        }
        need
    }
}

/// Compressed delivery: audio packets holding several blocks are split into blocks (as Windows'
/// reader delivers them), each timed from the stream's byte rate.
fn deliver_compressed(s: &mut Stm, p: Packet) {
    let pts = p.pts.unwrap_or(s.last_pts);
    let dur = p.duration.unwrap_or(0);
    let mut parts: Vec<(Vec<u8>, i64, i64)> = vec![];
    match &s.src {
        Src::Audio(a)
            if a.block_align > 0
                && a.avg_bytes > 0
                && p.data.len() > a.block_align as usize
                && p.data.len().is_multiple_of(a.block_align as usize) =>
        {
            let ba = a.block_align as usize;
            let per = ba as i64 * HNS / a.avg_bytes as i64;
            for (k, b) in p.data.chunks(ba).enumerate() {
                // ASF times are in milliseconds (file-supplied: saturating)
                let t = pts.saturating_add((k as i64).saturating_mul(per) / 10_000 * 10_000);
                parts.push((b.to_vec(), t, per));
            }
        }
        _ => parts.push((p.data, pts, dur)),
    }
    let video = matches!(s.src, Src::Video(_));
    for (data, t, d) in parts {
        let mut flags = if video && p.sync { SF_CLEANPOINT } else { 0 };
        if s.first {
            flags |= SF_DISCONTINUITY;
            s.first = false;
        }
        s.last_pts = t;
        s.ready.push_back(Ready {
            data,
            pts: t,
            dur: d,
            flags,
        });
    }
}

fn make_decoder(s: &mut Stm) -> bool {
    if s.dec.is_some() {
        return true;
    }
    if s.dec_failed {
        return false;
    }
    let p = match &s.src {
        Src::Audio(a) => wmtypes::wma_codec(&fourcc(a.tag as u32)).map(|codec| ffdec::Create {
            version: ffdec::VERSION,
            codec,
            channels: a.channels,
            rate: a.rate,
            block_align: a.block_align,
            bitrate: a.avg_bytes.saturating_mul(8).min(i32::MAX as u32),
            out_channels: a.channels,
            out_float: 1,
            extra: a.extra.as_ptr() as usize as u64,
            extra_len: a.extra.len() as u64,
            ..Default::default()
        }),
        Src::Video(v) => wmtypes::wmv_codec(&fourcc(v.fourcc)).map(|codec| ffdec::Create {
            version: ffdec::VERSION,
            codec,
            width: v.width,
            height: v.height,
            extra: v.extra.as_ptr() as usize as u64,
            extra_len: v.extra.len() as u64,
            ..Default::default()
        }),
        Src::Other => None,
    };
    s.dec = p.as_ref().and_then(Ffdec::new);
    s.dec_failed = s.dec.is_none();
    !s.dec_failed
}

/// Feeds one packet to the stream's decoder (audio in whole blocks), collecting what comes out
/// when the decoder is full.
fn feed(s: &mut Stm, p: &Packet) {
    if !make_decoder(s) {
        return;
    }
    let chunks: Vec<&[u8]> = match &s.src {
        Src::Audio(a) => {
            if s.audio_base.is_none() {
                s.audio_base = Some(p.pts.unwrap_or(0));
                s.audio_frames = 0;
            }
            let ba = a.block_align as usize;
            if ba > 0 && p.data.len().is_multiple_of(ba) {
                p.data.chunks(ba).collect()
            } else {
                vec![&p.data[..]]
            }
        }
        _ => vec![&p.data[..]],
    };
    let time = match s.src {
        Src::Video(_) => p.pts.map(|t| (t, p.duration.unwrap_or(0))),
        _ => None,
    };
    for c in chunks {
        // A full decoder holds decoded frames: collecting them makes room. One that stays full
        // after that is not producing what it holds; the chunk is then dropped (its picture or
        // sound is lost, the stream goes on) rather than looping.
        for _ in 0..4 {
            let r = s.dec.as_mut().unwrap().push(c, time);
            if r == ffdec::E_FULL {
                collect(s);
                continue;
            }
            break;
        }
    }
}

/// Takes every decoded frame out of the decoder into ready samples in the output layout.
fn collect(s: &mut Stm) {
    let out = s.out;
    loop {
        let Some(d) = s.dec.as_mut() else { return };
        let Some(pk) = d.peek() else { return };
        match (out, &s.src) {
            (Out::Audio(pcm), Src::Audio(a)) => {
                let n = pk.bytes as usize;
                if n == 0 || n > MAX_FRAME {
                    let _ = d.pop(None, 0, 0, 0);
                    continue;
                }
                s.scratch.resize(n, 0);
                let w = match d.pop(Some(&mut s.scratch), 0, 0, 0) {
                    Ok(w) => w,
                    Err(_) => continue,
                };
                let floats: Vec<f32> = s.scratch[..w - w % 4]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| f32::from_le_bytes(*b))
                    .collect();
                let conv = s
                    .conv
                    .get_or_insert_with(|| AudioConv::new(a.channels, a.rate, &pcm));
                let samples = conv.run(&floats);
                let frames = (samples.len() / pcm.channels.max(1) as usize) as u64;
                if frames == 0 {
                    continue;
                }
                // the base comes from the file: saturating
                let rate = pcm.rate.max(1) as u128;
                let base = s.audio_base.unwrap_or(0);
                let at = |f: u64| {
                    let off = (f as u128 * HNS as u128 / rate).min(i64::MAX as u128) as i64;
                    base.saturating_add(off)
                };
                let end = s.audio_frames.saturating_add(frames);
                let (t0, t1) = (at(s.audio_frames), at(end));
                s.audio_frames = end;
                let mut flags = SF_CLEANPOINT;
                if s.first {
                    flags |= SF_DISCONTINUITY;
                    s.first = false;
                }
                s.ready.push_back(Ready {
                    data: encode(&samples, &pcm),
                    pts: t0,
                    dur: t1.saturating_sub(t0),
                    flags,
                });
            }
            (Out::Video(vo), Src::Video(_)) => {
                let (w, h) = (pk.width as usize, pk.height as usize);
                if w == 0 || h == 0 || w > MAX_SIDE as usize || h > MAX_SIDE as usize {
                    let _ = d.pop(None, 0, 0, 0);
                    continue;
                }
                let (pitch, rows) = (w.next_multiple_of(2), h.next_multiple_of(2));
                let size = pitch * rows + pitch * rows / 2;
                s.scratch.clear();
                s.scratch.resize(size, 0);
                if d.pop(Some(&mut s.scratch), ffdec::I420, pitch as u32, rows as u32)
                    .is_err()
                {
                    continue;
                }
                let Some(format) = vo.fmt().format else {
                    continue;
                };
                let need = vo.frame_bytes() as usize;
                let mut data = vec![0u8; need];
                let src = Frame {
                    data: &s.scratch,
                    format: Format::I420,
                    width: pitch,
                    height: rows,
                    stride: pitch as isize,
                };
                let stride = format.min_stride(vo.width as usize) as isize;
                let bottom_up = format.is_rgb() && vo.bottom_up;
                let mut dst = FrameMut {
                    data: &mut data,
                    format,
                    width: vo.width as usize,
                    height: vo.height as usize,
                    stride: if bottom_up { -stride } else { stride },
                };
                let opts = Options {
                    src_rect: Some((0, 0, w, h)),
                    bilinear: (pitch, rows) != (vo.width as usize, vo.height as usize),
                    ..Options::default()
                };
                if color::convert(&src, &mut dst, &opts).is_err() {
                    continue;
                }
                let pts = if pk.has_pts != 0 { pk.pts } else { s.last_pts };
                s.last_pts = pts;
                let mut flags = SF_CLEANPOINT;
                if s.first {
                    flags |= SF_DISCONTINUITY;
                    s.first = false;
                }
                s.ready.push_back(Ready {
                    data,
                    pts,
                    dur: pk.duration.max(0),
                    flags,
                });
            }
            _ => {
                let _ = d.pop(None, 0, 0, 0);
            }
        }
    }
}

/// Checks an output type for stream `s`: the meaning of a valid one.
fn parse_output(s: &Stm, t: &DmoType) -> Result<Out, HRESULT> {
    if !s.can_decode() {
        if !matches!(s.src, Src::Other) && t.major != s.native.major {
            return Err(NS_E_INCOMPATIBLE_FORMAT);
        }
        return if *t == s.native {
            Ok(Out::Passthrough)
        } else {
            Err(NS_E_INVALID_OUTPUT_FORMAT)
        };
    }
    match &s.src {
        Src::Audio(a) => {
            if t.major != MAJOR_AUDIO {
                return Err(NS_E_INCOMPATIBLE_FORMAT);
            }
            if t.formattype != FORMAT_WaveFormatEx || t.format.len() < wmtypes::WFX_LEN {
                return Err(NS_E_INVALID_OUTPUT_FORMAT);
            }
            let f = &t.format;
            // the subtype decides (the WAVEFORMATEX tag is not checked, as Windows' reader does
            // not: DirectShow's ASF reader passes types whose tag is the compressed one)
            let float = if t.subtype == MEDIASUBTYPE_PCM {
                false
            } else if t.subtype == MEDIASUBTYPE_IEEE_FLOAT {
                true
            } else {
                return Err(NS_E_INVALID_OUTPUT_FORMAT);
            };
            let p = Pcm {
                float,
                bits: u16_at(f, 14),
                channels: u16_at(f, 2),
                rate: u32_at(f, 4),
            };
            if p.channels == 0 || p.channels > a.channels {
                return Err(NS_E_AUDIO_CODEC_NOT_INSTALLED);
            }
            let bits_ok = if float {
                p.bits == 32
            } else {
                matches!(p.bits, 8 | 16 | 24 | 32)
            };
            if !bits_ok || !(1000..=192_000).contains(&p.rate) {
                return Err(NS_E_INVALID_OUTPUT_FORMAT);
            }
            Ok(Out::Audio(p))
        }
        Src::Video(v) => {
            if t.major != MAJOR_VIDEO {
                return Err(NS_E_INCOMPATIBLE_FORMAT);
            }
            let input = VideoIn {
                subtype: fourcc(v.fourcc),
                width: v.width,
                height: v.height,
                frame_time: 0,
                extra: vec![],
            };
            let vo = wmtypes::video_out_from_dmo(t, &input).ok_or(NS_E_INVALID_OUTPUT_FORMAT)?;
            if vo.width != v.width || vo.height != v.height {
                return Err(NS_E_INVALID_OUTPUT_FORMAT);
            }
            Ok(Out::Video(vo))
        }
        Src::Other => {
            if *t == s.native {
                Ok(Out::Passthrough)
            } else {
                Err(NS_E_INVALID_OUTPUT_FORMAT)
            }
        }
    }
}

// ---- the object ----

struct State {
    open: Option<Opened>,
}

#[repr(C)]
pub struct Obj {
    unk: &'static IUnknown_Vtbl,
    sync: &'static IWMSyncReader2_Vtbl,
    profile: &'static IWMProfile3_Vtbl,
    header: &'static IWMHeaderInfo3_Vtbl,
    lang: &'static IWMLanguageList_Vtbl,
    packet: &'static IWMPacketSize2_Vtbl,
    burn: &'static IWMReaderPlaylistBurn_Vtbl,
    timecode: &'static IWMReaderTimecode_Vtbl,
    refs: AtomicU32,
    outer: *mut c_void,
    state: Mutex<State>,
}

impl Obj {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

macro_rules! from_face {
    ($p:expr, $field:ident) => {
        // SAFETY: `$p` points at the `$field` vtable pointer of a live Obj.
        {
            #[allow(unused_unsafe)]
            let r = unsafe { &*(($p as *mut u8).sub(offset_of!(Obj, $field)) as *const Obj) };
            r
        }
    };
}

unsafe fn outer_vtbl(o: &Obj) -> &IUnknown_Vtbl {
    // SAFETY: outer points to a COM object (its first field is its vtable pointer).
    unsafe { &**(o.outer as *const *const IUnknown_Vtbl) }
}

macro_rules! delegating_unknown {
    ($qi:ident, $add:ident, $rel:ident, $field:ident) => {
        unsafe extern "system" fn $qi(
            this: *mut c_void,
            iid: *const GUID,
            out: *mut *mut c_void,
        ) -> HRESULT {
            let o = from_face!(this, $field);
            // SAFETY: the controlling unknown answers for every face.
            unsafe { (outer_vtbl(o).QueryInterface)(o.outer, iid, out) }
        }
        unsafe extern "system" fn $add(this: *mut c_void) -> u32 {
            let o = from_face!(this, $field);
            // SAFETY: as above.
            unsafe { (outer_vtbl(o).AddRef)(o.outer) }
        }
        unsafe extern "system" fn $rel(this: *mut c_void) -> u32 {
            let o = from_face!(this, $field);
            // SAFETY: as above.
            unsafe { (outer_vtbl(o).Release)(o.outer) }
        }
    };
}

delegating_unknown!(sync_qi, sync_add, sync_rel, sync);
delegating_unknown!(prof_qi, prof_add, prof_rel, profile);
delegating_unknown!(hdr_qi, hdr_add, hdr_rel, header);
delegating_unknown!(lang_qi, lang_add, lang_rel, lang);
delegating_unknown!(pkt_qi, pkt_add, pkt_rel, packet);
delegating_unknown!(burn_qi, burn_add, burn_rel, burn);
delegating_unknown!(tc_qi, tc_add, tc_rel, timecode);

unsafe extern "system" fn inner_qi(
    this: *mut c_void,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if iid.is_null() || out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, unk);
    let base = o as *const Obj as *mut u8;
    // SAFETY: checked pointers; the faces are fields of the live object.
    unsafe {
        let iid = &*iid;
        let face = if *iid == IUnknown::IID {
            inner_add(this);
            *out = this;
            return S_OK;
        } else if *iid == IWMSyncReader::IID || *iid == IWMSyncReader2::IID {
            offset_of!(Obj, sync)
        } else if *iid == IWMProfile::IID || *iid == IWMProfile2::IID || *iid == IWMProfile3::IID {
            offset_of!(Obj, profile)
        } else if *iid == IWMHeaderInfo::IID
            || *iid == IWMHeaderInfo2::IID
            || *iid == IWMHeaderInfo3::IID
        {
            offset_of!(Obj, header)
        } else if *iid == IWMLanguageList::IID {
            offset_of!(Obj, lang)
        } else if *iid == IWMPacketSize::IID || *iid == IWMPacketSize2::IID {
            offset_of!(Obj, packet)
        } else if *iid == IWMReaderPlaylistBurn::IID {
            offset_of!(Obj, burn)
        } else if *iid == IWMReaderTimecode::IID {
            offset_of!(Obj, timecode)
        } else {
            *out = std::ptr::null_mut();
            return E_NOINTERFACE;
        };
        (outer_vtbl(o).AddRef)(o.outer);
        *out = base.add(face) as *mut c_void;
    }
    S_OK
}

unsafe extern "system" fn inner_add(this: *mut c_void) -> u32 {
    from_face!(this, unk).refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn inner_rel(this: *mut c_void) -> u32 {
    let o = from_face!(this, unk);
    let n = o.refs.fetch_sub(1, Ordering::Release) - 1;
    if n == 0 {
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: the last reference; the object was boxed by create.
        drop(unsafe { Box::from_raw(o as *const Obj as *mut Obj) });
    }
    n
}

static UNK_VTBL: IUnknown_Vtbl = IUnknown_Vtbl {
    QueryInterface: inner_qi,
    AddRef: inner_add,
    Release: inner_rel,
};

/// Creates a reader. Aggregated (`outer` not null), `out` receives the inner IUnknown; else an
/// IWMSyncReader.
///
/// # Safety
/// `outer` is null or a live IUnknown that outlives the object; `out` is writable.
pub unsafe fn create(outer: *mut c_void, out: *mut *mut c_void) -> HRESULT {
    let obj = Box::into_raw(Box::new(Obj {
        unk: &UNK_VTBL,
        sync: &SYNC_VTBL,
        profile: &PROFILE_VTBL,
        header: &HEADER_VTBL,
        lang: &LANG_VTBL,
        packet: &PACKET_VTBL,
        burn: &BURN_VTBL,
        timecode: &TIMECODE_VTBL,
        refs: AtomicU32::new(1),
        outer: std::ptr::null_mut(),
        state: Mutex::new(State { open: None }),
    }));
    // SAFETY: obj is live with one (inner) reference, which the result replaces.
    unsafe {
        let inner = (obj as *mut u8).add(offset_of!(Obj, unk)) as *mut c_void;
        (*obj).outer = if outer.is_null() { inner } else { outer };
        if !outer.is_null() {
            *out = inner;
            return S_OK;
        }
        let hr = inner_qi(inner, &IWMSyncReader::IID, out);
        inner_rel(inner);
        hr
    }
}

macro_rules! stub {
    ($name:ident ($($t:ty),* $(,)?)) => {
        #[allow(clippy::too_many_arguments)]
        unsafe extern "system" fn $name(_: *mut c_void $(, _: $t)*) -> HRESULT {
            E_NOTIMPL
        }
    };
}

// ---- IWMSyncReader2 ----

/// Opens the demuxer without the reader's lock (it reads the source), then installs it.
fn open_with(o: &Obj, src: Source, size: u64, url: Option<Vec<u16>>) -> HRESULT {
    if o.lock().open.is_some() {
        return E_UNEXPECTED;
    }
    let (demux, info) = match Demux::open(src, size, url) {
        Ok(d) => d,
        Err(e) => return e,
    };
    let streams = info
        .streams
        .iter()
        .enumerate()
        .map(|(i, d)| stream_of(i, d))
        .collect();
    let opened = Opened {
        demux: Arc::new(demux),
        generation: 0,
        duration: info.duration.max(0),
        streams,
        demux_eof: false,
        queued: 0,
        end: None,
    };
    let mut st = o.lock();
    if st.open.is_some() {
        // opened meanwhile on another thread: this one goes (outside the lock)
        drop(st);
        drop(opened);
        return E_UNEXPECTED;
    }
    st.open = Some(opened);
    S_OK
}

unsafe extern "system" fn sr_open(this: *mut c_void, url: PCWSTR) -> HRESULT {
    if url.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, sync);
    // SAFETY: the caller's NUL-terminated string.
    let name: Vec<u16> = unsafe { url.as_wide() }
        .iter()
        .copied()
        .chain([0])
        .collect();
    if o.lock().open.is_some() {
        return E_UNEXPECTED;
    }
    let (src, size) = match Source::open_file(PCWSTR(name.as_ptr())) {
        Ok(s) => s,
        Err(e) => return e,
    };
    open_with(o, src, size, Some(name))
}

unsafe extern "system" fn sr_open_stream(this: *mut c_void, stream: *mut c_void) -> HRESULT {
    let o = from_face!(this, sync);
    // SAFETY: the caller's IStream (borrowed; cloned below for the reader's own reference).
    let Some(st) = (unsafe { IStream::from_raw_borrowed(&stream) }) else {
        return E_INVALIDARG;
    };
    if o.lock().open.is_some() {
        return E_UNEXPECTED;
    }
    let mut stat = STATSTG::default();
    // SAFETY: COM call on the live stream.
    if let Err(e) = unsafe { st.Stat(&mut stat, STATFLAG_NONAME) } {
        return e.code();
    }
    open_with(o, Source::Stream(st.clone()), stat.cbSize, None)
}

unsafe extern "system" fn sr_close(this: *mut c_void) -> HRESULT {
    let o = from_face!(this, sync);
    let old = o.lock().open.take();
    match old {
        // dropped outside the lock: the worker thread ends and the source is released (once
        // a read in progress on another thread is done with the demuxer)
        Some(op) => {
            drop(op);
            S_OK
        }
        None => NS_E_INVALID_REQUEST,
    }
}

unsafe extern "system" fn sr_set_range(this: *mut c_void, start: u64, duration: i64) -> HRESULT {
    let o = from_face!(this, sync);
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return NS_E_INVALID_REQUEST;
    };
    let start = start.min(i64::MAX as u64) as i64;
    // applied before the demuxer's next read; packets read before it are dropped
    op.generation = op.generation.wrapping_add(1);
    op.demux.seek_later(start, op.generation);
    op.demux_eof = false;
    op.queued = 0;
    for s in &mut op.streams {
        s.reset();
    }
    op.end = (duration > 0).then(|| start.saturating_add(duration));
    S_OK
}

stub!(sr_set_range_by_frame(u16, u64, i64));

/// What GetNextSample does next, decided under the reader's lock.
enum Step {
    /// Hand out this sample of stream `i` (with the allocator to use, and whether it is a
    /// compressed one), read at `generation`.
    Deliver {
        ready: Ready,
        i: usize,
        number: u16,
        alloc: Option<(IUnknown, bool)>,
        generation: u64,
    },
    /// Read the demuxer's next packet (without the lock).
    Read(Arc<Demux>, u64),
    Fail(HRESULT),
}

/// One decision of GetNextSample for `stream` (0: the earliest over the selected streams).
fn next_step(o: &Obj, stream: u16, stream_out: *mut u16) -> Step {
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return Step::Fail(NS_E_INVALID_REQUEST);
    };
    let pick = if stream != 0 {
        let Some(i) = op.stream_index(stream) else {
            return Step::Fail(E_INVALIDARG);
        };
        if op.streams[i].selected == SEL_OFF {
            return Step::Fail(NS_E_INVALID_REQUEST);
        }
        if !stream_out.is_null() {
            // SAFETY: the caller's checked out-pointer.
            unsafe { *stream_out = stream };
        }
        if op.produce(i) {
            if !op.may_read() {
                // The other streams' unread packets fill the read-ahead bound: nothing is
                // dropped; the application has to read those streams first.
                return Step::Fail(E_OUTOFMEMORY);
            }
            return Step::Read(op.demux.clone(), op.generation);
        }
        (!op.streams[i].ready.is_empty()).then_some(i)
    } else {
        let mut need = false;
        let mut best: Option<(i64, usize)> = None;
        for i in 0..op.streams.len() {
            if op.streams[i].selected == SEL_OFF {
                continue;
            }
            need |= op.produce(i);
            if let Some(r) = op.streams[i].ready.front()
                && best.is_none_or(|(t, _)| r.pts < t)
            {
                best = Some((r.pts, i));
            }
        }
        // Every selected stream offers a sample (or has ended) before the earliest is chosen;
        // past the read-ahead bound the earliest of those that have one goes out.
        if need && (op.may_read() || best.is_none()) {
            if !op.may_read() {
                return Step::Fail(E_OUTOFMEMORY);
            }
            return Step::Read(op.demux.clone(), op.generation);
        }
        best.map(|b| b.1)
    };
    let Some(i) = pick else {
        return Step::Fail(NS_E_NO_MORE_SAMPLES);
    };
    let generation = op.generation;
    let s = &mut op.streams[i];
    let Some(ready) = s.ready.pop_front() else {
        return Step::Fail(NS_E_NO_MORE_SAMPLES);
    };
    let alloc = if s.compressed {
        s.stream_alloc.clone().map(|a| (a, true))
    } else if matches!(s.out, Out::Passthrough) {
        None
    } else {
        s.output_alloc.clone().map(|a| (a, false))
    };
    Step::Deliver {
        ready,
        i,
        number: s.number,
        alloc,
        generation,
    }
}

/// Puts a sample that could not be handed out back at the front of its stream (unless the
/// file was closed or repositioned meanwhile).
fn give_back(o: &Obj, i: usize, generation: u64, ready: Ready) {
    let mut st = o.lock();
    if let Some(op) = st.open.as_mut()
        && op.generation == generation
        && let Some(s) = op.streams.get_mut(i)
    {
        s.ready.push_front(ready);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn sr_next_sample(
    this: *mut c_void,
    stream: u16,
    sample: *mut *mut c_void,
    pts: *mut u64,
    duration: *mut u64,
    flags: *mut u32,
    output: *mut u32,
    stream_out: *mut u16,
) -> HRESULT {
    if sample.is_null() || pts.is_null() || duration.is_null() || flags.is_null() {
        return E_POINTER;
    }
    if stream == 0 && output.is_null() && stream_out.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, sync);
    let (ready, i, number, alloc, generation) = loop {
        match next_step(o, stream, stream_out) {
            Step::Deliver {
                ready,
                i,
                number,
                alloc,
                generation,
            } => break (ready, i, number, alloc, generation),
            Step::Fail(hr) => return hr,
            Step::Read(demux, generation) => {
                // the application's IStream may run here: no reader lock held
                let (p, read_at) = demux.read();
                let mut st = o.lock();
                let Some(op) = st.open.as_mut() else {
                    return NS_E_INVALID_REQUEST;
                };
                // a packet from before a SetRange, or of another open file, is not this one's
                if !Arc::ptr_eq(&op.demux, &demux)
                    || read_at != op.generation
                    || generation != op.generation
                {
                    continue;
                }
                match p {
                    Some(p) => op.route(p),
                    None => op.demux_eof = true,
                }
            }
        }
    };
    let out_index = i as u32;
    // The sample's buffer: the application's allocator (called without the reader's lock), or
    // the reader's own.
    let buffer = match alloc {
        Some((a, compressed)) => {
            let mut b: *mut c_void = std::ptr::null_mut();
            let len = ready.data.len() as u32;
            // SAFETY: an IWMReaderAllocatorEx the application gave; calls through its vtable.
            let hr = unsafe {
                let vt = &**(a.as_raw() as *const *const IWMReaderAllocatorEx_Vtbl);
                if compressed {
                    (vt.AllocateForStreamEx)(
                        a.as_raw(),
                        number,
                        len,
                        &mut b,
                        0,
                        0,
                        0,
                        std::ptr::null(),
                    )
                } else {
                    (vt.AllocateForOutputEx)(
                        a.as_raw(),
                        out_index,
                        len,
                        &mut b,
                        0,
                        0,
                        0,
                        std::ptr::null(),
                    )
                }
            };
            drop(a);
            // Windows' reader reports the end of the samples when the allocator fails; the
            // sample stays first in line for a later call.
            if hr.is_err() || b.is_null() {
                give_back(o, i, generation, ready);
                return NS_E_NO_MORE_SAMPLES;
            }
            // SAFETY: the allocator's new INSSBuffer (one reference, ours to hand on).
            let hr = unsafe { wmobj::fill_buffer(b, &ready.data) };
            if hr.is_err() {
                // SAFETY: release the reference we were given.
                unsafe {
                    let vt = &**(b as *const *const IUnknown_Vtbl);
                    (vt.Release)(b);
                }
                give_back(o, i, generation, ready);
                return hr;
            }
            b
        }
        None => wmobj::new_buffer(ready.data),
    };
    // SAFETY: checked out-pointers (output and stream_out are optional).
    unsafe {
        *sample = buffer;
        *pts = ready.pts.max(0) as u64;
        *duration = ready.dur.max(0) as u64;
        *flags = ready.flags;
        if !output.is_null() {
            *output = out_index;
        }
        if !stream_out.is_null() {
            *stream_out = number;
        }
    }
    S_OK
}

unsafe extern "system" fn sr_set_selected(
    this: *mut c_void,
    count: u16,
    numbers: *const u16,
    sel: *const WMT_STREAM_SELECTION,
) -> HRESULT {
    if count == 0 || numbers.is_null() || sel.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, sync);
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return NS_E_INVALID_REQUEST;
    };
    // SAFETY: the caller's arrays of `count` entries.
    let (nums, sels) = unsafe {
        (
            std::slice::from_raw_parts(numbers, count as usize),
            std::slice::from_raw_parts(sel, count as usize),
        )
    };
    if nums.iter().any(|&n| op.stream_index(n).is_none()) {
        return NS_E_INVALID_REQUEST;
    }
    for (&n, s) in nums.iter().zip(sels) {
        let i = op.stream_index(n).unwrap();
        let v = s.0.clamp(SEL_OFF, SEL_ON);
        let stm = &mut op.streams[i];
        if v == SEL_OFF && stm.selected != SEL_OFF {
            op.queued = op
                .queued
                .saturating_sub(stm.queue.iter().map(|p| p.data.len()).sum::<usize>());
            stm.queue.clear();
            stm.ready.clear();
        }
        stm.selected = v;
    }
    S_OK
}

unsafe extern "system" fn sr_get_selected(
    this: *mut c_void,
    number: u16,
    sel: *mut WMT_STREAM_SELECTION,
) -> HRESULT {
    if sel.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *sel = WMT_STREAM_SELECTION(op.streams[i].selected) };
    S_OK
}

unsafe extern "system" fn sr_set_compressed(this: *mut c_void, number: u16, on: BOOL) -> HRESULT {
    let o = from_face!(this, sync);
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return E_INVALIDARG;
    };
    let s = &mut op.streams[i];
    let on = on.as_bool();
    if s.compressed != on {
        s.compressed = on;
        s.ready.clear();
        s.conv = None;
    }
    S_OK
}

unsafe extern "system" fn sr_get_compressed(
    this: *mut c_void,
    number: u16,
    on: *mut BOOL,
) -> HRESULT {
    if on.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *on = op.streams[i].compressed.into() };
    S_OK
}

/// Output settings are not reported (Windows' list of settings and defaults is not
/// documented per output type).
unsafe extern "system" fn sr_get_setting(
    _: *mut c_void,
    _: u32,
    name: PCWSTR,
    ty: *mut WMT_ATTR_DATATYPE,
    _: *mut u8,
    len: *mut u16,
) -> HRESULT {
    if name.is_null() || ty.is_null() || len.is_null() {
        return E_POINTER;
    }
    E_NOTIMPL
}

/// The settings that change nothing here are accepted (discrete output, speaker configuration,
/// video sample durations); others are not implemented.
unsafe extern "system" fn sr_set_setting(
    this: *mut c_void,
    output: u32,
    name: PCWSTR,
    _: WMT_ATTR_DATATYPE,
    _: *const u8,
    _: u16,
) -> HRESULT {
    if name.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    {
        let st = o.lock();
        let Some(op) = st.open.as_ref() else {
            return NS_E_INVALID_REQUEST;
        };
        if output as usize >= op.streams.len() {
            return E_INVALIDARG;
        }
    }
    // SAFETY: the caller's NUL-terminated string.
    let n = String::from_utf16_lossy(unsafe { name.as_wide() });
    match n.as_str() {
        "EnableDiscreteOutput" | "SpeakerConfig" | "VideoSampleDurations" => S_OK,
        _ => E_NOTIMPL,
    }
}

unsafe extern "system" fn sr_output_count(this: *mut c_void, count: *mut u32) -> HRESULT {
    if count.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    // SAFETY: checked out-pointer.
    unsafe { *count = op.streams.len() as u32 };
    S_OK
}

unsafe extern "system" fn sr_get_output_props(
    this: *mut c_void,
    output: u32,
    props: *mut *mut c_void,
) -> HRESULT {
    if props.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(output as usize) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *props = wmobj::new_output_props(s.out_type.clone()) };
    S_OK
}

unsafe extern "system" fn sr_set_output_props(
    this: *mut c_void,
    output: u32,
    props: *mut c_void,
) -> HRESULT {
    if props.is_null() {
        return E_POINTER;
    }
    // read outside the reader's lock (the object may be the application's)
    // SAFETY: the caller's IWMOutputMediaProps.
    let t = match unsafe { wmobj::props_type(props) } {
        Ok(t) => t,
        Err(e) => return e,
    };
    let o = from_face!(this, sync);
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get_mut(output as usize) else {
        return E_INVALIDARG;
    };
    match parse_output(s, &t) {
        Ok(out) => {
            s.out = out;
            s.out_type = t;
            s.output_changed();
            S_OK
        }
        Err(e) => e,
    }
}

unsafe extern "system" fn sr_format_count(
    this: *mut c_void,
    output: u32,
    count: *mut u32,
) -> HRESULT {
    if count.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(output as usize) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *count = s.formats().len() as u32 };
    S_OK
}

unsafe extern "system" fn sr_format(
    this: *mut c_void,
    output: u32,
    index: u32,
    props: *mut *mut c_void,
) -> HRESULT {
    if props.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(output as usize) else {
        return E_INVALIDARG;
    };
    let Some(t) = s.formats().into_iter().nth(index as usize) else {
        return NS_E_INVALID_OUTPUT_FORMAT;
    };
    // SAFETY: checked out-pointer.
    unsafe { *props = wmobj::new_output_props(t) };
    S_OK
}

unsafe extern "system" fn sr_output_for_stream(
    this: *mut c_void,
    number: u16,
    out: *mut u32,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = i as u32 };
    S_OK
}

unsafe extern "system" fn sr_stream_for_output(
    this: *mut c_void,
    output: u32,
    out: *mut u16,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(output as usize) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = s.number };
    S_OK
}

unsafe extern "system" fn sr_max_output(this: *mut c_void, output: u32, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(output as usize) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = s.max_output_size() };
    S_OK
}

unsafe extern "system" fn sr_max_stream(this: *mut c_void, number: u16, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, sync);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = op.streams[i].max_stream_size() };
    S_OK
}

stub!(
    sr_set_range_by_timecode(
        u16,
        *const WMT_TIMECODE_EXTENSION_DATA,
        *const WMT_TIMECODE_EXTENSION_DATA,
    )
);
stub!(sr_set_range_by_frame_ex(u16, u64, i64, *mut u64));

/// Which allocator slot a Set/GetAllocate call names.
enum Slot {
    Output(u32),
    Stream(u16),
}

fn with_slot<R>(
    o: &Obj,
    slot: Slot,
    f: impl FnOnce(&mut Option<IUnknown>) -> R,
) -> Result<R, HRESULT> {
    let mut st = o.lock();
    let Some(op) = st.open.as_mut() else {
        return Err(NS_E_INVALID_REQUEST);
    };
    let s = match slot {
        Slot::Output(n) => op.streams.get_mut(n as usize).map(|s| &mut s.output_alloc),
        Slot::Stream(n) => match op.stream_index(n) {
            Some(i) => Some(&mut op.streams[i].stream_alloc),
            None => None,
        },
    };
    s.map(f).ok_or(E_INVALIDARG)
}

unsafe fn set_alloc(o: &Obj, slot: Slot, a: *mut c_void) -> HRESULT {
    // SAFETY: the caller's allocator (borrowed; the reader keeps its own reference).
    let a = unsafe { IUnknown::from_raw_borrowed(&a) }.cloned();
    // The allocator replaced is released after the reader's lock is gone (its Release is the
    // application's code).
    match with_slot(o, slot, |s| std::mem::replace(s, a)) {
        Ok(old) => {
            drop(old);
            S_OK
        }
        Err(e) => e,
    }
}

unsafe fn get_alloc(o: &Obj, slot: Slot, out: *mut *mut c_void) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    match with_slot(o, slot, |s| s.clone()) {
        Ok(a) => {
            // SAFETY: checked out-pointer; the reference goes to the caller.
            unsafe { *out = a.map_or(std::ptr::null_mut(), |a| a.into_raw()) };
            S_OK
        }
        Err(e) => e,
    }
}

unsafe extern "system" fn sr_set_alloc_output(
    this: *mut c_void,
    n: u32,
    a: *mut c_void,
) -> HRESULT {
    unsafe { set_alloc(from_face!(this, sync), Slot::Output(n), a) }
}
unsafe extern "system" fn sr_get_alloc_output(
    this: *mut c_void,
    n: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { get_alloc(from_face!(this, sync), Slot::Output(n), out) }
}
unsafe extern "system" fn sr_set_alloc_stream(
    this: *mut c_void,
    n: u16,
    a: *mut c_void,
) -> HRESULT {
    unsafe { set_alloc(from_face!(this, sync), Slot::Stream(n), a) }
}
unsafe extern "system" fn sr_get_alloc_stream(
    this: *mut c_void,
    n: u16,
    out: *mut *mut c_void,
) -> HRESULT {
    unsafe { get_alloc(from_face!(this, sync), Slot::Stream(n), out) }
}

static SYNC_VTBL: IWMSyncReader2_Vtbl = IWMSyncReader2_Vtbl {
    base__: IWMSyncReader_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: sync_qi,
            AddRef: sync_add,
            Release: sync_rel,
        },
        Open: sr_open,
        Close: sr_close,
        SetRange: sr_set_range,
        SetRangeByFrame: sr_set_range_by_frame,
        GetNextSample: sr_next_sample,
        SetStreamsSelected: sr_set_selected,
        GetStreamSelected: sr_get_selected,
        SetReadStreamSamples: sr_set_compressed,
        GetReadStreamSamples: sr_get_compressed,
        GetOutputSetting: sr_get_setting,
        SetOutputSetting: sr_set_setting,
        GetOutputCount: sr_output_count,
        GetOutputProps: sr_get_output_props,
        SetOutputProps: sr_set_output_props,
        GetOutputFormatCount: sr_format_count,
        GetOutputFormat: sr_format,
        GetOutputNumberForStream: sr_output_for_stream,
        GetStreamNumberForOutput: sr_stream_for_output,
        GetMaxOutputSampleSize: sr_max_output,
        GetMaxStreamSampleSize: sr_max_stream,
        OpenStream: sr_open_stream,
    },
    SetRangeByTimecode: sr_set_range_by_timecode,
    SetRangeByFrameEx: sr_set_range_by_frame_ex,
    SetAllocateForOutput: sr_set_alloc_output,
    GetAllocateForOutput: sr_get_alloc_output,
    SetAllocateForStream: sr_set_alloc_stream,
    GetAllocateForStream: sr_get_alloc_stream,
};

// ---- IWMProfile3 ----

stub!(pr_version(*mut WMT_VERSION));
stub!(pr_get_str(PWSTR, *mut u32));
stub!(pr_set_str(PCWSTR));
stub!(pr_ptr(*mut c_void));
stub!(pr_u16(u16));
stub!(pr_new_stream(*const GUID, *mut *mut c_void));
stub!(pr_count(*mut u32));
stub!(pr_get_idx(u32, *mut *mut c_void));
stub!(pr_new(*mut *mut c_void));
stub!(pr_guid(*mut GUID));
stub!(pr_storage(*mut WMT_STORAGE_FORMAT));
stub!(pr_set_storage(WMT_STORAGE_FORMAT));
stub!(pr_none());
stub!(pr_packets(u64, *mut u64));

unsafe extern "system" fn pr_stream_count(this: *mut c_void, count: *mut u32) -> HRESULT {
    if count.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, profile);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    // SAFETY: checked out-pointer.
    unsafe { *count = op.streams.len() as u32 };
    S_OK
}

fn config_of(s: &Stm) -> *mut c_void {
    wmobj::new_stream_config(s.number, s.bitrate, s.native.clone())
}

unsafe extern "system" fn pr_stream(
    this: *mut c_void,
    index: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, profile);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(s) = op.streams.get(index as usize) else {
        return E_INVALIDARG;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = config_of(s) };
    S_OK
}

unsafe extern "system" fn pr_stream_by_number(
    this: *mut c_void,
    number: u16,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    let o = from_face!(this, profile);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    let Some(i) = op.stream_index(number) else {
        return NS_E_NO_STREAM;
    };
    // SAFETY: checked out-pointer.
    unsafe { *out = config_of(&op.streams[i]) };
    S_OK
}

static PROFILE_VTBL: IWMProfile3_Vtbl = IWMProfile3_Vtbl {
    base__: IWMProfile2_Vtbl {
        base__: IWMProfile_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: prof_qi,
                AddRef: prof_add,
                Release: prof_rel,
            },
            GetVersion: pr_version,
            GetName: pr_get_str,
            SetName: pr_set_str,
            GetDescription: pr_get_str,
            SetDescription: pr_set_str,
            GetStreamCount: pr_stream_count,
            GetStream: pr_stream,
            GetStreamByNumber: pr_stream_by_number,
            RemoveStream: pr_ptr,
            RemoveStreamByNumber: pr_u16,
            AddStream: pr_ptr,
            ReconfigStream: pr_ptr,
            CreateNewStream: pr_new_stream,
            GetMutualExclusionCount: pr_count,
            GetMutualExclusion: pr_get_idx,
            RemoveMutualExclusion: pr_ptr,
            AddMutualExclusion: pr_ptr,
            CreateNewMutualExclusion: pr_new,
        },
        GetProfileID: pr_guid,
    },
    GetStorageFormat: pr_storage,
    SetStorageFormat: pr_set_storage,
    GetBandwidthSharingCount: pr_count,
    GetBandwidthSharing: pr_get_idx,
    RemoveBandwidthSharing: pr_ptr,
    AddBandwidthSharing: pr_ptr,
    CreateNewBandwidthSharing: pr_new,
    GetStreamPrioritization: pr_new,
    SetStreamPrioritization: pr_ptr,
    RemoveStreamPrioritization: pr_none,
    CreateNewStreamPrioritization: pr_new,
    GetExpectedPacketCount: pr_packets,
};

// ---- IWMHeaderInfo3 ----

/// The file-level attributes reported: (name, type, value bytes).
fn attributes(op: &Opened) -> [(&'static str, WMT_ATTR_DATATYPE, Vec<u8>); 2] {
    [
        (
            "Duration",
            WMT_TYPE_QWORD,
            (op.duration as u64).to_le_bytes().to_vec(),
        ),
        ("Seekable", WMT_TYPE_BOOL, 1u32.to_le_bytes().to_vec()),
    ]
}

unsafe extern "system" fn hi_count(this: *mut c_void, stream: u16, count: *mut u16) -> HRESULT {
    if count.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, header);
    let st = o.lock();
    let n = match st.open.as_ref() {
        Some(_) if stream == 0 => 2,
        _ => 0,
    };
    // SAFETY: checked out-pointer.
    unsafe { *count = n };
    S_OK
}

/// Writes an attribute value with the size protocol: a null `value` asks for the size; a short
/// buffer gets ASF_E_BUFFERTOOSMALL and the size (the type untouched).
unsafe fn put_value(
    ty_in: WMT_ATTR_DATATYPE,
    v: &[u8],
    ty: *mut WMT_ATTR_DATATYPE,
    value: *mut u8,
    len: *mut u16,
) -> HRESULT {
    // SAFETY: the caller's out-pointers (len checked by the callers; ty, value optional).
    unsafe {
        if !value.is_null() && (*len as usize) < v.len() {
            *len = v.len() as u16;
            return ASF_E_BUFFERTOOSMALL;
        }
        if !ty.is_null() {
            *ty = ty_in;
        }
        if !value.is_null() {
            std::ptr::copy_nonoverlapping(v.as_ptr(), value, v.len());
        }
        *len = v.len() as u16;
    }
    S_OK
}

#[allow(clippy::too_many_arguments)]
unsafe extern "system" fn hi_by_index(
    this: *mut c_void,
    index: u16,
    stream: *mut u16,
    name: PWSTR,
    name_len: *mut u16,
    ty: *mut WMT_ATTR_DATATYPE,
    value: *mut u8,
    len: *mut u16,
) -> HRESULT {
    if stream.is_null() || name_len.is_null() || len.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, header);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return NS_E_INVALID_REQUEST;
    };
    // SAFETY: checked pointer.
    if unsafe { *stream } != 0 {
        return E_INVALIDARG;
    }
    let attrs = attributes(op);
    let Some((n, t, v)) = attrs.get(index as usize) else {
        return E_INVALIDARG;
    };
    let wide: Vec<u16> = n.encode_utf16().chain([0]).collect();
    // SAFETY: the caller's name buffer of *name_len characters.
    unsafe {
        if !name.is_null() {
            if (*name_len as usize) < wide.len() {
                *name_len = wide.len() as u16;
                return ASF_E_BUFFERTOOSMALL;
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), name.0, wide.len());
        }
        *name_len = wide.len() as u16;
        put_value(*t, v, ty, value, len)
    }
}

unsafe extern "system" fn hi_by_name(
    this: *mut c_void,
    stream: *mut u16,
    name: PCWSTR,
    ty: *mut WMT_ATTR_DATATYPE,
    value: *mut u8,
    len: *mut u16,
) -> HRESULT {
    if stream.is_null() || name.is_null() || len.is_null() {
        return E_INVALIDARG;
    }
    let o = from_face!(this, header);
    let st = o.lock();
    let Some(op) = st.open.as_ref() else {
        return ASF_E_NOTFOUND;
    };
    // SAFETY: checked pointers; the caller's NUL-terminated name.
    unsafe {
        if *stream != 0 {
            return ASF_E_NOTFOUND;
        }
        let n = String::from_utf16_lossy(name.as_wide());
        match attributes(op).iter().find(|(a, _, _)| *a == n) {
            Some((_, t, v)) => put_value(*t, v, ty, value, len),
            None => ASF_E_NOTFOUND,
        }
    }
}

stub!(hi_set_attr(u16, PCWSTR, WMT_ATTR_DATATYPE, *const u8, u16));
stub!(hi_marker(u16, PWSTR, *mut u16, *mut u64));
stub!(hi_add_marker(PCWSTR, u64));
stub!(hi_u16(u16));
stub!(hi_script(u16, PWSTR, *mut u16, PWSTR, *mut u16, *mut u64));
stub!(hi_add_script(PCWSTR, PCWSTR, u64));
stub!(
    hi_codec_info(
        u32,
        *mut u16,
        PWSTR,
        *mut u16,
        PWSTR,
        *mut WMT_CODEC_INFO_TYPE,
        *mut u16,
        *mut u8,
    )
);
stub!(hi_indices(u16, PCWSTR, *const u16, *mut u16, *mut u16));
stub!(
    hi_by_index_ex(u16, u16, PWSTR, *mut u16, *mut WMT_ATTR_DATATYPE, *mut u16, *mut u8, *mut u32)
);
stub!(hi_modify(u16, u16, WMT_ATTR_DATATYPE, u16, *const u8, u32));
stub!(hi_add(u16, PCWSTR, *mut u16, WMT_ATTR_DATATYPE, u16, *const u8, u32));
stub!(hi_delete(u16, u16));
stub!(hi_add_codec(PCWSTR, PCWSTR, WMT_CODEC_INFO_TYPE, u16, *const u8));

unsafe extern "system" fn hi_zero16(_: *mut c_void, out: *mut u16) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked out-pointer.
    unsafe { *out = 0 };
    S_OK
}

unsafe extern "system" fn hi_zero32(_: *mut c_void, out: *mut u32) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked out-pointer.
    unsafe { *out = 0 };
    S_OK
}

static HEADER_VTBL: IWMHeaderInfo3_Vtbl = IWMHeaderInfo3_Vtbl {
    base__: IWMHeaderInfo2_Vtbl {
        base__: IWMHeaderInfo_Vtbl {
            base__: IUnknown_Vtbl {
                QueryInterface: hdr_qi,
                AddRef: hdr_add,
                Release: hdr_rel,
            },
            GetAttributeCount: hi_count,
            GetAttributeByIndex: hi_by_index,
            GetAttributeByName: hi_by_name,
            SetAttribute: hi_set_attr,
            GetMarkerCount: hi_zero16,
            GetMarker: hi_marker,
            AddMarker: hi_add_marker,
            RemoveMarker: hi_u16,
            GetScriptCount: hi_zero16,
            GetScript: hi_script,
            AddScript: hi_add_script,
            RemoveScript: hi_u16,
        },
        GetCodecInfoCount: hi_zero32,
        GetCodecInfo: hi_codec_info,
    },
    GetAttributeCountEx: hi_count,
    GetAttributeIndices: hi_indices,
    GetAttributeByIndexEx: hi_by_index_ex,
    ModifyAttribute: hi_modify,
    AddAttribute: hi_add,
    DeleteAttribute: hi_delete,
    AddCodecInfo: hi_add_codec,
};

// ---- IWMLanguageList, IWMPacketSize2, IWMReaderPlaylistBurn, IWMReaderTimecode ----

stub!(ll_details(u16, PWSTR, *mut u16));
stub!(ll_add(PCWSTR, *mut u16));

static LANG_VTBL: IWMLanguageList_Vtbl = IWMLanguageList_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: lang_qi,
        AddRef: lang_add,
        Release: lang_rel,
    },
    GetLanguageCount: hi_zero16,
    GetLanguageDetails: ll_details,
    AddLanguageByRFC1766String: ll_add,
};

stub!(ps_get(*mut u32));
stub!(ps_set(u32));

static PACKET_VTBL: IWMPacketSize2_Vtbl = IWMPacketSize2_Vtbl {
    base__: IWMPacketSize_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: pkt_qi,
            AddRef: pkt_add,
            Release: pkt_rel,
        },
        GetMaxPacketSize: ps_get,
        SetMaxPacketSize: ps_set,
    },
    GetMinPacketSize: ps_get,
    SetMinPacketSize: ps_set,
};

stub!(pb_init(u32, *const PCWSTR, *mut c_void, *const c_void));
stub!(pb_results(u32, *mut HRESULT));
stub!(pb_cancel());
stub!(pb_end(HRESULT));

static BURN_VTBL: IWMReaderPlaylistBurn_Vtbl = IWMReaderPlaylistBurn_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: burn_qi,
        AddRef: burn_add,
        Release: burn_rel,
    },
    InitPlaylistBurn: pb_init,
    GetInitResults: pb_results,
    Cancel: pb_cancel,
    EndPlaylistBurn: pb_end,
};

stub!(tc_count(u16, *mut u16));
stub!(tc_bounds(u16, u16, *mut u32, *mut u32));

static TIMECODE_VTBL: IWMReaderTimecode_Vtbl = IWMReaderTimecode_Vtbl {
    base__: IUnknown_Vtbl {
        QueryInterface: tc_qi,
        AddRef: tc_add,
        Release: tc_rel,
    },
    GetTimecodeRangeCount: tc_count,
    GetTimecodeRangeBounds: tc_bounds,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_conversion() {
        let out = Pcm {
            float: false,
            bits: 16,
            channels: 1,
            rate: 22050,
        };
        let mut c = AudioConv::new(2, 44100, &out);
        let src: Vec<f32> = (0..200).flat_map(|i| [i as f32 / 400.0, 0.0]).collect();
        let o = c.run(&src);
        assert!((95..=101).contains(&o.len()), "{}", o.len());
        assert_eq!(encode(&[1.0, -1.0], &out), vec![0xff, 0x7f, 0x01, 0x80]);
    }

    fn video_desc(fcc: &[u8; 4], width: u32, height: u32) -> wmdemux::StreamDesc {
        // SAFETY: MFVIDEOFORMAT is a plain Win32 C struct; all-zero is a valid initial state.
        let mut m: windows::Win32::Media::MediaFoundation::MFVIDEOFORMAT =
            unsafe { std::mem::zeroed() };
        m.guidFormat = fourcc(u32::from_le_bytes(*fcc));
        m.videoInfo.dwWidth = width;
        m.videoInfo.dwHeight = height;
        m.compressedInfo.AvgBitrate = 500_000;
        // SAFETY: `m` is an initialized local struct of `size_of_val(&m)` bytes.
        let format = unsafe {
            std::slice::from_raw_parts(&m as *const _ as *const u8, size_of_val(&m)).to_vec()
        };
        wmdemux::StreamDesc {
            major: MAJOR_VIDEO,
            format,
        }
    }

    fn wma_desc() -> wmdemux::StreamDesc {
        wmdemux::StreamDesc {
            major: MAJOR_AUDIO,
            format: wmtypes::wfx(0x161, 2, 44100, 16000, 1487, 16, &[0; 10]),
        }
    }

    #[test]
    fn wmv3_beside_wma_offers_video_compressed_only() {
        for fcc in [b"WMV3", b"WVC1", b"WMVA"] {
            let mut v = stream_of(0, &video_desc(fcc, 320, 240));
            let a = stream_of(1, &wma_desc());
            assert_eq!(v.number, 1);
            assert_eq!(a.number, 2);

            // Retired video codec stays passthrough: compressed only, RGB/YUV rejected.
            assert!(matches!(v.out, Out::Passthrough));
            assert!(!v.decodes());
            assert_eq!(v.out_type, v.native);
            assert_eq!(v.formats(), vec![v.native.clone()]);
            assert!(v.max_output_size() > 0);
            let rgb24 = wmtypes::dmo_video(&WMV_OUTPUTS[9], 320, 240, 0);
            assert_eq!(
                parse_output(&v, &rgb24).err(),
                Some(NS_E_INVALID_OUTPUT_FORMAT)
            );
            assert_eq!(
                parse_output(&v, &a.out_type).err(),
                Some(NS_E_INCOMPATIBLE_FORMAT)
            );
            assert!(matches!(parse_output(&v, &v.native), Ok(Out::Passthrough)));

            // Compressed packets deliver unchanged without invoking a decoder.
            deliver_compressed(
                &mut v,
                Packet {
                    stream: 0,
                    data: vec![1, 2, 3, 4],
                    pts: Some(100_000),
                    duration: Some(400_000),
                    sync: true,
                },
            );
            assert_eq!(v.ready.len(), 1);
            let r = v.ready.pop_front().unwrap();
            assert_eq!(r.data, vec![1, 2, 3, 4]);
            assert_eq!(r.pts, 100_000);
            assert_eq!(r.flags, SF_CLEANPOINT | SF_DISCONTINUITY);

            // Audio beside it is still offered decoded (16-bit PCM).
            assert!(matches!(
                a.out,
                Out::Audio(Pcm {
                    float: false,
                    bits: 16,
                    channels: 2,
                    rate: 44100,
                })
            ));
            assert!(a.decodes());
            assert_eq!(a.out_type.subtype, MEDIASUBTYPE_PCM);
            assert!(!a.formats().is_empty());
            assert_eq!(a.formats()[0].subtype, MEDIASUBTYPE_PCM);
            assert!(matches!(parse_output(&a, &a.out_type), Ok(Out::Audio(_))));
        }

        // WMV2 still decodes and offers uncompressed layouts.
        let wmv2 = stream_of(0, &video_desc(b"WMV2", 320, 240));
        assert!(matches!(wmv2.out, Out::Video(_)));
        assert!(wmv2.decodes());
        assert!(wmv2.formats().len() > 1);
    }
}
