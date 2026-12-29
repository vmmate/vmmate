//! DirectShow source splitters' file side (AVI splitter, WAVE parser): what each output pin offers
//! (DirectShow media types with their format blocks) and where each stream's samples are (offset,
//! size, times in 100 ns units, sync points). Platform-independent and host-tested; the COM side
//! is `com::dshow`. Written from Microsoft's AVI RIFF and WAVE/RIFF references and DirectShow's
//! media type documentation (VIDEOINFOHEADER, WAVEFORMATEX, the FOURCC subtype GUIDs).
//!
//! The file is untrusted: sizes and counts are bounded (the AVI walk's caps in `crate::avi`, at
//! most [`MAX_PACKETS`] packets per file, [`MAX_PACKET`] bytes per packet), every packet lies
//! inside the file, and time arithmetic saturates.

use crate::avi;
use crate::mp4::{Mp4Error, Source};

mod decodebin;
mod mpeg;
pub mod raw;
pub use decodebin::{
    Reorder, decodebin, decoder_input, frame_duration as decodebin_frame_duration, is_mpeg4,
};
pub use mpeg::{
    AudioHeader, FORMAT_MPEG_VIDEO, FORMAT_MPEG2_VIDEO, SUBTYPE_MPEG1_AUDIO_PAYLOAD,
    SUBTYPE_MPEG1_PACKET, SUBTYPE_MPEG1_PAYLOAD, SUBTYPE_MPEG2_VIDEO, mpeg,
};

/// GUIDs as `u128` in `GUID::from_u128` order (Data1 in the top 32 bits).
pub const MEDIATYPE_VIDEO: u128 = 0x73646976_0000_0010_8000_00aa00389b71;
pub const MEDIATYPE_AUDIO: u128 = 0x73647561_0000_0010_8000_00aa00389b71;
pub const FORMAT_VIDEOINFO: u128 = 0x05589f80_c356_11ce_bf01_00aa0055595a;
pub const FORMAT_WAVEFORMATEX: u128 = 0x05589f81_c356_11ce_bf01_00aa0055595a;
pub const SUBTYPE_RGB1: u128 = 0xe436eb78_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB4: u128 = 0xe436eb79_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB8: u128 = 0xe436eb7a_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB565: u128 = 0xe436eb7b_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB555: u128 = 0xe436eb7c_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB24: u128 = 0xe436eb7d_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_RGB32: u128 = 0xe436eb7e_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_ARGB32: u128 = 0x773c9ac0_3274_11d0_b724_00aa006c1a01;

/// Largest packet delivered (bigger AVI chunks are rejected by the AVI walk already).
pub const MAX_PACKET: u32 = 64 << 20;
/// Most packets one file can describe (all streams): fewer in a 32-bit process, whose address
/// space a crafted file must not exhaust (a packet costs 48 bytes here).
#[cfg(target_pointer_width = "64")]
pub const MAX_PACKETS: usize = 4_000_000;
#[cfg(not(target_pointer_width = "64"))]
pub const MAX_PACKETS: usize = 1_000_000;
/// The WAVE parser's packet length: about this much time per sample.
const WAVE_PACKET_HNS: u64 = 2_500_000;
/// WAVE packets never exceed this many bytes.
const WAVE_PACKET_MAX: u64 = 1 << 20;

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;

/// The subtype GUID for a FOURCC or a WAVE format tag (Data1 = the code).
pub fn fourcc_guid(code: u32) -> u128 {
    ((code as u128) << 96) | 0x0000_0010_8000_00aa_0038_9b71
}

/// A DirectShow media type (AM_MEDIA_TYPE without pUnk).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaType {
    pub major: u128,
    pub sub: u128,
    pub fixed: bool,
    pub temporal: bool,
    pub sample_size: u32,
    pub format_type: u128,
    pub format: Vec<u8>,
}

/// One sample of a stream: where its bytes are and when it plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    pub offset: u64,
    pub size: u32,
    /// 100 ns units from the start of the file.
    pub start: i64,
    pub stop: i64,
    pub sync: bool,
    /// The file gave this packet a time (an MPEG packet without a PTS has none: `start` is then
    /// the last known time, for seeking only, and the sample goes out untimed).
    pub timed: bool,
}

