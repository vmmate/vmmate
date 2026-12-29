//! Matroska and WebM demultiplexing (the EBML structure of RFC 8794, the Matroska elements of
//! RFC 9559, the WebM subset): the tracks, then every block of every cluster indexed into the
//! same per-track sample tables the MP4 and AVI demultiplexers build, so `mp4::Demuxer` reads,
//! interleaves and seeks them. Written from the RFCs.
//!
//! Bounds (a hostile file allocates nothing it cannot back): every element lies inside its
//! parent and the file; header elements (Info, Tracks) at most 16 MB; clusters are walked
//! element by element through a 64 KB read window, reading only block headers (frame data is
//! skipped, never read or held); at most 64 tracks, 4 M samples per file (shared), 1 MB of
//! codec private data, 64 MB per frame, 256 frames per laced block; empty frames are dropped
//! (no sample entry without file bytes behind it).
//!
//! Times: Matroska block timestamps are presentation times in units of the segment's
//! TimestampScale (ns). Tracks use a nanosecond timescale; a sample's `dts` holds its
//! presentation time (Matroska stores no decoding time) and `cts_offset` is 0.

use crate::aac::AudioConfig;
use crate::mp4::{self, Codec, Movie, Mp4Error, SampleInfo, Source, Track};

type Result<T> = std::result::Result<T, Mp4Error>;

const EBML: u32 = 0x1A45_DFA3;
const DOCTYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const DEFAULT_DURATION: u32 = 0x23_E383;
const LANGUAGE: u32 = 0x22_B59C;
const NAME: u32 = 0x536E;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const BIT_DEPTH: u32 = 0x6264;
const CONTENT_ENCODINGS: u32 = 0x6D80;
const CODEC_DELAY: u32 = 0x56AA;
const CLUSTER: u32 = 0x1F43_B675;
const CLUSTER_TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;
const BLOCK_GROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const BLOCK_DURATION: u32 = 0x9B;
const REFERENCE_BLOCK: u32 = 0xFB;

/// Elements that may follow a cluster at segment level: they end an unknown-size cluster.
const SEGMENT_CHILDREN: [u32; 9] = [
    CLUSTER,
    0x114D_9B74, // SeekHead
    INFO,
    TRACKS,
    0x1C53_BB6B, // Cues
    0x1043_A770, // Chapters
    0x1254_C367, // Tags
    0x1941_A469, // Attachments
    EBML,
];

const MAX_HEADER_ELEMENT: u64 = 16 << 20;
/// The read window, and the most of a block read to parse its header (track, time, flags,
/// lace sizes).
const WINDOW: usize = 64 << 10;
const BLOCK_HEAD: u64 = 8 << 10;
/// What a window refill after a jump reads: an element header and a block header.
const JUMP_FILL: usize = BLOCK_HEAD as usize + 4096;
const MAX_TRACKS: usize = 64;
const MAX_SAMPLES: u64 = 4_000_000;
const MAX_CODEC_PRIVATE: u64 = 1 << 20;
const MAX_FRAME: u64 = 64 << 20;
/// Children per cluster (scanned element by element).
const MAX_UNKNOWN_CHILDREN: usize = 1 << 20;

/// Whether the file starts with an EBML header whose DocType is "matroska" or "webm".
pub fn is_matroska(src: &mut dyn Source) -> bool {
    doc_type(src).is_some()
}

/// The EBML header's DocType and where the header ends.
fn doc_type(src: &mut dyn Source) -> Option<(bool, u64)> {
    let (id, size, h) = element_at(src, 0)?;
    if id != EBML || size > 4096 {
        return None;
    }
    let mut b = vec![0u8; size as usize];
    if !src.read_at(h, &mut b) {
        return None;
    }
    let mut webm = None;
    for (id, d) in Elements::new(&b) {
        if id == DOCTYPE {
            let t = d.split(|&c| c == 0).next().unwrap_or(&[]);
            webm = match t {
                b"webm" => Some(true),
                b"matroska" => Some(false),
                _ => None,
            };
        }
    }
    webm.map(|w| (w, h + size))
}

/// A variable-length integer at the start of `d` (RFC 8794 §4): (value without its marker,
/// length); all value bits set means "unknown" (u64::MAX).
fn vint(d: &[u8]) -> Option<(u64, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || d.len() < len {
        return None;
    }
    let mut v = (first as u64) & (0xff >> len);
    for &b in &d[1..len] {
        v = (v << 8) | b as u64;
    }
    let all = (1u64 << (7 * len)) - 1;
    Some((if v == all { u64::MAX } else { v }, len))
}

/// An element ID at the start of `d` (its marker kept, as IDs are written): (id, length).
fn element_id(d: &[u8]) -> Option<(u32, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || d.len() < len {
        return None;
    }
    Some((d[..len].iter().fold(0u32, |a, &b| (a << 8) | b as u32), len))
}

/// The element header at `pos`: (id, data size or u64::MAX, data start).
fn element_at(src: &mut dyn Source, pos: u64) -> Option<(u32, u64, u64)> {
    let len = src.size();
    let n = len.checked_sub(pos)?.min(12) as usize;
    let mut h = [0u8; 12];
    if n < 2 || !src.read_at(pos, &mut h[..n]) {
        return None;
    }
    let (id, il) = element_id(&h[..n])?;
    let (size, sl) = vint(&h[il..n])?;
    Some((id, size, pos + (il + sl) as u64))
}