/// One output pin's stream.
#[derive(Debug, Clone)]
pub struct Stream {
    /// The pin's name and id.
    pub name: String,
    /// The stream's name for IAMStreamSelect ("Stream(E0)" for MPEG stream id 0xe0).
    pub label: String,
    /// The media types the pin offers, preferred first.
    pub types: Vec<MediaType>,
    pub packets: Vec<Packet>,
    /// Largest packet (the allocator's buffer size); for a decoded stream, the largest
    /// decoded sample.
    pub max_size: u32,
    pub video: bool,
    /// The stream's codec when the filter decodes it (the decoding parser, `decodebin`):
    /// packets are compressed and the types are the decoder's outputs. None: packets go out
    /// as stored.
    pub decode: Option<crate::mp4::Codec>,
    /// The track's language (ISO 639-2), empty when the container has none.
    pub language: String,
}

impl Stream {
    /// The packet to start delivering from for a segment that starts at `start` (100 ns): video
    /// from the last sync point at or before it, audio from the first packet still playing at it.
    pub fn first_packet(&self, start: i64) -> usize {
        if self.video {
            // the last sync point at or before `start` (video packet times follow presentation
            // order, which B pictures make non-monotonic, so this is a scan, not a search)
            self.packets
                .iter()
                .enumerate()
                .filter(|(_, p)| p.sync && p.start <= start)
                .map(|(i, _)| i)
                .next_back()
                .unwrap_or(0)
        } else {
            self.packets.partition_point(|p| p.stop <= start)
        }
    }
}

/// Decoded audio before `seg_start` is not played (the time-0 rule: Opus priming has negative
/// times, `mkv::priming`; pre-roll decoded before a seek target): for `frames` frames at `rate`
/// starting at `start` (100 ns), the frames to drop from the front and the start of the rest.
/// All of them when the chunk ends at or before `seg_start`.
pub fn trim_front(start: i64, frames: usize, rate: u32, seg_start: i64) -> (usize, i64) {
    if start >= seg_start || rate == 0 {
        return (0, start);
    }
    let gap = seg_start.saturating_sub(start) as i128;
    // ceil(gap * rate / 1e7): every frame starting before seg_start goes
    let k = ((gap * rate as i128 + 9_999_999) / 10_000_000).min(frames as i128) as usize;
    let at = start.saturating_add((k as i128 * 10_000_000 / rate as i128) as i64);
    (k, at)
}

/// The packet audio decoding starts at for a segment starting at `start`: the first packet
/// still playing at it, moved back by the codec's pre-roll (packets decoded and dropped by
/// [`trim_front`]): `packets_back` whole packets (Vorbis: the first packet after a reset decodes
/// to nothing) and at least `preroll` (100 ns; Opus: 80 ms, RFC 7845 §4.6) before `start`.
pub fn audio_start(s: &Stream, start: i64, packets_back: usize, preroll: i64) -> usize {
    let mut i = s.first_packet(start).saturating_sub(packets_back);
    let target = start.saturating_sub(preroll);
    while i > 0 && s.packets.get(i).is_some_and(|p| p.start > target) {
        i -= 1;
    }
    i
}

/// The decoding parser's output pins: one per media kind (video, audio) in the order the kinds
/// first appear, each listing the streams it can carry, the first (the container's first track
/// of that kind) the one it starts with. The others are IAMStreamSelect alternatives: a file
/// with two language tracks renders one audio stream, not both mixed (what LAV Splitter and
/// Haali give games on Windows).
pub fn pin_groups(p: &Parsed) -> Vec<Vec<usize>> {
    let mut groups: Vec<(bool, Vec<usize>)> = vec![];
    for (i, s) in p.streams.iter().enumerate() {
        match groups.iter_mut().find(|g| g.0 == s.video) {
            Some(g) => g.1.push(i),
            None => groups.push((s.video, vec![i])),
        }
    }
    groups.into_iter().map(|g| g.1).collect()
}

/// A Windows LCID for an ISO 639-2 language code (IAMStreamSelect::Info); 0 when unknown.
pub fn lcid(language: &str) -> u32 {
    match language {
        "eng" => 0x0409,
        "deu" | "ger" => 0x0407,
        "fra" | "fre" => 0x040c,
        "spa" => 0x0c0a,
        "ita" => 0x0410,
        "jpn" => 0x0411,
        "kor" => 0x0412,
        "rus" => 0x0419,
        "pol" => 0x0415,
        "por" => 0x0816,
        "nld" | "dut" => 0x0413,
        "zho" | "chi" => 0x0804,
        "ces" | "cze" => 0x0405,
        "tur" => 0x041f,
        "swe" => 0x041d,
        "hun" => 0x040e,
        "ukr" => 0x0422,
        _ => 0,
    }
}

/// A parsed file: its streams (one output pin each) and its duration (100 ns).
#[derive(Debug, Clone)]
pub struct Parsed {
    pub streams: Vec<Stream>,
    pub duration: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Not this format, or malformed beyond use.
    Invalid(&'static str),
    /// Reading the source failed.
    Io,
}

impl From<Mp4Error> for Error {
    fn from(e: Mp4Error) -> Error {
        match e {
            Mp4Error::Io => Error::Io,
            Mp4Error::Invalid(s) | Mp4Error::Unsupported(s) => Error::Invalid(s),
        }
    }
}

fn le16(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]) as u32)
}