/// Reads through a window of the file: the many small header reads of a cluster walk cost one
/// read per window, and a read longer than half the window goes straight to the source.
struct Window<'a> {
    src: &'a mut dyn Source,
    start: u64,
    buf: Vec<u8>,
}

impl Source for Window<'_> {
    fn size(&self) -> u64 {
        self.src.size()
    }
    fn read_at(&mut self, offset: u64, out: &mut [u8]) -> bool {
        let n = out.len() as u64;
        if offset >= self.start
            && offset
                .checked_add(n)
                .is_some_and(|e| e <= self.start + self.buf.len() as u64)
        {
            let i = (offset - self.start) as usize;
            out.copy_from_slice(&self.buf[i..i + out.len()]);
            return true;
        }
        if out.len() > WINDOW / 2 {
            return self.src.read_at(offset, out);
        }
        let Some(left) = self.src.size().checked_sub(offset) else {
            return false;
        };
        // a jump past the window (over a big video frame, or backwards) reads only what a block's
        // header needs: a full window per 100 KB frame would read most of a 1080p or 4K file
        let end = self.start + self.buf.len() as u64;
        let near = offset >= self.start && offset <= end + (WINDOW / 4) as u64;
        let want = if near { WINDOW } else { JUMP_FILL }.max(out.len());
        let fill = left.min(want as u64) as usize;
        if fill < out.len() {
            return false;
        }
        self.buf.resize(fill, 0);
        if !self.src.read_at(offset, &mut self.buf) {
            self.buf.clear();
            return false;
        }
        self.start = offset;
        out.copy_from_slice(&self.buf[..out.len()]);
        true
    }
}

/// The child elements of an in-memory element's data, in order; stops at the first malformed
/// or overlong child (and at an unknown size, which only clusters and segments may use).
struct Elements<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Elements<'a> {
    fn new(d: &'a [u8]) -> Self {
        Elements { d, p: 0 }
    }
}

impl<'a> Iterator for Elements<'a> {
    type Item = (u32, &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let rest = &self.d[self.p..];
        let (id, il) = element_id(rest)?;
        let (size, sl) = vint(&rest[il..])?;
        let start = il + sl;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if end > rest.len() {
            return None;
        }
        self.p += end;
        Some((id, &rest[start..end]))
    }
}

fn uint(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0u64, |a, &b| (a << 8) | b as u64)
}

fn float(d: &[u8]) -> f64 {
    match d.len() {
        4 => f32::from_be_bytes(d.try_into().unwrap()) as f64,
        8 => f64::from_be_bytes(d.try_into().unwrap()),
        _ => 0.0,
    }
}

fn text(d: &[u8]) -> String {
    String::from_utf8_lossy(d.split(|&c| c == 0).next().unwrap_or(&[])).into_owned()
}

/// One TrackEntry as read.
#[derive(Default)]
struct Entry {
    number: u64,
    kind: u64,
    codec_id: String,
    private: Vec<u8>,
    default_duration: u64,
    language: String,
    name: String,
    width: u32,
    height: u32,
    rate: f64,
    channels: u32,
    bits: u32,
    encoded: bool,
    /// CodecDelay (ns), when present.
    codec_delay: Option<u64>,
}