fn le32(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// `a * b / c` in 128 bits, saturated to i64 (c = 0 gives 0).
fn muldiv(a: u64, b: u64, c: u64) -> i64 {
    if c == 0 {
        return 0;
    }
    ((a as u128 * b as u128) / c as u128).min(i64::MAX as u128) as i64
}

/// A WAVEFORMATEX from a stored format chunk: a PCMWAVEFORMAT (16 bytes) gets a zero cbSize,
/// cbSize is cut to the bytes present. None when it is too short or describes no audio.
fn wave_format(f: &[u8]) -> Option<Vec<u8>> {
    if f.len() < 16 {
        return None;
    }
    let mut w = f[..f.len().min(64 << 10)].to_vec();
    if w.len() < 18 {
        w.truncate(16);
        w.resize(18, 0);
    } else {
        let cb = (le16(&w, 16) as usize).min(w.len() - 18);
        w.truncate(18 + cb);
        w[16..18].copy_from_slice(&(cb as u16).to_le_bytes());
    }
    if le16(&w, 2) == 0 || le32(&w, 4) == 0 {
        return None;
    }
    Some(w)
}

/// The audio media type for a WAVEFORMATEX (`wave_format`'s output).
fn audio_type(wfx: &[u8]) -> MediaType {
    let tag = le16(wfx, 0) as u16;
    let sub = if tag == WAVE_FORMAT_EXTENSIBLE && wfx.len() >= 40 {
        let g = &wfx[24..40];
        u128::from_be_bytes({
            // GUID memory layout (Data1-3 little-endian) to the u128 order
            let mut b = [0u8; 16];
            b[0..4].copy_from_slice(&[g[3], g[2], g[1], g[0]]);
            b[4..6].copy_from_slice(&[g[5], g[4]]);
            b[6..8].copy_from_slice(&[g[7], g[6]]);
            b[8..16].copy_from_slice(&g[8..16]);
            b
        })
    } else {
        fourcc_guid(tag as u32)
    };
    let block = le16(wfx, 12);
    let pcm = tag == 1 || tag == 3 || tag == WAVE_FORMAT_EXTENSIBLE;
    MediaType {
        major: MEDIATYPE_AUDIO,
        sub,
        fixed: pcm,
        temporal: false,
        sample_size: if pcm { block.max(1) } else { 0 },
        format_type: FORMAT_WAVEFORMATEX,
        format: wfx.to_vec(),
    }
}

/// The video media types for an AVI stream (strh scale/rate, strf BITMAPINFOHEADER and what
/// follows it), preferred first.
fn video_types(scale: u32, rate: u32, strf: &[u8]) -> Option<(Vec<MediaType>, bool)> {
    if strf.len() < 40 || le32(strf, 0) < 40 {
        return None;
    }
    let bmi = &strf[..strf.len().min(40 + (64 << 10))];
    let width = le32(bmi, 4) as i32;
    let height = le32(bmi, 8) as i32;
    if width <= 0 || height == 0 || width > 16384 || height.unsigned_abs() > 16384 {
        return None;
    }
    let bits = le16(bmi, 14);
    let compression = le32(bmi, 16);
    let mut format = Vec::with_capacity(48 + bmi.len());
    format.extend_from_slice(&[0u8; 40]); // rcSource, rcTarget, dwBitRate, dwBitErrorRate
    format.extend_from_slice(&muldiv(scale as u64, 10_000_000, rate as u64).to_le_bytes());
    format.extend_from_slice(bmi);
    let mut types = vec![];
    let (subs, compressed): (Vec<u128>, bool) = match compression {
        0 | 3 => (
            match bits {
                1 => vec![SUBTYPE_RGB1],
                4 => vec![SUBTYPE_RGB4],
                8 => vec![SUBTYPE_RGB8],
                16 if compression == 3 && le32(bmi.get(40..).unwrap_or(&[]), 0) == 0xf800 => {
                    vec![SUBTYPE_RGB565]
                }
                16 => vec![SUBTYPE_RGB555],
                24 => vec![SUBTYPE_RGB24],
                32 => vec![SUBTYPE_ARGB32, SUBTYPE_RGB32],
                _ => return None,
            },
            false,
        ),
        c => {
            let raw = matches!(
                &c.to_le_bytes(),
                b"I420" | b"IYUV" | b"YV12" | b"NV12" | b"YUY2" | b"UYVY" | b"YVYU" | b"Y41P"
            );
            (vec![fourcc_guid(c)], !raw)
        }
    };
    for sub in subs {
        types.push(MediaType {
            major: MEDIATYPE_VIDEO,
            sub,
            fixed: false,
            temporal: compressed,
            sample_size: 1,
            format_type: FORMAT_VIDEOINFO,
            format: format.clone(),
        });
    }
    Some((types, compressed))
}

/// An AVI file's streams: one per video or audio stream the splitter can describe.
pub fn avi(src: &mut dyn Source) -> Result<Parsed, Error> {
    let (raw, entries) = avi::parse_raw(src)?;
    if entries.len() > MAX_PACKETS {
        return Err(Error::Invalid("too many chunks"));
    }
    struct Desc {
        stream: Stream,
        scale: u64,
        rate: u64,
        /// CBR audio: time from the byte position (nAvgBytesPerSec)
        avg_bytes: u64,
        clock: u64,
        all_key: bool,
    }
    let mut descs: Vec<Option<Desc>> = Vec::with_capacity(raw.len());
    for (i, s) in raw.iter().enumerate() {
        let kind = s.strh.get(0..4).unwrap_or(&[]);
        // WMV1/WMV2 and MPEG-4 Part 2 video: the decoding parser demultiplexes and decodes the
        // file under the gaps switch (no DirectShow decoder filter of ours for them), so the graph
        // builder goes on to it
        if kind == b"vids"
            && s.strf.len() >= 20
            && (decodebin::is_wmv(le32(&s.strf, 16)) || decodebin::is_mpeg4(le32(&s.strf, 16)))
            && crate::gaps()
        {
            return Err(Error::Invalid(
                "WMV or MPEG-4 Part 2 in AVI: left to the decoding parser",
            ));
        }
        let scale = le32(&s.strh, 20) as u64;
        let rate = le32(&s.strh, 24) as u64;
        let sample_size = le32(&s.strh, 44);
        let name = format!("Stream {i:02}");
        let d = match kind {
            b"vids" if scale != 0 && rate != 0 && s.strh.len() >= 48 => {
                video_types(scale as u32, rate as u32, &s.strf).map(|(types, compressed)| Desc {
                    stream: Stream {
                        name: name.clone(),
                        label: name.clone(),
                        types,
                        packets: vec![],
                        max_size: 0,
                        video: true,
                        decode: None,
                        language: String::new(),
                    },
                    scale,
                    rate,
                    avg_bytes: 0,
                    clock: 0,
                    all_key: !compressed,
                })
            }
            b"auds" if s.strh.len() >= 48 => wave_format(&s.strf).and_then(|wfx| {
                let avg = le32(&wfx, 8) as u64;
                let byte_timed = sample_size != 0 && avg != 0;
                if !byte_timed && (scale == 0 || rate == 0) {
                    return None;
                }
                Some(Desc {
                    stream: Stream {
                        name: name.clone(),
                        label: name.clone(),
                        types: vec![audio_type(&wfx)],
                        packets: vec![],
                        max_size: 0,
                        video: false,
                        decode: None,
                        language: String::new(),
                    },
                    scale,
                    rate,
                    avg_bytes: if byte_timed { avg } else { 0 },
                    clock: 0,
                    all_key: true,
                })
            }),
            _ => None,
        };
        descs.push(d);
    }
    for e in entries {
        let Some(Some(d)) = descs.get_mut(e.stream as usize) else {
            continue;
        };
        let (start, stop) = if d.avg_bytes != 0 {
            let s = muldiv(d.clock, 10_000_000, d.avg_bytes);
            d.clock = d.clock.saturating_add(e.size as u64);
            (s, muldiv(d.clock, 10_000_000, d.avg_bytes))
        } else {
            let s = muldiv(d.clock, d.scale.saturating_mul(10_000_000), d.rate);
            d.clock = d.clock.saturating_add(1);
            (
                s,
                muldiv(d.clock, d.scale.saturating_mul(10_000_000), d.rate),
            )
        };
        if e.size == 0 || e.size > MAX_PACKET {
            continue; // a dropped frame: time passes, nothing to deliver
        }
        d.stream.max_size = d.stream.max_size.max(e.size);
        d.stream.packets.push(Packet {
            offset: e.offset,
            size: e.size,
            start,
            stop,
            sync: e.key || d.all_key,
            timed: true,
        });
    }
    let mut streams = vec![];
    let mut duration = 0i64;
    for mut d in descs.into_iter().flatten() {
        if d.stream.video && !d.stream.packets.iter().any(|p| p.sync) {
            d.stream.packets.iter_mut().for_each(|p| p.sync = true);
        }
        let end = if d.avg_bytes != 0 {
            muldiv(d.clock, 10_000_000, d.avg_bytes)
        } else {
            muldiv(d.clock, d.scale.saturating_mul(10_000_000), d.rate)
        };
        duration = duration.max(end);
        streams.push(d.stream);
    }
    if streams.is_empty() {
        return Err(Error::Invalid("no audio or video stream"));
    }
    Ok(Parsed { streams, duration })
}

/// A RIFF WAVE file: one stream of its 'data' chunk in packets of about a quarter second.
pub fn wave(src: &mut dyn Source) -> Result<Parsed, Error> {
    let len = src.size();
    let mut h = [0u8; 12];
    if len < 12 || !src.read_at(0, &mut h) {
        return Err(Error::Invalid("not a WAVE file"));
    }
    if &h[..4] != b"RIFF" || &h[8..12] != b"WAVE" {
        return Err(Error::Invalid("not a WAVE file"));
    }
    let riff_end = (8u64 + le32(&h, 4) as u64).min(len);
    let mut pos = 12u64;
    let mut wfx = None;
    let mut data = None;
    let mut chunks = 0;
    while pos + 8 <= riff_end && data.is_none() {
        chunks += 1;
        if chunks > 10_000 {
            return Err(Error::Invalid("too many chunks"));
        }
        let mut c = [0u8; 8];
        if !src.read_at(pos, &mut c) {
            return Err(Error::Io);
        }
        let size = le32(&c, 4) as u64;
        let body = pos + 8;
        match &c[..4] {
            b"fmt " if wfx.is_none() => {
                let n = size.min(64 << 10).min(len.saturating_sub(body));
                let mut f = vec![0u8; n as usize];
                if !src.read_at(body, &mut f) {
                    return Err(Error::Io);
                }
                wfx = Some(wave_format(&f).ok_or(Error::Invalid("bad format chunk"))?);
            }
            // a data size past the file (streamed files write 0 or ~0) runs to the end
            b"data" => {
                data = Some((
                    body,
                    if size == 0 {
                        len - body
                    } else {
                        size.min(len - body)
                    },
                ))
            }
            _ => {}
        }
        pos = body.saturating_add(size).saturating_add(size & 1);
    }
    let wfx = wfx.ok_or(Error::Invalid("no format chunk"))?;
    let (data, data_len) = data.ok_or(Error::Invalid("no data chunk"))?;
    let avg = le32(&wfx, 8) as u64;
    let block = (le16(&wfx, 12) as u64).max(1);
    if avg == 0 {
        return Err(Error::Invalid("no byte rate"));
    }
    let data_len = data_len - data_len % block;
    let per = (avg.saturating_mul(WAVE_PACKET_HNS) / 10_000_000).clamp(block, WAVE_PACKET_MAX);
    let per = (per - per % block).max(block).min(u32::MAX as u64);
    if data_len / per > MAX_PACKETS as u64 {
        return Err(Error::Invalid("too long"));
    }
    let mut packets = Vec::with_capacity((data_len / per + 1) as usize);
    let mut at = 0u64;
    while at < data_len {
        let n = per.min(data_len - at);
        packets.push(Packet {
            offset: data + at,
            size: n as u32,
            start: muldiv(at, 10_000_000, avg),
            stop: muldiv(at + n, 10_000_000, avg),
            sync: true,
            timed: true,
        });
        at += n;
    }
    let max_size = packets.iter().map(|p| p.size).max().unwrap_or(block as u32);
    Ok(Parsed {
        streams: vec![Stream {
            name: "output".into(),
            label: "output".into(),
            types: vec![audio_type(&wfx)],
            packets,
            max_size,
            video: false,
            decode: None,
            language: String::new(),
        }],
        duration: muldiv(data_len, 10_000_000, avg),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() & 1 == 1 {
            v.push(0);
        }
        v
    }

    pub fn wav(rate: u32, channels: u16, bits: u16, data: &[u8]) -> Vec<u8> {
        let block = channels * bits / 8;
        let mut f = vec![];
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&channels.to_le_bytes());
        f.extend_from_slice(&rate.to_le_bytes());
        f.extend_from_slice(&(rate * block as u32).to_le_bytes());
        f.extend_from_slice(&block.to_le_bytes());
        f.extend_from_slice(&bits.to_le_bytes());
        let mut body = b"WAVE".to_vec();
        body.extend(chunk(b"fmt ", &f));
        body.extend(chunk(b"data", data));
        chunk(b"RIFF", &body)
    }

    #[test]
    fn wave_test_file_shape() {
        // test.wav of Wine's quartz tests: 44.1 kHz mono 8-bit, 0.1 s
        let f = wav(44100, 1, 8, &vec![0x80; 4410]);
        let p = wave(&mut f.as_slice()).unwrap();
        assert_eq!(p.duration, 1_000_000);
        let s = &p.streams[0];
        assert_eq!(s.name, "output");
        let t = &s.types[0];
        assert_eq!(t.sub, fourcc_guid(1));
        assert!(t.fixed && !t.temporal);
        assert_eq!(t.sample_size, 1);
        assert_eq!(
            t.format,
            [
                1, 0, 1, 0, 0x44, 0xac, 0, 0, 0x44, 0xac, 0, 0, 1, 0, 8, 0, 0, 0
            ]
        );
        assert_eq!(
            s.packets.iter().map(|p| p.size as usize).sum::<usize>(),
            4410
        );
        assert_eq!(s.packets.last().unwrap().stop, 1_000_000);
        assert_eq!(s.first_packet(0), 0);
    }

    #[test]
    fn avi_test_file_shape() {
        let f = crate::avi::tests::sample_avi(true);
        let p = avi(&mut f.as_slice()).unwrap();
        assert_eq!(p.streams.len(), 2);
        let v = &p.streams[0];
        assert!(v.video);
        assert_eq!(v.name, "Stream 00");
        assert_eq!(v.types[0].sub, fourcc_guid(u32::from_le_bytes(*b"I420")));
        assert_eq!(v.types[0].format.len(), 88);
        // AvgTimePerFrame from 1/30 s
        assert_eq!(
            i64::from_le_bytes(v.types[0].format[40..48].try_into().unwrap()),
            333_333
        );
        assert_eq!(p.streams[1].name, "Stream 01");
        assert!(!p.streams[1].video);
    }

    const MP3: &[u8] = include_bytes!("../tests/data/tiny.mp3");
    const MPG: &[u8] = include_bytes!("../tests/data/tiny.mpg");

    #[test]
    fn mp3_elementary_stream() {
        let p = mpeg(&mut MP3.to_vec().as_slice()).unwrap();
        let s = &p.streams[0];
        assert_eq!(s.name, "Audio");
        assert_eq!(s.types.len(), 3);
        assert_eq!(s.types[0].sub, SUBTYPE_MPEG1_AUDIO_PAYLOAD);
        assert_eq!(s.types[1].sub, SUBTYPE_MPEG1_PAYLOAD);
        assert_eq!(s.types[2].sub, fourcc_guid(0x55));
        assert_eq!(s.types[0].format.len(), 40);
        assert_eq!(s.types[2].format.len(), 30);
        // 48 kHz mono, 1152-sample frames (24 ms); the format follows the first frame (the
        // encoder's info frame here, 64 kbit/s: 8000 bytes/s, 192-byte frames)
        assert_eq!(
            &s.types[0].format[..14],
            &[0x50, 0, 1, 0, 0x80, 0xbb, 0, 0, 0x40, 0x1f, 0, 0, 192, 0]
        );
        assert!(s.packets.iter().all(|p| p.size <= 193));
        assert_eq!(s.packets[1].start, 240_000);
        assert!(
            p.duration >= 2_500_000 && p.duration <= 3_200_000,
            "{}",
            p.duration
        );
        // the ID3v2 tag is not a frame
        assert!(s.packets[0].offset > 10);
    }

    #[test]
    fn mpeg1_program_stream() {
        let p = mpeg(&mut MPG.to_vec().as_slice()).unwrap();
        assert_eq!(p.streams.len(), 2);
        let (v, a) = (&p.streams[0], &p.streams[1]);
        assert_eq!((v.name.as_str(), a.name.as_str()), ("Video", "Audio"));
        assert_eq!(v.types[0].sub, SUBTYPE_MPEG1_PAYLOAD);
        assert_eq!(v.types[0].format_type, FORMAT_MPEG_VIDEO);
        // MPEG1VIDEOINFO: the sequence header at its end (12 bytes, no matrices here)
        let f = &v.types[0].format;
        assert_eq!(
            u32::from_le_bytes(f[92..96].try_into().unwrap()) as usize,
            f.len() - 96
        );
        assert_eq!(&f[96..100], &[0, 0, 1, 0xb3]);
        assert_eq!(i64::from_le_bytes(f[40..48].try_into().unwrap()), 400_000);
        assert!(v.packets[0].sync);
        assert_eq!(a.types.len(), 2); // layer II: no MP3 type
        // times start at the file's first PTS
        assert_eq!(v.packets[0].start.min(a.packets[0].start), 0);
        // audio times never run backwards (video follows presentation order)
        for w in a.packets.windows(2) {
            assert!(w[0].start <= w[1].start && w[0].stop <= w[1].stop);
        }
        assert!(v.packets.iter().all(|p| p.start < p.stop));
    }

    #[test]
    fn mpeg2_video_is_refused() {
        let es: &[u8] = include_bytes!("../tests/data/tiny.m1v");
        assert!(mpeg(&mut es.to_vec().as_slice()).is_ok());
        let mut v = es[..12].to_vec();
        v.extend_from_slice(&[0, 0, 1, 0xb5, 0x14, 0x8a, 0, 1, 0, 0]);
        v.extend_from_slice(&es[12..]);
        // MPEG-2 video goes to the built-in decoder with the gap codecs on (the default), and is
        // refused with VMMATE_MEDIA_GAPS=0
        assert_eq!(mpeg(&mut v.as_slice()).is_err(), !crate::gaps());
    }

    #[test]
    fn wave_is_not_mpeg() {
        let f = wav(44100, 1, 8, &vec![0x80; 4410]);
        assert!(mpeg(&mut f.as_slice()).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 11u32;
        let base = crate::avi::tests::sample_avi(true);
        let wbase = wav(8000, 2, 16, &[0; 64]);
        for round in 0..4000 {
            let mut v = match round % 4 {
                0 => base.clone(),
                1 => wbase.clone(),
                2 => MP3.to_vec(),
                _ => MPG.to_vec(),
            };
            for _ in 0..(1 + round % 8) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (seed >> 8) as usize % v.len();
                v[at] = (seed >> 16) as u8;
            }
            if round % 5 == 0 {
                let cut = (seed as usize >> 4) % v.len();
                v.truncate(cut);
            }
            let all = [
                avi(&mut v.as_slice()),
                wave(&mut v.as_slice()),
                mpeg(&mut v.as_slice()),
            ];
            for parsed in all.into_iter().flatten() {
                for s in &parsed.streams {
                    for p in &s.packets {
                        assert!(p.offset + p.size as u64 <= v.len() as u64);
                        assert!(p.size <= s.max_size);
                    }
                    let _ = s.first_packet(parsed.duration / 2);
                }
            }
        }
    }
}

#[cfg(test)]
mod trim_tests {
    use super::*;

    fn audio(times: &[(i64, i64)]) -> Stream {
        Stream {
            name: String::new(),
            label: String::new(),
            types: vec![],
            packets: times
                .iter()
                .map(|&(start, stop)| Packet {
                    offset: 0,
                    size: 1,
                    start,
                    stop,
                    sync: true,
                    timed: true,
                })
                .collect(),
            max_size: 1,
            video: false,
            decode: None,
            language: String::new(),
        }
    }

    /// Opus priming: 312 pre-skip frames (6.5 ms) before time 0 are dropped, the rest starts at 0.
    #[test]
    fn priming_before_time_zero_is_dropped() {
        assert_eq!(trim_front(-65_000, 960, 48_000, 0), (312, 0));
        // a chunk wholly before the segment start: all of it
        assert_eq!(trim_front(-400_000, 960, 48_000, 0).0, 960);
        // at or after the start: untouched
        assert_eq!(trim_front(0, 960, 48_000, 0), (0, 0));
        assert_eq!(trim_front(5, 960, 48_000, 0), (0, 5));
        // a seek into the middle of a chunk: sample accurate
        let (k, at) = trim_front(10_000_000, 48_000, 48_000, 15_000_000);
        assert_eq!((k, at), (24_000, 15_000_000));
        // no rate: nothing dropped (never a division by zero)
        assert_eq!(trim_front(-1, 10, 0, 0), (0, -1));
        // extremes saturate instead of overflowing
        let _ = trim_front(i64::MIN, usize::MAX, u32::MAX, i64::MAX);
    }

    #[test]
    fn audio_start_backs_up_for_pre_roll() {
        // 20 ms packets from -6.5 ms
        let t: Vec<(i64, i64)> = (0..20)
            .map(|i| (-65_000 + i * 200_000, -65_000 + (i + 1) * 200_000))
            .collect();
        let s = audio(&t);
        // the stream start: the first packet, whatever the pre-roll
        assert_eq!(audio_start(&s, 0, 1, 800_000), 0);
        // 200 ms: the packet playing at it is 1; Vorbis one more back
        assert_eq!(s.first_packet(2_000_000), 10);
        assert_eq!(audio_start(&s, 2_000_000, 1, 0), 9);
        // Opus: 80 ms before 200 ms is 120 ms: packet 6 starts at 113.5 ms
        assert_eq!(audio_start(&s, 2_000_000, 0, 800_000), 6);
        assert_eq!(audio_start(&audio(&[]), 5, 1, 800_000), 0);
    }

    #[test]
    fn one_pin_per_kind() {
        let mut v = audio(&[(0, 1)]);
        v.video = true;
        let a = audio(&[(0, 1)]);
        let p = |streams: Vec<Stream>| Parsed {
            streams,
            duration: 1,
        };
        assert_eq!(
            pin_groups(&p(vec![v.clone(), a.clone(), a.clone()])),
            vec![vec![0], vec![1, 2]]
        );
        assert_eq!(
            pin_groups(&p(vec![a.clone(), v.clone(), a.clone(), v])),
            vec![vec![0, 2], vec![1, 3]]
        );
        assert!(pin_groups(&p(vec![])).is_empty());
        assert_eq!(lcid("deu"), 0x0407);
        assert_eq!(lcid(""), 0);
    }
}