fn parse_entry(d: &[u8]) -> Entry {
    let mut e = Entry {
        language: "eng".into(),
        channels: 1,
        rate: 8000.0,
        ..Default::default()
    };
    for (id, v) in Elements::new(d) {
        match id {
            TRACK_NUMBER => e.number = uint(v),
            TRACK_TYPE => e.kind = uint(v),
            CODEC_ID => e.codec_id = text(v),
            CODEC_PRIVATE if v.len() as u64 <= MAX_CODEC_PRIVATE => e.private = v.to_vec(),
            DEFAULT_DURATION => e.default_duration = uint(v),
            LANGUAGE => e.language = text(v),
            NAME => e.name = text(v),
            CONTENT_ENCODINGS => e.encoded = true,
            CODEC_DELAY => e.codec_delay = Some(uint(v)),
            VIDEO => {
                for (id, v) in Elements::new(v) {
                    match id {
                        PIXEL_WIDTH => e.width = uint(v).min(u32::MAX as u64) as u32,
                        PIXEL_HEIGHT => e.height = uint(v).min(u32::MAX as u64) as u32,
                        _ => {}
                    }
                }
            }
            AUDIO => {
                for (id, v) in Elements::new(v) {
                    match id {
                        SAMPLING_FREQUENCY => e.rate = float(v),
                        CHANNELS => e.channels = uint(v).min(255) as u32,
                        BIT_DEPTH => e.bits = uint(v).min(64) as u32,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    e
}

/// A WAVEFORMATEX with `extra` after it (cbSize = its length).
fn wave_format(tag: u16, channels: u32, rate: u32, bits: u16, extra: &[u8]) -> Vec<u8> {
    let channels = channels.clamp(1, 8) as u16;
    let align = if tag == 1 {
        channels * bits.div_ceil(8)
    } else {
        1
    };
    let mut v = Vec::with_capacity(18 + extra.len());
    v.extend_from_slice(&tag.to_le_bytes());
    v.extend_from_slice(&channels.to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&(rate.saturating_mul(align as u32)).to_le_bytes());
    v.extend_from_slice(&align.to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    v.extend_from_slice(extra);
    v
}

/// WAVE_FORMAT_OPUS (MFAudioFormat_Opus's tag).
pub const WAVE_FORMAT_OPUS: u16 = 0x704F;
/// WAVE_FORMAT_OGG_VORBIS_MODE_3_PLUS (mmreg.h): the tag a Vorbis track's WAVEFORMATEX carries,
/// with the Matroska CodecPrivate (the three Xiph-laced headers) after it.
pub const WAVE_FORMAT_VORBIS: u16 = 0x6771;
/// The most header bytes a Vorbis track may carry: WAVEFORMATEX's cbSize is 16-bit (and the
/// engine glue bounds a stream's format to 64 KB).
pub const MAX_VORBIS_PRIVATE: usize = u16::MAX as usize - 18;

/// The priming a track's presentation times are shifted by, in its nanosecond timescale: Opus
/// only (RFC 9559 CodecDelay, else the OpusHead pre-skip at 48 kHz, RFC 7845 §4.2). The first
/// decoded audio then has negative times and the decoders drop it (the time-0 rule).
fn priming(e: &Entry, codec: &Codec) -> i64 {
    let Codec::Audio { wfx } = codec else {
        return 0;
    };
    if wfx.len() < 2 || u16::from_le_bytes([wfx[0], wfx[1]]) != WAVE_FORMAT_OPUS {
        return 0;
    }
    // at most 1 s: a hostile value must not move a whole track
    const MAX: u64 = 1_000_000_000;
    // (the OpusHead pre-skip too: 65535 samples are 1.37 s)
    let ns = match e.codec_delay {
        Some(d) => d,
        None => crate::opus::Head::parse(&e.private).map_or(0, |h| {
            h.pre_skip as u64 * 1_000_000_000 / crate::opus::RATE as u64
        }),
    };
    ns.min(MAX) as i64
}

/// The codec of a track this demultiplexer delivers; None for kinds and codecs it skips
/// (subtitles, Vorbis, compressed content encodings, ...).
fn codec_of(e: &Entry) -> Option<Codec> {
    if e.encoded {
        return None; // header stripping or zlib: the stored bytes are not the frames
    }
    let config = |p: &[u8]| {
        if p.len() <= mp4::MAX_CONFIG {
            p.to_vec()
        } else {
            vec![]
        }
    };
    let video = |fourcc: &[u8; 4], extra: Vec<u8>| Codec::Video {
        format: u32::from_le_bytes(*fourcc),
        width: e.width,
        height: e.height,
        extra,
    };
    let rate = if e.rate.is_finite() && e.rate >= 1.0 {
        e.rate.min(1_536_000.0) as u32
    } else {
        8000
    };
    Some(match (e.kind, e.codec_id.as_str()) {
        (1, "V_VP9") => video(b"VP90", config(&e.private)),
        (1, "V_VP8") => video(b"VP80", config(&e.private)),
        (1, "V_AV1") => video(b"AV01", config(&e.private)),
        (1, "V_MPEG4/ISO/AVC") => mp4::avcc_codec(&e.private, e.width, e.height).ok()?,
        (1, "V_MPEGH/ISO/HEVC") => mp4::hvcc_codec(&e.private, e.width, e.height).ok()?,
        // a BITMAPINFOHEADER: biCompression is the subtype's FOURCC
        (1, "V_MS/VFW/FOURCC") if e.private.len() >= 40 => {
            let c: [u8; 4] = e.private[16..20].try_into().ok()?;
            if u32::from_le_bytes(c) <= 3 {
                return None; // uncompressed RGB: not mapped here
            }
            video(&c, config(&e.private[40..]))
        }
        (2, id) if id.starts_with("A_AAC") => {
            let config = AudioConfig::parse(&e.private).filter(|_| e.private.len() <= 64)?;
            Codec::Aac {
                rate: config.sample_rate.max(rate),
                channels: config.channels().unwrap_or(e.channels),
                config,
            }
        }
        (2, "A_OPUS") if e.private.len() >= 19 && e.private.len() <= 1024 => Codec::Audio {
            wfx: wave_format(WAVE_FORMAT_OPUS, e.channels, 48000, 0, &e.private),
        },
        (2, "A_VORBIS") if e.private.len() <= MAX_VORBIS_PRIVATE => {
            // the headers are checked by the decoder (crate::vorbis); the identification
            // header's channels and rate are what the type says
            let (channels, rate) = crate::vorbis::stream_layout(&e.private)?;
            Codec::Audio {
                wfx: wave_format(WAVE_FORMAT_VORBIS, channels, rate, 0, &e.private),
            }
        }
        (2, "A_MPEG/L3") => Codec::Audio {
            wfx: mp4::mp3_wave_format(e.channels.clamp(1, 2), rate, 16000),
        },
        (2, "A_PCM/INT/LIT") if matches!(e.bits, 8 | 16 | 24 | 32) => Codec::Audio {
            wfx: wave_format(1, e.channels, rate, e.bits as u16, &[]),
        },
        (2, "A_PCM/FLOAT/IEEE") if matches!(e.bits, 32 | 64) => Codec::Audio {
            wfx: wave_format(3, e.channels, rate, e.bits as u16, &[]),
        },
        // a WAVEFORMATEX, taken when its cbSize matches what is stored
        (2, "A_MS/ACM") if e.private.len() >= 18 && e.private.len() <= 1024 => {
            let cb = u16::from_le_bytes([e.private[16], e.private[17]]) as usize;
            if cb != e.private.len() - 18 {
                return None;
            }
            Codec::Audio {
                wfx: e.private.clone(),
            }
        }
        _ => return None,
    })
}

/// Reads a Matroska or WebM file's tracks and indexes its blocks.
pub fn parse(src: &mut dyn Source) -> Result<Movie> {
    let len = src.size();
    let (webm, mut pos) = doc_type(src).ok_or(Mp4Error::Invalid("not Matroska"))?;
    // the first segment (a file with several is rare; later ones are ignored)
    let (seg_data, seg_end) = loop {
        let (id, size, data) = element_at(src, pos).ok_or(Mp4Error::Invalid("no segment"))?;
        if id == SEGMENT {
            let end = if size == u64::MAX {
                len
            } else {
                data.checked_add(size).filter(|&e| e <= len).unwrap_or(len)
            };
            break (data, end);
        }
        if size == u64::MAX {
            return Err(Mp4Error::Invalid("element size"));
        }
        pos = data
            .checked_add(size)
            .ok_or(Mp4Error::Invalid("element size"))?;
    };
    let mut scale = 1_000_000u64;
    let mut duration = 0f64;
    let mut entries: Vec<(Entry, Codec)> = vec![];
    let mut samples: Vec<Vec<SampleInfo>> = vec![];
    let mut budget = MAX_SAMPLES;
    let mut tracks_seen = false;
    let mut w = Window {
        src,
        start: 0,
        buf: vec![],
    };
    let src = &mut w;
    let mut pos = seg_data;
    while pos < seg_end {
        let Some((id, size, data)) = element_at(src, pos) else {
            break; // trailing garbage or a truncated element: keep what was indexed
        };
        let known = size != u64::MAX;
        let end = if known {
            match data.checked_add(size).filter(|&e| e <= seg_end) {
                Some(e) => e,
                // a truncated last element (an interrupted recording): index what is there
                None if id == CLUSTER => seg_end,
                None => break,
            }
        } else if id == CLUSTER {
            cluster_end(src, data, seg_end)?
        } else {
            return Err(Mp4Error::Unsupported("unknown-size element"));
        };
        if end < data {
            break; // a header running past the segment
        }
        match id {
            INFO | TRACKS => {
                if end - data > MAX_HEADER_ELEMENT {
                    return Err(Mp4Error::Unsupported("header element too large"));
                }
                let mut b = vec![0u8; (end - data) as usize];
                if !src.read_at(data, &mut b) {
                    return Err(Mp4Error::Io);
                }
                if id == INFO {
                    for (id, v) in Elements::new(&b) {
                        match id {
                            TIMESTAMP_SCALE => scale = uint(v).clamp(1, 1_000_000_000),
                            DURATION => duration = float(v),
                            _ => {}
                        }
                    }
                } else if !tracks_seen {
                    tracks_seen = true;
                    for (id, v) in Elements::new(&b) {
                        if id != TRACK_ENTRY {
                            continue;
                        }
                        if entries.len() >= MAX_TRACKS {
                            return Err(Mp4Error::Unsupported("too many tracks"));
                        }
                        let e = parse_entry(v);
                        // Track ids are 32-bit downstream (Track.id): larger numbers would
                        // collide there, so such tracks are not delivered.
                        if e.number == 0
                            || e.number > u32::MAX as u64
                            || entries.iter().any(|(o, _)| o.number == e.number)
                        {
                            continue;
                        }
                        if let Some(c) = codec_of(&e) {
                            entries.push((e, c));
                            samples.push(vec![]);
                        }
                    }
                }
            }
            CLUSTER if tracks_seen => {
                index_cluster(src, data, end, scale, &entries, &mut samples, &mut budget)?;
            }
            _ => {}
        }
        pos = end;
    }
    if entries.is_empty() {
        return Err(Mp4Error::Unsupported("no track of a handled codec"));
    }
    let mut tracks = vec![];
    for ((e, codec), mut s) in entries.into_iter().zip(samples) {
        let default = e.default_duration.min(u32::MAX as u64) as u32;
        fill_durations(&mut s, default);
        let audio = e.kind == 2;
        let shift = priming(&e, &codec);
        if audio {
            for x in &mut s {
                x.sync = true;
            }
        }
        tracks.push(Track {
            id: e.number.min(u32::MAX as u64) as u32,
            codec,
            timescale: 1_000_000_000,
            samples: s,
            shift,
            language: e.language.chars().take(3).collect(),
            name: e.name,
            all_clean: false,
        });
    }
    // Duration: the Info's (in TimestampScale units), else the last sample's end.
    let mut hns = if duration.is_finite() && duration > 0.0 {
        (duration * scale as f64 / 100.0).min(i64::MAX as f64) as i64
    } else {
        0
    };
    if hns == 0 {
        hns = tracks
            .iter()
            .flat_map(|t| {
                t.samples
                    .iter()
                    .map(move |s| t.hns(s.dts.saturating_add(s.duration as i64)))
            })
            .max()
            .unwrap_or(0)
            .max(0);
    }
    Ok(Movie {
        tracks,
        duration: hns,
        mime: if webm {
            "video/webm"
        } else {
            "video/x-matroska"
        },
    })
}

/// Where an unknown-size cluster ends: at the first element that is not one of its children
/// (a segment-level element), or at the segment's end.
fn cluster_end(src: &mut dyn Source, mut pos: u64, seg_end: u64) -> Result<u64> {
    for _ in 0..MAX_UNKNOWN_CHILDREN {
        if pos >= seg_end {
            return Ok(seg_end);
        }
        let Some((id, size, data)) = element_at(src, pos) else {
            return Ok(seg_end.min(pos));
        };
        if SEGMENT_CHILDREN.contains(&id) || size == u64::MAX {
            return Ok(pos);
        }
        pos = match data.checked_add(size) {
            Some(e) if e <= seg_end => e,
            _ => return Ok(seg_end),
        };
    }
    Err(Mp4Error::Unsupported("cluster with too many elements"))
}

/// A small element's value (an unsigned integer: at most 8 bytes), 0 when unreadable.
fn small_uint(src: &mut dyn Source, data: u64, size: u64) -> u64 {
    let mut v = [0u8; 8];
    let n = size.min(8) as usize;
    if src.read_at(data, &mut v[..n]) {
        uint(&v[..n])
    } else {
        0
    }
}

/// The children of the element whose data is `data..end`: (id, data start, data end); stops at
/// an unknown size, a child running past `end`, or an unreadable header.
fn children(
    src: &mut dyn Source,
    data: u64,
    end: u64,
    mut f: impl FnMut(&mut dyn Source, u32, u64, u64) -> Result<()>,
) -> Result<()> {
    let mut pos = data;
    for _ in 0..MAX_UNKNOWN_CHILDREN {
        if pos >= end {
            return Ok(());
        }
        let Some((id, size, d)) = element_at(src, pos) else {
            return Ok(());
        };
        let Some(e) = d
            .checked_add(size)
            .filter(|&e| size != u64::MAX && e <= end)
        else {
            return Ok(());
        };
        f(src, id, d, e)?;
        pos = e;
    }
    Err(Mp4Error::Unsupported("cluster with too many elements"))
}

/// Indexes one cluster's blocks (its data: `data..end` in the file), reading only headers.
fn index_cluster(
    src: &mut dyn Source,
    data: u64,
    end: u64,
    scale: u64,
    entries: &[(Entry, Codec)],
    samples: &mut [Vec<SampleInfo>],
    budget: &mut u64,
) -> Result<()> {
    let mut cluster_time = 0i64;
    let mut head = vec![];
    children(src, data, end, |src, id, d, e| {
        match id {
            CLUSTER_TIMESTAMP => {
                cluster_time = small_uint(src, d, e - d).min(i64::MAX as u64) as i64
            }
            SIMPLE_BLOCK => {
                let b = Blk {
                    at: d,
                    len: e - d,
                    key: None,
                    duration: None,
                };
                block(
                    src,
                    &mut head,
                    b,
                    cluster_time,
                    scale,
                    entries,
                    samples,
                    budget,
                )?;
            }
            BLOCK_GROUP => {
                let (mut blk, mut dur, mut reference) = (None, None, false);
                children(src, d, e, |src, id, gd, ge| {
                    match id {
                        BLOCK => blk = Some((gd, ge - gd)),
                        BLOCK_DURATION => dur = Some(small_uint(src, gd, ge - gd)),
                        REFERENCE_BLOCK => reference = true,
                        _ => {}
                    }
                    Ok(())
                })?;
                if let Some((at, len)) = blk {
                    let b = Blk {
                        at,
                        len,
                        key: Some(!reference),
                        duration: dur,
                    };
                    block(
                        src,
                        &mut head,
                        b,
                        cluster_time,
                        scale,
                        entries,
                        samples,
                        budget,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    })
}

/// A Block or SimpleBlock in the file: its data's place and length; `key` None for a
/// SimpleBlock (its flags say), else whether the group has no reference; the group's
/// BlockDuration.
struct Blk {
    at: u64,
    len: u64,
    key: Option<bool>,
    duration: Option<u64>,
}

/// The frame sizes of a block whose header is `b` (its first bytes) and whose data is `total`
/// bytes: (sizes, header length). Lace sizes must lie in the header read; every size is checked
/// against MAX_FRAME and the block (no overflow, no frame past the block).
fn lace_sizes(b: &[u8], total: u64, p: usize, lacing: u8) -> Result<(Vec<u64>, usize)> {
    let bad = Mp4Error::Invalid("lacing");
    let mut p = p;
    if lacing == 0 {
        return Ok((vec![total - p as u64], p));
    }
    let n = *b.get(p).ok_or(bad)? as usize + 1;
    p += 1;
    let mut sizes = Vec::with_capacity(n);
    match lacing {
        1 => {
            // Xiph: each size but the last as a run of 255s and a final byte
            for _ in 0..n - 1 {
                let mut s = 0u64;
                loop {
                    let x = *b.get(p).ok_or(Mp4Error::Invalid("lacing"))?;
                    p += 1;
                    s += x as u64;
                    if s > MAX_FRAME {
                        return Err(Mp4Error::Invalid("lacing"));
                    }
                    if x != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        3 => {
            // EBML: the first size, then signed differences (no sizes when one frame)
            if n > 1 {
                let (first, l) = vint(b.get(p..).ok_or(Mp4Error::Invalid("lacing"))?)
                    .ok_or(Mp4Error::Invalid("lacing"))?;
                if first > MAX_FRAME {
                    return Err(Mp4Error::Invalid("lacing"));
                }
                p += l;
                let mut s = first as i64;
                sizes.push(first);
                for _ in 1..n - 1 {
                    let (raw, l) = vint(b.get(p..).ok_or(Mp4Error::Invalid("lacing"))?)
                        .ok_or(Mp4Error::Invalid("lacing"))?;
                    p += l;
                    // the signed difference is bounded, not the biased raw value (a 5-8 byte
                    // vint of a small difference is valid); raw < 2^56, bias < 2^55: no overflow
                    let bias = (1i64 << (7 * l - 1)) - 1;
                    let diff = raw as i64 - bias;
                    if diff.unsigned_abs() > MAX_FRAME {
                        return Err(Mp4Error::Invalid("lacing"));
                    }
                    s += diff;
                    if !(0..=MAX_FRAME as i64).contains(&s) {
                        return Err(Mp4Error::Invalid("lacing"));
                    }
                    sizes.push(s as u64);
                }
            }
        }
        _ => {
            // fixed: equal sizes
            let total = total
                .checked_sub(p as u64)
                .ok_or(Mp4Error::Invalid("lacing"))?;
            if !total.is_multiple_of(n as u64) {
                return Err(Mp4Error::Invalid("lacing"));
            }
            sizes = vec![total / n as u64; n - 1];
        }
    }
    // each size is at most MAX_FRAME and there are at most 255: the sum cannot overflow
    let used: u64 = sizes.iter().sum();
    let rest = total
        .checked_sub(p as u64)
        .and_then(|t| t.checked_sub(used))
        .ok_or(Mp4Error::Invalid("lacing"))?;
    sizes.push(rest);
    Ok((sizes, p))
}

/// One Block or SimpleBlock: its frames as samples of its track (empty frames dropped).
#[allow(
    clippy::too_many_arguments,
    reason = "the block, a header buffer and the cluster's state"
)]
fn block(
    src: &mut dyn Source,
    head: &mut Vec<u8>,
    blk: Blk,
    cluster_time: i64,
    scale: u64,
    entries: &[(Entry, Codec)],
    samples: &mut [Vec<SampleInfo>],
    budget: &mut u64,
) -> Result<()> {
    head.resize(blk.len.min(BLOCK_HEAD) as usize, 0);
    if !src.read_at(blk.at, head) {
        return Ok(()); // a truncated block at the end of an interrupted recording
    }
    let b = &head[..];
    let Some((track, tl)) = vint(b) else {
        return Ok(());
    };
    if b.len() < tl + 3 {
        return Ok(());
    }
    let Some(ti) = entries.iter().position(|(e, _)| e.number == track) else {
        return Ok(()); // a track not delivered
    };
    let rel = i16::from_be_bytes([b[tl], b[tl + 1]]) as i64;
    let flags = b[tl + 2];
    let key = blk.key.unwrap_or(flags & 0x80 != 0);
    let (frames, p) = lace_sizes(b, blk.len, tl + 3, (flags >> 1) & 3)?;
    let delivered = frames.iter().filter(|&&f| f > 0).count() as u64;
    if delivered > *budget {
        return Err(Mp4Error::Unsupported("too many samples"));
    }
    *budget -= delivered;
    let (e, _) = &entries[ti];
    let t0 = (cluster_time.saturating_add(rel)).saturating_mul(scale as i64);
    let per = e.default_duration as i64;
    let block_dur = blk
        .duration
        .map(|d| d.saturating_mul(scale).min(u32::MAX as u64) as u32);
    let mut at = blk.at + p as u64;
    for (i, &size) in frames.iter().enumerate() {
        if size > MAX_FRAME {
            return Err(Mp4Error::Unsupported("frame too large"));
        }
        if size > 0 {
            let dur = if frames.len() == 1 {
                block_dur.unwrap_or(0)
            } else {
                per.clamp(0, u32::MAX as i64) as u32
            };
            samples[ti].push(SampleInfo {
                offset: at,
                size: size as u32,
                dts: t0.saturating_add(per.saturating_mul(i as i64)),
                cts_offset: 0,
                duration: dur,
                sync: key,
            });
        }
        at += size;
    }
    Ok(())
}

/// Samples without a duration get the track's default, else the gap to the next presentation
/// time (in presentation order), else the typical gap.
fn fill_durations(s: &mut [SampleInfo], default: u32) {
    if s.iter().all(|x| x.duration != 0) {
        return;
    }
    let mut order: Vec<usize> = (0..s.len()).collect();
    order.sort_by_key(|&i| s[i].dts);
    let mut gaps = vec![0u32; s.len()];
    for w in order.windows(2) {
        gaps[w[0]] = s[w[1]]
            .dts
            .saturating_sub(s[w[0]].dts)
            .clamp(0, u32::MAX as i64) as u32;
    }
    let mut typical: Vec<u32> = gaps.iter().copied().filter(|&g| g > 0).take(64).collect();
    typical.sort_unstable();
    let typical = typical.get(typical.len() / 2).copied().unwrap_or(0);
    for (x, g) in s.iter_mut().zip(gaps) {
        if x.duration == 0 {
            x.duration = if default != 0 {
                default
            } else if g != 0 {
                g
            } else {
                typical
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: u32, data: &[u8]) -> Vec<u8> {
        let mut v = vec![];
        let idb = id.to_be_bytes();
        let skip = idb.iter().position(|&b| b != 0).unwrap_or(3);
        v.extend_from_slice(&idb[skip..]);
        // 8-byte size vint
        v.push(0x01);
        v.extend_from_slice(&(data.len() as u64).to_be_bytes()[1..]);
        v.extend_from_slice(data);
        v
    }

    fn file(blocks: &[Vec<u8>], codec: &str, kind: u8) -> Vec<u8> {
        file_n(blocks, codec, kind, &[1])
    }

    fn file_n(blocks: &[Vec<u8>], codec: &str, kind: u8, number: &[u8]) -> Vec<u8> {
        let mut f = el(EBML, &el(DOCTYPE, b"webm"));
        let mut entry = el(TRACK_NUMBER, number);
        entry.extend(el(TRACK_TYPE, &[kind]));
        entry.extend(el(CODEC_ID, codec.as_bytes()));
        entry.extend(el(DEFAULT_DURATION, &20_000_000u32.to_be_bytes()));
        if kind == 2 {
            let mut head = b"OpusHead".to_vec();
            head.extend_from_slice(&[1, 2, 0x38, 1, 0x80, 0xbb, 0, 0, 0, 0, 0]);
            entry.extend(el(CODEC_PRIVATE, &head));
            entry.extend(el(AUDIO, &el(CHANNELS, &[2])));
        }
        let mut seg = el(INFO, &el(TIMESTAMP_SCALE, &[0x0f, 0x42, 0x40]));
        seg.extend(el(TRACKS, &el(TRACK_ENTRY, &entry)));
        let mut cluster = el(CLUSTER_TIMESTAMP, &[0]);
        for b in blocks {
            cluster.extend(el(SIMPLE_BLOCK, b));
        }
        seg.extend(el(CLUSTER, &cluster));
        f.extend(el(SEGMENT, &seg));
        f
    }

    #[test]
    fn vints() {
        assert_eq!(vint(&[0x81]), Some((1, 1)));
        assert_eq!(vint(&[0x40, 0x02]), Some((2, 2)));
        assert_eq!(vint(&[0xff]), Some((u64::MAX, 1)));
        assert_eq!(vint(&[0x00]), None);
        assert_eq!(element_id(&[0x1a, 0x45, 0xdf, 0xa3]), Some((EBML, 4)));
    }

    #[test]
    fn simple_blocks_and_lacing() {
        // track 1, time 0, key, no lacing, 3 bytes
        let a = vec![0x81, 0, 0, 0x80, 1, 2, 3];
        // track 1, time 40, Xiph lacing: 3 frames of 2, 1, rest(2)
        let b = vec![0x81, 0, 40, 0x02, 2, 2, 1, 9, 9, 8, 7, 7];
        // track 1, time 100, EBML lacing: 3 frames of 2, 3 (diff +1), rest 1
        let c = vec![0x81, 0, 100, 0x06, 2, 0x82, 0xc0, 5, 5, 6, 6, 6, 7];
        // track 1, time 120, fixed lacing: 2 frames of 2
        let d = vec![0x81, 0, 120, 0x04, 1, 4, 4, 3, 3];
        let f = file(&[a, b, c, d], "A_OPUS", 2);
        let m = parse(&mut f.as_slice()).unwrap();
        assert_eq!(m.mime, "video/webm");
        let t = &m.tracks[0];
        let sizes: Vec<u32> = t.samples.iter().map(|s| s.size).collect();
        assert_eq!(sizes, vec![3, 2, 1, 2, 2, 3, 1, 2, 2]);
        // laced frames advance by the default duration (20 ms)
        assert_eq!(t.samples[2].dts, 40_000_000 + 20_000_000);
        let mut d = mp4::Demuxer::new(m);
        let mut src = f.as_slice();
        let s = d.read(&mut src).unwrap().unwrap();
        assert_eq!(s.data, vec![1, 2, 3]);
        assert_eq!(d.read(&mut src).unwrap().unwrap().data, vec![9, 9]);
    }

    #[test]
    fn vp9_track_and_key_frames() {
        let a = vec![0x81, 0, 0, 0x80, 0x82, 0x49];
        let b = vec![0x81, 0, 33, 0x00, 0x86, 0x00];
        let f = file(&[a, b], "V_VP9", 1);
        let m = parse(&mut f.as_slice()).unwrap();
        let t = &m.tracks[0];
        assert!(
            matches!(t.codec, Codec::Video { format, .. } if format == u32::from_le_bytes(*b"VP90"))
        );
        assert!(t.samples[0].sync && !t.samples[1].sync);
        assert_eq!(t.hns(t.samples[1].dts), 330_000);
    }

    #[test]
    fn bad_lacing_is_an_error_not_a_panic() {
        // EBML lacing whose sizes exceed the block
        let c = vec![0x81, 0, 0, 0x06, 2, 0xff, 0xc0];
        let f = file(&[c], "A_OPUS", 2);
        assert!(parse(&mut f.as_slice()).is_err());
    }

    #[test]
    fn lacing_edge_cases() {
        // EBML lacing, one frame (lace count 0): no sizes are coded, the frame is the rest
        let one = vec![0x81, 0, 0, 0x86, 0, 1, 2, 3];
        let m = parse(&mut file(&[one], "A_OPUS", 2).as_slice()).unwrap();
        let sizes: Vec<u32> = m.tracks[0].samples.iter().map(|s| s.size).collect();
        assert_eq!(sizes, vec![3]);
        // EBML lacing with huge 8-byte differences: rejected, never an overflow
        let mut big = vec![0x81, 0, 0, 0x06, 4, 0x81];
        for _ in 0..3 {
            big.extend_from_slice(&[0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe]);
        }
        assert!(parse(&mut file(&[big], "A_OPUS", 2).as_slice()).is_err());
        // Xiph lacing whose sizes run past the block: rejected
        let mut xiph = vec![0x81, 0, 0, 0x02, 1];
        xiph.extend(std::iter::repeat_n(255u8, 7000));
        assert!(parse(&mut file(&[xiph], "A_OPUS", 2).as_slice()).is_err());
    }

    #[test]
    fn empty_frames_make_no_samples() {
        // fixed lacing of 256 empty frames, many times: no sample entries at all
        let blocks = vec![vec![0x81, 0, 0, 0x84, 255]; 2000];
        let m = parse(&mut file(&blocks, "A_OPUS", 2).as_slice()).unwrap();
        assert!(m.tracks[0].samples.is_empty());
    }

    #[test]
    fn track_numbers_beyond_32_bits_are_not_delivered() {
        let a = vec![0x81, 0, 0, 0x80, 1, 2, 3];
        let f = file_n(&[a], "A_OPUS", 2, &[1, 0, 0, 0, 1]);
        assert!(parse(&mut f.as_slice()).is_err(), "no deliverable track");
    }

    /// Indexing reads block headers only: a cluster of big frames costs a few windows, not the
    /// frames' bytes.
    #[test]
    fn index_reads_headers_not_frames() {
        struct Counting<'a>(&'a [u8], u64);
        impl Source for Counting<'_> {
            fn size(&self) -> u64 {
                self.0.len() as u64
            }
            fn read_at(&mut self, o: u64, b: &mut [u8]) -> bool {
                self.1 += b.len() as u64;
                let mut s = self.0;
                s.read_at(o, b)
            }
        }
        let mut frame = vec![0x81, 0, 0, 0x80];
        frame.resize(1 << 20, 7);
        let f = file(&vec![frame; 8], "A_OPUS", 2);
        let mut src = Counting(&f, 0);
        let m = parse(&mut src).unwrap();
        assert_eq!(m.tracks[0].samples.len(), 8);
        assert!(src.1 < 1 << 20, "read {} bytes of an 8 MB file", src.1);
    }

    /// 1080p-sized frames (100 KB, past the window) cost a block header's
    /// read each, not a 64 KB window each.
    #[test]
    fn index_reads_little_of_big_video_frames() {
        struct Counting<'a>(&'a [u8], u64);
        impl Source for Counting<'_> {
            fn size(&self) -> u64 {
                self.0.len() as u64
            }
            fn read_at(&mut self, o: u64, b: &mut [u8]) -> bool {
                self.1 += b.len() as u64;
                let mut s = self.0;
                s.read_at(o, b)
            }
        }
        let mut frame = vec![0x81, 0, 0, 0x80];
        frame.resize(100 << 10, 7);
        let f = file(&vec![frame; 40], "A_OPUS", 2);
        let mut src = Counting(&f, 0);
        let m = parse(&mut src).unwrap();
        assert_eq!(m.tracks[0].samples.len(), 40);
        assert!(
            src.1 < 40 * (20 << 10),
            "read {} bytes for 40 frames",
            src.1
        );
    }

    /// EBML lacing differences in long vints (here 8 bytes for +3 and -3)
    /// are valid; only the signed difference is bounded.
    #[test]
    fn ebml_lacing_long_differences() {
        // 4 frames: first 10 (1 byte), +3 (8-byte vint), -3 (8-byte vint), the rest
        let bias8 = (1u64 << 55) - 1;
        let vint8 = |v: u64| {
            let x = v | (1u64 << 56);
            x.to_be_bytes().to_vec()
        };
        let mut b = vec![3u8, 0x80 | 10];
        b.extend(vint8(bias8 + 3));
        b.extend(vint8(bias8 - 3));
        let head_len = b.len();
        let total = (head_len + 10 + 13 + 10 + 7) as u64;
        let (sizes, p) = lace_sizes(&b, total, 0, 3).unwrap();
        assert_eq!(p, head_len);
        assert_eq!(sizes, vec![10, 13, 10, 7]);
        // a difference past the frame cap is still refused
        let mut big = vec![2u8, 0x80 | 10];
        big.extend(vint8(bias8 + MAX_FRAME + 1));
        assert!(lace_sizes(&big, u64::MAX >> 8, 0, 3).is_err());
    }

    #[test]
    fn garbage_never_panics() {
        let base = file(
            &[vec![0x81, 0, 0, 0x06, 2, 0x82, 0xc0, 5, 5, 6, 6, 6, 7]],
            "A_OPUS",
            2,
        );
        let mut seed = 11u32;
        for round in 0..3000 {
            let mut v = base.clone();
            for _ in 0..(1 + round % 6) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (seed >> 8) as usize % v.len();
                v[at] = (seed >> 16) as u8;
            }
            if round % 7 == 0 {
                v.truncate((seed as usize >> 4) % v.len());
            }
            if let Ok(m) = parse(&mut v.as_slice()) {
                let mut d = mp4::Demuxer::new(m);
                let mut src = v.as_slice();
                for _ in 0..64 {
                    match d.read(&mut src) {
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
        }
    }
}
