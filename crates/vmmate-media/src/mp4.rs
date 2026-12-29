//! MP4 (ISO base media file format, ISO/IEC 14496-12, with the 14496-14/-15 AVC and AAC sample
//! entries) demultiplexing: the movie's sample tables, then samples in decoding order across
//! tracks, H.264 converted from length-prefixed NAL units to an Annex B byte stream (with its
//! parameter sets ahead of every sync sample), as Media Foundation's H.264 decoder takes it.
//! HEVC ('hvc1'/'hev1', ISO/IEC 14496-15) is converted the same way (VPS, SPS and PPS ahead of
//! every sync sample); VP9 ('vp09') and AV1 ('av01') are passed through with their configuration
//! records. Fragmented files (mvex + moof/traf/trun, 14496-12 §8.8) are indexed fragment by
//! fragment into the same sample tables. Written from the standards.

use crate::aac::AudioConfig;

/// Why a file cannot be demultiplexed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mp4Error {
    /// Not an MP4 we understand (no moov, malformed boxes).
    Invalid(&'static str),
    /// A valid file using something not handled (fragments, codecs).
    Unsupported(&'static str),
    /// The byte source failed.
    Io,
}

type Result<T> = std::result::Result<T, Mp4Error>;

/// Random access to the file's bytes.
pub trait Source {
    fn size(&self) -> u64;
    /// Reads exactly `buf.len()` bytes at `offset`; false when it cannot.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool;
}

/// A whole file in memory (tests, small files).
impl Source for &[u8] {
    fn size(&self) -> u64 {
        self.len() as u64
    }
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
        let Ok(o) = usize::try_from(offset) else {
            return false;
        };
        match o.checked_add(buf.len()).and_then(|e| self.get(o..e)) {
            Some(s) => {
                buf.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

/// Track codecs handled.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Codec {
    H264 {
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        nal_length: u8,
        width: u32,
        height: u32,
        /// The AVCDecoderConfigurationRecord as stored (MF_MT_USER_DATA of the stream's type, as
        /// Windows' MPEG-4 source and Wine's give it); empty when over 64 KB.
        avcc: Vec<u8>,
    },
    /// HEVC: `params` holds the VPS, SPS and PPS NAL units (with their two-byte headers) in the
    /// order hvcC lists them; `hvcc` the HEVCDecoderConfigurationRecord as stored (empty when
    /// over 64 KB).
    Hevc {
        params: Vec<Vec<u8>>,
        nal_length: u8,
        width: u32,
        height: u32,
        hvcc: Vec<u8>,
    },
    Aac {
        config: AudioConfig,
        channels: u32,
        rate: u32,
    },
    /// MPEG-4 Part 2 video ('mp4v'): demultiplexed only (samples as stored); its decoder is not
    /// ours. `config`: the esds DecoderSpecificInfo (the VOL header; MF_MT_USER_DATA), empty
    /// when the entry has none.
    Mp4v {
        width: u32,
        height: u32,
        config: Vec<u8>,
    },
    /// Audio passed through as stored, described by a complete WAVEFORMATEX (with its extra
    /// bytes): MP3 in MP4 (MPEGLAYER3WAVEFORMAT), an AVI stream's format block.
    Audio { wfx: Vec<u8> },
    /// Video passed through as stored (AVI): `format` is the subtype's FOURCC, or for
    /// uncompressed RGB its D3DFORMAT number (MFVideoFormat_RGB32 is 22, RGB24 20, ...);
    /// `extra`: bytes after the BITMAPINFOHEADER (MF_MT_USER_DATA), bounded.
    Video {
        format: u32,
        width: u32,
        height: u32,
        extra: Vec<u8>,
    },
}

/// WAVE_FORMAT_MPEGLAYER3's MPEGLAYER3WAVEFORMAT for an MP3 stream: WAVEFORMATEX (block
/// alignment 1, no bits per sample) and its 12 bytes (wID MPEGLAYER3_ID_MPEG, fdwFlags
/// MPEGLAYER3_FLAG_PADDING_ISO, nBlockSize: one frame's bytes, 144 * bit rate / sample rate;
/// nFramesPerBlock 1, nCodecDelay 1393).
pub fn mp3_wave_format(channels: u32, rate: u32, avg_bytes: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(30);
    v.extend_from_slice(&0x55u16.to_le_bytes());
    v.extend_from_slice(&(channels.min(2) as u16).to_le_bytes());
    v.extend_from_slice(&rate.to_le_bytes());
    v.extend_from_slice(&avg_bytes.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes()); // nBlockAlign
    v.extend_from_slice(&0u16.to_le_bytes()); // wBitsPerSample
    v.extend_from_slice(&12u16.to_le_bytes()); // cbSize
    v.extend_from_slice(&1u16.to_le_bytes()); // wID
    v.extend_from_slice(&0u32.to_le_bytes()); // fdwFlags: MPEGLAYER3_FLAG_PADDING_ISO
    let block = if rate > 0 {
        (144 * (avg_bytes.max(1) as u64 * 8) / rate as u64).min(u16::MAX as u64) as u16
    } else {
        417
    };
    v.extend_from_slice(&block.to_le_bytes()); // nBlockSize
    v.extend_from_slice(&1u16.to_le_bytes()); // nFramesPerBlock
    v.extend_from_slice(&1393u16.to_le_bytes()); // nCodecDelay
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampleInfo {
    pub offset: u64,
    pub size: u32,
    /// Decoding time in the track's timescale.
    pub dts: i64,
    /// Composition offset (pts = dts + cts_offset).
    pub cts_offset: i32,
    pub duration: u32,
    pub sync: bool,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub id: u32,
    pub codec: Codec,
    pub timescale: u32,
    pub samples: Vec<SampleInfo>,
    /// Presentation time subtracted (edit list media_time), in the track's timescale.
    pub shift: i64,
    /// Language (ISO 639-2/T, from mdhd).
    pub language: String,
    pub name: String,
    /// Every sample is delivered as a clean point (sync), whatever the table says; seeking
    /// still uses the table. AVI compressed video (see avi.rs).
    pub all_clean: bool,
}

impl Track {
    /// A track-timescale time in 100 ns units.
    pub fn hns(&self, t: i64) -> i64 {
        ((t as i128 * 10_000_000) / self.timescale.max(1) as i128)
            .clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

/// The parsed movie.
#[derive(Debug, Clone)]
pub struct Movie {
    pub tracks: Vec<Track>,
    /// Duration in 100 ns units.
    pub duration: i64,
    /// The container's MIME type ("video/mp4", "video/avi").
    pub mime: &'static str,
}

/// Caps on what a (possibly hostile) file can make us allocate.
const MAX_MOOV: u64 = 256 << 20;
/// Samples in the whole movie, all tracks together (four hours at 240 frames per second; 128 MB
/// of sample table at most), and tracks parsed.
const MAX_SAMPLES: u64 = 4_000_000;
const MAX_TRACKS: usize = 64;
/// The largest sample read (a 16384x16384 intra picture stays far below).
const MAX_SAMPLE_BYTES: u32 = 64 << 20;

struct Reader<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn new(d: &'a [u8]) -> Self {
        Reader { d, p: 0 }
    }
    fn left(&self) -> usize {
        self.d.len() - self.p
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.left() < n {
            return Err(Mp4Error::Invalid("box truncated"));
        }
        let s = &self.d[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn skip(&mut self, n: usize) -> Result<()> {
        self.bytes(n).map(|_| ())
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.bytes(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64> {
        let b = self.bytes(8)?;
        Ok(u64::from_be_bytes(b.try_into().unwrap()))
    }
    /// The child boxes of a container's payload: (type, payload).
    fn boxes(&mut self) -> Result<Vec<([u8; 4], &'a [u8])>> {
        let mut out = vec![];
        while self.left() >= 8 {
            let size = self.u32()? as u64;
            let ty: [u8; 4] = self.bytes(4)?.try_into().unwrap();
            let (header, size) = match size {
                1 => (16u64, self.u64()?),
                0 => (8, (self.left() + 8) as u64),
                s => (8, s),
            };
            if size < header || size - header > self.left() as u64 {
                return Err(Mp4Error::Invalid("box size"));
            }
            out.push((ty, self.bytes((size - header) as usize)?));
        }
        Ok(out)
    }
}

fn child<'a>(boxes: &[([u8; 4], &'a [u8])], ty: &[u8; 4]) -> Option<&'a [u8]> {
    boxes.iter().find(|(t, _)| t == ty).map(|(_, p)| *p)
}

/// A full box's version and the rest.
fn full(p: &[u8]) -> Result<(u8, Reader<'_>)> {
    let mut r = Reader::new(p);
    let v = r.u8()?;
    r.skip(3)?;
    Ok((v, r))
}

/// The count fits in what is left at `each` bytes per entry (hostile counts cannot allocate).
fn count(r: &mut Reader, each: usize) -> Result<usize> {
    let n = r.u32()? as usize;
    if each > 0 && n > r.left() / each {
        return Err(Mp4Error::Invalid("entry count"));
    }
    Ok(n)
}

/// Reads the movie box (moov) of a file.
pub fn parse(src: &mut dyn Source) -> Result<Movie> {
    let len = src.size();
    let mut pos = 0u64;
    let mut moov = None;
    let mut moofs: Vec<(u64, u64)> = vec![];
    while pos + 8 <= len {
        let mut h = [0u8; 16];
        let n = (len - pos).min(16) as usize;
        if !src.read_at(pos, &mut h[..n]) {
            return Err(Mp4Error::Io);
        }
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
        let ty = [h[4], h[5], h[6], h[7]];
        let (header, size) = match size32 {
            1 if n >= 16 => (16, u64::from_be_bytes(h[8..16].try_into().unwrap())),
            1 => return Err(Mp4Error::Invalid("box size")),
            0 => (8, len - pos),
            s => (8, s),
        };
        if size < header || pos.checked_add(size).is_none_or(|e| e > len) {
            return Err(Mp4Error::Invalid("top-level box size"));
        }
        match &ty {
            b"moov" => {
                if size - header > MAX_MOOV {
                    return Err(Mp4Error::Unsupported("movie box too large"));
                }
                let mut b = vec![0u8; (size - header) as usize];
                if !src.read_at(pos + header, &mut b) {
                    return Err(Mp4Error::Io);
                }
                moov = Some(b);
            }
            b"moof" => {
                if moofs.len() >= MAX_FRAGMENTS {
                    return Err(Mp4Error::Unsupported("too many fragments"));
                }
                moofs.push((pos, size));
            }
            _ => {}
        }
        // A file without fragments ends its walk at the movie box (the rest is media data).
        if &ty == b"moov" && !moov.as_deref().is_some_and(has_mvex) {
            break;
        }
        pos += size;
    }
    let moov = moov.ok_or(Mp4Error::Invalid("no movie box"))?;
    let (mut movie, trex) = parse_moov_trex(&moov)?;
    if !moofs.is_empty() {
        let mut budget =
            MAX_SAMPLES.saturating_sub(movie.tracks.iter().map(|t| t.samples.len() as u64).sum());
        let mut end: Vec<i64> = movie
            .tracks
            .iter()
            .map(|t| t.samples.last().map_or(0, |s| s.dts + s.duration as i64))
            .collect();
        for (at, size) in moofs {
            if size > MAX_MOOF {
                return Err(Mp4Error::Unsupported("movie fragment too large"));
            }
            let mut b = vec![0u8; size as usize];
            if !src.read_at(at, &mut b) {
                return Err(Mp4Error::Io);
            }
            let header = if u32::from_be_bytes([b[0], b[1], b[2], b[3]]) == 1 {
                16
            } else {
                8
            };
            parse_moof(
                &b[header..],
                at,
                &trex,
                &mut movie,
                &mut end,
                &mut budget,
                len,
            )?;
        }
        if movie.duration == 0 {
            movie.duration = movie
                .tracks
                .iter()
                .zip(&end)
                .map(|(t, &e)| t.hns(e.saturating_sub(t.shift)))
                .max()
                .unwrap_or(0)
                .max(0);
        }
    }
    Ok(movie)
}

/// Movie fragments indexed per file, and the largest one read (a fragment box holds only sample
/// tables: about 16 bytes per sample).
const MAX_FRAGMENTS: usize = 1 << 20;
const MAX_MOOF: u64 = 16 << 20;

fn has_mvex(moov: &[u8]) -> bool {
    Reader::new(moov)
        .boxes()
        .is_ok_and(|b| child(&b, b"mvex").is_some())
}

/// A track's fragment defaults (trex), by track ID: (duration, size, flags).
type Trex = Vec<(u32, u32, u32, u32)>;

/// sample_is_non_sync_sample in a sample-flags word.
fn flags_sync(flags: u32) -> bool {
    flags & 0x0001_0000 == 0
}

/// One movie fragment's track runs appended to the tracks' sample tables (`moof`: its payload,
/// starting `at` in the file; `end`: each track's next decoding time).
fn parse_moof(
    moof: &[u8],
    at: u64,
    trex: &Trex,
    movie: &mut Movie,
    end: &mut [i64],
    budget: &mut u64,
    file_len: u64,
) -> Result<()> {
    let boxes = Reader::new(moof).boxes()?;
    for (ty, traf) in &boxes {
        if ty != b"traf" {
            continue;
        }
        let kids = Reader::new(traf).boxes()?;
        let mut r = Reader::new(child(&kids, b"tfhd").ok_or(Mp4Error::Invalid("no tfhd"))?);
        let tf_flags = r.u32()? & 0x00ff_ffff;
        let track_id = r.u32()?;
        let Some(ti) = movie.tracks.iter().position(|t| t.id == track_id) else {
            continue; // a track not demultiplexed (another codec or kind)
        };
        let (_, mut dd, mut ds, mut df) = trex
            .iter()
            .copied()
            .find(|t| t.0 == track_id)
            .unwrap_or((track_id, 0, 0, 0));
        let mut base = at;
        if tf_flags & 0x01 != 0 {
            base = r.u64()?;
        }
        if tf_flags & 0x02 != 0 {
            r.u32()?;
        }
        if tf_flags & 0x08 != 0 {
            dd = r.u32()?;
        }
        if tf_flags & 0x10 != 0 {
            ds = r.u32()?;
        }
        if tf_flags & 0x20 != 0 {
            df = r.u32()?;
        }
        if let Some(tfdt) = child(&kids, b"tfdt") {
            let (v, mut r) = full(tfdt)?;
            let t = if v == 1 { r.u64()? } else { r.u32()? as u64 };
            end[ti] = t.min(i64::MAX as u64) as i64;
        }
        let mut data = base;
        for (ty, trun) in &kids {
            if ty != b"trun" {
                continue;
            }
            let mut r = Reader::new(trun);
            let word = r.u32()?;
            let (v, fl) = (word >> 24, word & 0x00ff_ffff);
            let each = 4
                * ((fl & 0x100 != 0) as usize
                    + (fl & 0x200 != 0) as usize
                    + (fl & 0x400 != 0) as usize
                    + (fl & 0x800 != 0) as usize);
            let n = r.u32()? as u64;
            if n > *budget {
                return Err(Mp4Error::Unsupported("too many samples"));
            }
            if fl & 0x01 != 0 {
                data = base.saturating_add_signed(r.u32()? as i32 as i64);
            }
            let first_flags = if fl & 0x04 != 0 { Some(r.u32()?) } else { None };
            if each > 0 && n as usize > r.left() / each {
                return Err(Mp4Error::Invalid("trun count"));
            }
            // Without per-sample sizes every sample has the default size: an empty default
            // would make samples from nothing (a few bytes of trun, millions of entries).
            if fl & 0x200 == 0 && ds == 0 && n > 0 {
                return Err(Mp4Error::Invalid("empty fragment samples"));
            }
            *budget -= n;
            let tr = &mut movie.tracks[ti];
            for i in 0..n {
                let dur = if fl & 0x100 != 0 { r.u32()? } else { dd };
                let size = if fl & 0x200 != 0 { r.u32()? } else { ds };
                let flags = if fl & 0x400 != 0 { r.u32()? } else { df };
                let flags = if i == 0 {
                    first_flags.unwrap_or(flags)
                } else {
                    flags
                };
                let cts = if fl & 0x800 != 0 {
                    let c = r.u32()?;
                    if v == 0 {
                        c.min(i32::MAX as u32) as i32
                    } else {
                        c as i32
                    }
                } else {
                    0
                };
                if data.checked_add(size as u64).is_none_or(|e| e > file_len) {
                    return Err(Mp4Error::Invalid("fragment sample outside the file"));
                }
                if size == 0 {
                    // an empty sample carries nothing to decode: its time passes, no entry
                    end[ti] = end[ti].saturating_add(dur as i64);
                    continue;
                }
                tr.samples.push(SampleInfo {
                    offset: data,
                    size,
                    dts: end[ti],
                    cts_offset: cts,
                    duration: dur,
                    sync: flags_sync(flags),
                });
                data += size as u64;
                end[ti] = end[ti].saturating_add(dur as i64);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
fn parse_moov(moov: &[u8]) -> Result<Movie> {
    parse_moov_trex(moov).map(|m| m.0)
}

/// The movie box: its tracks, and the fragment defaults when it has a movie extends box.
fn parse_moov_trex(moov: &[u8]) -> Result<(Movie, Trex)> {
    let boxes = Reader::new(moov).boxes()?;
    let mut trex = vec![];
    if let Some(mvex) = child(&boxes, b"mvex") {
        for (ty, p) in Reader::new(mvex).boxes()? {
            if &ty == b"trex" && trex.len() < MAX_TRACKS {
                let (_, mut r) = full(p)?;
                let id = r.u32()?;
                r.u32()?; // default_sample_description_index
                trex.push((id, r.u32()?, r.u32()?, r.u32()?));
            }
        }
    }
    let mvhd = child(&boxes, b"mvhd").ok_or(Mp4Error::Invalid("no mvhd"))?;
    let (v, mut r) = full(mvhd)?;
    let (timescale, duration) = if v == 1 {
        r.skip(16)?;
        (r.u32()?, r.u64()?)
    } else {
        r.skip(8)?;
        (r.u32()?, r.u32()? as u64)
    };
    let mut tracks = vec![];
    // Sample entries left for the whole movie: a per-track cap alone lets many small tracks
    // multiply the allocation.
    let mut budget = MAX_SAMPLES;
    for (ty, p) in &boxes {
        if ty == b"trak" {
            if tracks.len() >= MAX_TRACKS {
                return Err(Mp4Error::Unsupported("too many tracks"));
            }
            match parse_trak(p, timescale, &mut budget) {
                Ok(Some(t)) => tracks.push(t),
                Ok(None) => {} // a track kind or codec we do not handle
                Err(e) => return Err(e),
            }
        }
    }
    if tracks.is_empty() {
        return Err(Mp4Error::Unsupported("no track of a handled codec"));
    }
    let duration =
        ((duration as i128 * 10_000_000) / timescale.max(1) as i128).min(i64::MAX as i128) as i64;
    Ok((
        Movie {
            tracks,
            duration,
            mime: "video/mp4",
        },
        trex,
    ))
}

fn parse_trak(trak: &[u8], movie_timescale: u32, budget: &mut u64) -> Result<Option<Track>> {
    let boxes = Reader::new(trak).boxes()?;
    let tkhd = child(&boxes, b"tkhd").ok_or(Mp4Error::Invalid("no tkhd"))?;
    let (v, mut r) = full(tkhd)?;
    r.skip(if v == 1 { 16 } else { 8 })?;
    let id = r.u32()?;
    let mdia = Reader::new(child(&boxes, b"mdia").ok_or(Mp4Error::Invalid("no mdia"))?).boxes()?;
    let (v, mut r) = full(child(&mdia, b"mdhd").ok_or(Mp4Error::Invalid("no mdhd"))?)?;
    r.skip(if v == 1 { 16 } else { 8 })?;
    let timescale = r.u32()?;
    r.skip(if v == 1 { 8 } else { 4 })?;
    let lang = r.u16()?;
    let language: String = (0..3)
        .map(|i| (((lang >> (10 - 5 * i)) & 0x1f) as u8 + 0x60) as char)
        .collect();
    if timescale == 0 {
        return Err(Mp4Error::Invalid("zero timescale"));
    }
    let (_, mut r) = full(child(&mdia, b"hdlr").ok_or(Mp4Error::Invalid("no hdlr"))?)?;
    r.skip(4)?;
    let handler: [u8; 4] = r.bytes(4)?.try_into().unwrap();
    if &handler != b"vide" && &handler != b"soun" {
        return Ok(None);
    }
    r.skip(12)?;
    let name = String::from_utf8_lossy(&r.d[r.p..])
        .trim_end_matches('\0')
        .to_string();
    let minf = Reader::new(child(&mdia, b"minf").ok_or(Mp4Error::Invalid("no minf"))?).boxes()?;
    let stbl = Reader::new(child(&minf, b"stbl").ok_or(Mp4Error::Invalid("no stbl"))?).boxes()?;
    let Some(codec) = parse_stsd(child(&stbl, b"stsd").ok_or(Mp4Error::Invalid("no stsd"))?)?
    else {
        return Ok(None);
    };
    let samples = sample_table(&stbl, budget)?;
    // Edit list: the first edit's media_time is where presentation starts; an initial empty edit
    // delays it.
    let mut shift = 0i64;
    if let Some(edts) = child(&boxes, b"edts") {
        let e = Reader::new(edts).boxes()?;
        if let Some(elst) = child(&e, b"elst") {
            let (v, mut r) = full(elst)?;
            let n = count(&mut r, if v == 1 { 20 } else { 12 })?;
            let mut delay = 0i64;
            for _ in 0..n {
                let (dur, media_time) = if v == 1 {
                    (r.u64()? as i64, r.u64()? as i64)
                } else {
                    (r.u32()? as i64, r.u32()? as i32 as i64)
                };
                r.skip(4)?;
                if media_time == -1 {
                    delay = delay.saturating_add(dur);
                    continue;
                }
                let delay_ts =
                    (delay as i128 * timescale as i128 / movie_timescale.max(1) as i128) as i64;
                shift = media_time.saturating_sub(delay_ts);
                break;
            }
        }
    }
    Ok(Some(Track {
        id,
        codec,
        timescale,
        samples,
        shift,
        language,
        name,
        all_clean: false,
    }))
}

fn parse_stsd(stsd: &[u8]) -> Result<Option<Codec>> {
    let (_, mut r) = full(stsd)?;
    r.u32()?;
    let entries = r.boxes()?;
    let Some((ty, p)) = entries.first() else {
        return Ok(None);
    };
    match ty {
        b"avc1" | b"avc3" => {
            let mut e = Reader::new(p);
            e.skip(24)?;
            let width = e.u16()? as u32;
            let height = e.u16()? as u32;
            e.skip(50)?;
            let kids = e.boxes()?;
            let avcc = child(&kids, b"avcC").ok_or(Mp4Error::Invalid("no avcC"))?;
            avcc_codec(avcc, width, height).map(Some)
        }
        b"hvc1" | b"hev1" => {
            let mut e = Reader::new(p);
            e.skip(24)?;
            let width = e.u16()? as u32;
            let height = e.u16()? as u32;
            e.skip(50)?;
            let kids = e.boxes()?;
            let hvcc = child(&kids, b"hvcC").ok_or(Mp4Error::Invalid("no hvcC"))?;
            hvcc_codec(hvcc, width, height).map(Some)
        }
        // VP9 ('vp09' + vpcC, the VP codec ISO-BMFF binding) and AV1 ('av01' + av1C): passed
        // through; the configuration record (a full box's payload for vpcC) becomes
        // MF_MT_USER_DATA.
        b"vp09" | b"av01" => {
            let mut e = Reader::new(p);
            e.skip(24)?;
            let width = e.u16()? as u32;
            let height = e.u16()? as u32;
            e.skip(50)?;
            let kids = e.boxes().unwrap_or_default();
            let (fourcc, cfg) = if ty == b"vp09" {
                (*b"VP90", child(&kids, b"vpcC"))
            } else {
                (*b"AV01", child(&kids, b"av1C"))
            };
            Ok(Some(Codec::Video {
                format: u32::from_le_bytes(fourcc),
                width,
                height,
                extra: cfg
                    .filter(|c| c.len() <= MAX_CONFIG)
                    .map(<[u8]>::to_vec)
                    .unwrap_or_default(),
            }))
        }
        b"mp4v" => {
            let mut e = Reader::new(p);
            e.skip(24)?;
            let width = e.u16()? as u32;
            let height = e.u16()? as u32;
            e.skip(50)?;
            // 'mp4v' also holds MPEG-1/2 video (esds object types 0x60-0x65, 0x6A): only MPEG-4
            // Part 2 (0x20, or no esds) is M4S2. Its VOL header is a few dozen bytes; a larger
            // one is not carried out of band.
            let esds = e
                .boxes()
                .ok()
                .and_then(|kids| child(&kids, b"esds").map(<[u8]>::to_vec));
            let es = esds.as_deref().and_then(|b| {
                let (_, r) = full(b).ok()?;
                es_descriptor(&r.d[r.p..])
            });
            let config = match (esds.is_some(), es) {
                (_, Some((0x20, info))) => info.filter(|c| c.len() <= 1024).unwrap_or_default(),
                // another object type, or an esds that does not parse: not ours to label
                (true, _) => return Ok(None),
                (false, _) => vec![],
            };
            Ok(Some(Codec::Mp4v {
                width,
                height,
                config,
            }))
        }
        b"mp4a" => {
            let mut e = Reader::new(p);
            e.skip(8)?;
            let version = e.u16()?;
            e.skip(6)?;
            let channels = e.u16()? as u32;
            e.skip(6)?;
            let rate = e.u32()? >> 16;
            match version {
                1 => e.skip(16)?,
                2 => e.skip(36)?,
                _ => {}
            }
            let kids = e.boxes()?;
            let Some(esds) = child(&kids, b"esds").or_else(|| {
                // QuickTime nests esds in a 'wave' box.
                child(&kids, b"wave")
                    .and_then(|w| Reader::new(w).boxes().ok())
                    .and_then(|w| child(&w, b"esds"))
            }) else {
                return Ok(None);
            };
            let (_, r) = full(esds)?;
            // MPEG-1/2 audio (objectTypeIndication 0x6B, 0x69): MP3, passed through.
            if let Some((0x6b | 0x69, _)) = es_descriptor(&r.d[r.p..]) {
                return Ok(Some(mp3_codec(channels, rate, &r.d[r.p..])));
            }
            // An AudioSpecificConfig is a few bytes (CREATE_AAC takes at most 64).
            let Some(asc) = es_descriptor_asc(&r.d[r.p..]).filter(|a| a.len() <= 64) else {
                return Ok(None);
            };
            let Some(config) = AudioConfig::parse(&asc) else {
                return Ok(None);
            };
            let channels = config.channels().unwrap_or(channels);
            Ok(Some(Codec::Aac {
                rate: config.sample_rate.max(rate),
                channels,
                config,
            }))
        }
        // QuickTime's MP3 sample entry
        b".mp3" => {
            let mut e = Reader::new(p);
            e.skip(16)?;
            let channels = e.u16()? as u32;
            e.skip(6)?;
            let rate = e.u32()? >> 16;
            Ok(Some(mp3_codec(channels, rate, &[])))
        }
        _ => Ok(None),
    }
}

/// The largest codec configuration record carried as MF_MT_USER_DATA for passed-through codecs
/// (the glue bounds what follows MFVIDEOFORMAT; vpcC is 8-12 bytes, av1C a few dozen).
pub const MAX_CONFIG: usize = 1024;

/// An H.264 track from its AVCDecoderConfigurationRecord (ISO/IEC 14496-15 §5.3.3).
pub fn avcc_codec(avcc: &[u8], width: u32, height: u32) -> Result<Codec> {
    let mut a = Reader::new(avcc);
    a.skip(4)?;
    let nal_length = (a.u8()? & 3) + 1;
    if nal_length == 3 {
        return Err(Mp4Error::Invalid("NAL length size"));
    }
    let mut sps = vec![];
    for _ in 0..(a.u8()? & 0x1f) {
        let n = a.u16()? as usize;
        sps.push(a.bytes(n)?.to_vec());
    }
    let mut pps = vec![];
    for _ in 0..a.u8()? {
        let n = a.u16()? as usize;
        pps.push(a.bytes(n)?.to_vec());
    }
    Ok(Codec::H264 {
        sps,
        pps,
        nal_length,
        width,
        height,
        avcc: if avcc.len() <= 64 << 10 {
            avcc.to_vec()
        } else {
            vec![]
        },
    })
}

/// An HEVC track from its HEVCDecoderConfigurationRecord (ISO/IEC 14496-15 §8.3.3): the VPS,
/// SPS and PPS arrays (other arrays, e.g. SEI, are skipped).
pub fn hvcc_codec(hvcc: &[u8], width: u32, height: u32) -> Result<Codec> {
    let mut a = Reader::new(hvcc);
    a.skip(21)?;
    let nal_length = (a.u8()? & 3) + 1;
    if nal_length == 3 {
        return Err(Mp4Error::Invalid("NAL length size"));
    }
    let mut params = vec![];
    for _ in 0..a.u8()? {
        let ty = a.u8()? & 0x3f;
        for _ in 0..a.u16()? {
            let n = a.u16()? as usize;
            let nal = a.bytes(n)?;
            if matches!(ty, 32..=34) && !nal.is_empty() {
                params.push(nal.to_vec());
            }
        }
    }
    Ok(Codec::Hevc {
        params,
        nal_length,
        width,
        height,
        hvcc: if hvcc.len() <= 64 << 10 {
            hvcc.to_vec()
        } else {
            vec![]
        },
    })
}

/// An MP3 track's codec: the sample entry's channels and rate, the average bit rate from the
/// esds DecoderConfigDescriptor when it has one (else 128 kbit/s).
fn mp3_codec(channels: u32, rate: u32, esds: &[u8]) -> Codec {
    let channels = channels.clamp(1, 2);
    let avg = es_avg_bitrate(esds).filter(|&b| b > 0).unwrap_or(128_000) / 8;
    Codec::Audio {
        wfx: mp3_wave_format(channels, rate, avg),
    }
}

/// The DecoderConfigDescriptor's avgBitrate (bits per second): objectTypeIndication (1),
/// streamType (1), bufferSizeDB (3), maxBitrate (4), avgBitrate (4).
fn es_avg_bitrate(d: &[u8]) -> Option<u32> {
    let mut r = Reader::new(es_decoder_config(d)?);
    r.skip(9).ok()?;
    r.u32().ok()
}

/// The DecoderSpecificInfo of an ES_Descriptor (esds) whose object type is one of `objects`
/// (ISO/IEC 14496-1 7.2.6): the AudioSpecificConfig for AAC, the VOL header for MPEG-4 video.
fn es_descriptor_asc(d: &[u8]) -> Option<Vec<u8>> {
    es_descriptor_info(d, &[0x40, 0x66, 0x67, 0x68])
}

fn es_descriptor_info(d: &[u8], objects: &[u8]) -> Option<Vec<u8>> {
    match es_descriptor(d)? {
        (object, info) if objects.contains(&object) => info,
        _ => None,
    }
}

/// One descriptor (ISO/IEC 14496-1 8.3.3): its tag and body.
fn es_desc<'a>(r: &mut Reader<'a>) -> Option<(u8, &'a [u8])> {
    let tag = r.u8().ok()?;
    let mut len = 0usize;
    for _ in 0..4 {
        let b = r.u8().ok()?;
        len = (len << 7) | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            break;
        }
    }
    Some((tag, r.bytes(len).ok()?))
}

/// The body of an ES_Descriptor's DecoderConfigDescriptor (tag 4).
fn es_decoder_config(d: &[u8]) -> Option<&[u8]> {
    let mut r = Reader::new(d);
    let (tag, es) = es_desc(&mut r)?;
    if tag != 3 {
        return None;
    }
    let mut r = Reader::new(es);
    r.u16().ok()?;
    let flags = r.u8().ok()?;
    if flags & 0x80 != 0 {
        r.u16().ok()?;
    }
    if flags & 0x40 != 0 {
        let n = r.u8().ok()? as usize;
        r.skip(n).ok()?;
    }
    if flags & 0x20 != 0 {
        r.u16().ok()?;
    }
    while r.left() > 0 {
        let (tag, body) = es_desc(&mut r)?;
        if tag == 4 {
            return Some(body);
        }
    }
    None
}

/// An ES_Descriptor's DecoderConfigDescriptor: its objectTypeIndication and DecoderSpecificInfo.
fn es_descriptor(d: &[u8]) -> Option<(u8, Option<Vec<u8>>)> {
    let desc = es_desc;
    let mut r = Reader::new(d);
    let (tag, es) = desc(&mut r)?;
    if tag != 3 {
        return None;
    }
    let mut r = Reader::new(es);
    r.u16().ok()?;
    let flags = r.u8().ok()?;
    if flags & 0x80 != 0 {
        r.u16().ok()?;
    }
    if flags & 0x40 != 0 {
        let n = r.u8().ok()? as usize;
        r.skip(n).ok()?;
    }
    if flags & 0x20 != 0 {
        r.u16().ok()?;
    }
    while r.left() > 0 {
        let (tag, body) = desc(&mut r)?;
        if tag == 4 {
            let mut d = Reader::new(body);
            let object_type = d.u8().ok()?;
            if d.skip(12).is_err() {
                return Some((object_type, None));
            }
            while d.left() > 0 {
                let Some((t, b)) = desc(&mut d) else { break };
                if t == 5 {
                    return Some((object_type, Some(b.to_vec())));
                }
            }
            return Some((object_type, None));
        }
    }
    None
}

/// Expands stts/ctts/stsc/stsz/stco/stss into one entry per sample.
fn sample_table(stbl: &[([u8; 4], &[u8])], budget: &mut u64) -> Result<Vec<SampleInfo>> {
    // sizes
    let sizes: Vec<u32> = if let Some(stsz) = child(stbl, b"stsz") {
        let (_, mut r) = full(stsz)?;
        let fixed = r.u32()?;
        let n = r.u32()? as u64;
        if n > *budget {
            return Err(Mp4Error::Unsupported("too many samples"));
        }
        if fixed != 0 {
            vec![fixed; n as usize]
        } else {
            if n as usize > r.left() / 4 {
                return Err(Mp4Error::Invalid("stsz count"));
            }
            (0..n).map(|_| r.u32()).collect::<Result<_>>()?
        }
    } else if let Some(stz2) = child(stbl, b"stz2") {
        let (_, mut r) = full(stz2)?;
        r.skip(3)?;
        let bits = r.u8()?;
        let n = r.u32()? as usize;
        if n as u64 > *budget
            || !matches!(bits, 4 | 8 | 16)
            || (n * bits as usize).div_ceil(8) > r.left()
        {
            return Err(Mp4Error::Invalid("stz2"));
        }
        (0..n)
            .map(|i| match bits {
                4 => Ok(((r.d[r.p + i / 2] >> if i % 2 == 0 { 4 } else { 0 }) & 0xf) as u32),
                8 => Ok(r.d[r.p + i] as u32),
                _ => Ok(u16::from_be_bytes([r.d[r.p + 2 * i], r.d[r.p + 2 * i + 1]]) as u32),
            })
            .collect::<Result<_>>()?
    } else {
        return Err(Mp4Error::Invalid("no sample sizes"));
    };
    let n = sizes.len();
    *budget -= n as u64;
    // chunk offsets (more chunks than samples cannot all hold one)
    let offsets: Vec<u64> = if let Some(stco) = child(stbl, b"stco") {
        let (_, mut r) = full(stco)?;
        let c = count(&mut r, 4)?;
        if c > n.max(1) {
            return Err(Mp4Error::Invalid("chunk count"));
        }
        (0..c)
            .map(|_| r.u32().map(|v| v as u64))
            .collect::<Result<_>>()?
    } else if let Some(co64) = child(stbl, b"co64") {
        let (_, mut r) = full(co64)?;
        let c = count(&mut r, 8)?;
        if c > n.max(1) {
            return Err(Mp4Error::Invalid("chunk count"));
        }
        (0..c).map(|_| r.u64()).collect::<Result<_>>()?
    } else {
        return Err(Mp4Error::Invalid("no chunk offsets"));
    };
    // samples per chunk
    let (_, mut r) = full(child(stbl, b"stsc").ok_or(Mp4Error::Invalid("no stsc"))?)?;
    let c = count(&mut r, 12)?;
    // Each entry starts at its own chunk.
    if c > offsets.len() {
        return Err(Mp4Error::Invalid("stsc count"));
    }
    let mut stsc = Vec::with_capacity(c);
    for _ in 0..c {
        let first = r.u32()?;
        let per = r.u32()?;
        r.u32()?;
        // first_chunk numbers start at 1 and increase (one forward walk below).
        if first == 0 || stsc.last().is_some_and(|&(f, _)| first <= f) {
            return Err(Mp4Error::Invalid("stsc order"));
        }
        stsc.push((first, per));
    }
    let mut info = Vec::with_capacity(n);
    let mut s = 0usize;
    let mut e = 0usize; // the stsc entry covering `chunk`
    'chunks: for (ci, &chunk_off) in offsets.iter().enumerate() {
        if s >= n {
            break;
        }
        let chunk = ci as u32 + 1;
        while e + 1 < stsc.len() && stsc[e + 1].0 <= chunk {
            e += 1;
        }
        let per = match stsc.get(e) {
            Some(&(f, per)) if f <= chunk => per,
            _ => 0,
        };
        let mut off = chunk_off;
        for _ in 0..per {
            if s >= n {
                break 'chunks;
            }
            info.push(SampleInfo {
                offset: off,
                size: sizes[s],
                dts: 0,
                cts_offset: 0,
                duration: 0,
                sync: true,
            });
            off = off.saturating_add(sizes[s] as u64);
            s += 1;
        }
    }
    if info.len() != n {
        return Err(Mp4Error::Invalid("sample-to-chunk table"));
    }
    // decoding times
    let (_, mut r) = full(child(stbl, b"stts").ok_or(Mp4Error::Invalid("no stts"))?)?;
    let c = count(&mut r, 8)?;
    let (mut i, mut t) = (0usize, 0i64);
    for _ in 0..c {
        let k = r.u32()? as usize;
        let d = r.u32()?;
        for _ in 0..k {
            if i >= n {
                break;
            }
            info[i].dts = t;
            info[i].duration = d;
            t = t.saturating_add(d as i64);
            i += 1;
        }
    }
    // composition offsets
    if let Some(ctts) = child(stbl, b"ctts") {
        let (_, mut r) = full(ctts)?;
        let c = count(&mut r, 8)?;
        let mut i = 0usize;
        for _ in 0..c {
            let k = r.u32()? as usize;
            let o = r.u32()? as i32; // version 0 is unsigned but stays below 2^31 in practice
            for _ in 0..k {
                if i >= n {
                    break;
                }
                info[i].cts_offset = o;
                i += 1;
            }
        }
    }
    // sync samples
    if let Some(stss) = child(stbl, b"stss") {
        for s in info.iter_mut() {
            s.sync = false;
        }
        let (_, mut r) = full(stss)?;
        let c = count(&mut r, 4)?;
        for _ in 0..c {
            let k = r.u32()? as usize;
            if (1..=n).contains(&k) {
                info[k - 1].sync = true;
            }
        }
    }
    Ok(info)
}

/// A demultiplexed sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    pub track: usize,
    pub data: Vec<u8>,
    /// 100 ns units.
    pub dts: i64,
    pub pts: i64,
    pub duration: i64,
    pub sync: bool,
}

/// Samples of a movie in decoding order across tracks.
pub struct Demuxer {
    pub movie: Movie,
    next: Vec<usize>,
}

impl Demuxer {
    pub fn new(movie: Movie) -> Demuxer {
        let next = vec![0; movie.tracks.len()];
        Demuxer { movie, next }
    }

    /// The next sample (the track whose next sample decodes first), or None at the end.
    pub fn read(&mut self, src: &mut dyn Source) -> Result<Option<Sample>> {
        let pick = (0..self.movie.tracks.len())
            .filter(|&t| self.next[t] < self.movie.tracks[t].samples.len())
            .min_by_key(|&t| {
                let tr = &self.movie.tracks[t];
                tr.hns(tr.samples[self.next[t]].dts.saturating_sub(tr.shift))
            });
        let Some(t) = pick else { return Ok(None) };
        let tr = &self.movie.tracks[t];
        let s = tr.samples[self.next[t]];
        self.next[t] += 1;
        // A size the file cannot hold is not allocated.
        if s.size > MAX_SAMPLE_BYTES
            || s.offset
                .checked_add(s.size as u64)
                .is_none_or(|e| e > src.size())
        {
            return Err(Mp4Error::Invalid("sample outside the file"));
        }
        let mut raw = vec![0u8; s.size as usize];
        if !src.read_at(s.offset, &mut raw) {
            return Err(Mp4Error::Io);
        }
        let data = match &tr.codec {
            Codec::H264 {
                sps,
                pps,
                nal_length,
                ..
            } => {
                let lists = [sps, pps];
                annexb(&raw, *nal_length, s.sync.then_some(&lists[..]))?
            }
            Codec::Hevc {
                params, nal_length, ..
            } => {
                let lists = [params];
                annexb(&raw, *nal_length, s.sync.then_some(&lists[..]))?
            }
            Codec::Aac { .. } | Codec::Mp4v { .. } | Codec::Audio { .. } | Codec::Video { .. } => {
                raw
            }
        };
        Ok(Some(Sample {
            track: t,
            data,
            dts: tr.hns(s.dts.saturating_sub(tr.shift)),
            pts: tr.hns(
                s.dts
                    .saturating_add(s.cts_offset as i64)
                    .saturating_sub(tr.shift),
            ),
            duration: tr.hns(s.duration as i64),
            sync: s.sync || tr.all_clean,
        }))
    }

    /// Positions every track at its last sync sample at or before `time` (100 ns).
    pub fn seek(&mut self, time: i64) {
        // Samples are in decoding order, and presentation times need not increase in it (B
        // frames; Matroska stores presentation times; a fragment's tfdt may restart): the last
        // sync sample in decoding order presented at or before the time, not a binary search.
        for (t, tr) in self.movie.tracks.iter().enumerate() {
            let pts = |s: &SampleInfo| {
                tr.hns(
                    s.dts
                        .saturating_add(s.cts_offset as i64)
                        .saturating_sub(tr.shift),
                )
            };
            self.next[t] = tr
                .samples
                .iter()
                .rposition(|s| s.sync && pts(s) <= time)
                .unwrap_or(0);
        }
    }
}

/// Length-prefixed NAL units to Annex B, parameter sets first when given (lists of NAL units:
/// H.264's SPS then PPS, HEVC's VPS/SPS/PPS).
pub(crate) fn annexb(
    raw: &[u8],
    len_size: u8,
    params: Option<&[&Vec<Vec<u8>>]>,
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    if let Some(lists) = params {
        for n in lists.iter().flat_map(|l| l.iter()) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
    }
    let l = len_size as usize;
    let mut p = 0;
    while p + l <= raw.len() {
        let n = raw[p..p + l]
            .iter()
            .fold(0usize, |a, &b| (a << 8) | b as usize);
        p += l;
        if n > raw.len() - p {
            return Err(Mp4Error::Invalid("NAL length past the sample"));
        }
        if n == 0 {
            continue; // an empty NAL unit would only add a start code
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&raw[p..p + n]);
        p += n;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_conversion() {
        let sps = vec![vec![0x67, 1]];
        let pps = vec![vec![0x68, 2]];
        let raw = [0, 0, 0, 2, 0x65, 9, 0, 0, 0, 1, 0x06];
        assert_eq!(
            annexb(&raw, 4, Some(&[&sps, &pps][..])).unwrap(),
            vec![
                0, 0, 0, 1, 0x67, 1, 0, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 9, 0, 0, 0, 1, 0x06
            ]
        );
        assert!(annexb(&[0, 0, 0, 9, 1], 4, None).is_err());
    }

    #[test]
    fn es_descriptor() {
        // ES_Descriptor > DecoderConfigDescriptor(0x40) > DecSpecificInfo 12 08
        let d = [
            3, 25, 0, 1, 0, 4, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 2, 0x12, 0x08,
            6, 1, 2,
        ];
        assert_eq!(es_descriptor_asc(&d).unwrap(), vec![0x12, 0x08]);
    }

    fn one_track(samples: Vec<SampleInfo>) -> Movie {
        Movie {
            tracks: vec![Track {
                id: 1,
                codec: Codec::Audio { wfx: vec![1, 0] },
                timescale: 1000,
                samples,
                shift: 0,
                language: "und".into(),
                name: String::new(),
                all_clean: false,
            }],
            duration: 0,
            mime: "video/mp4",
        }
    }

    fn bx(ty: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(ty);
        v.extend_from_slice(payload);
        v
    }

    /// A trun of a million samples without sizes and an empty default size is refused (no
    /// entries from nothing); empty samples with sizes pass their time and make no entry.
    #[test]
    fn empty_fragment_samples() {
        let tfhd = bx(b"tfhd", &[0, 0, 0, 0, 0, 0, 0, 1]);
        let mut run = vec![0, 0, 0, 0];
        run.extend_from_slice(&1_000_000u32.to_be_bytes());
        let moof = bx(b"traf", &[tfhd.clone(), bx(b"trun", &run)].concat());
        let trex = vec![(1, 10, 0, 0)];
        let mut m = one_track(vec![]);
        let mut budget = MAX_SAMPLES;
        assert!(parse_moof(&moof, 0, &trex, &mut m, &mut [0], &mut budget, 1 << 20).is_err());
        // sizes 0, 5, 0 (flag 0x200)
        let mut run = vec![0, 0, 2, 0, 0, 0, 0, 3];
        for z in [0u32, 5, 0] {
            run.extend_from_slice(&z.to_be_bytes());
        }
        let moof = bx(b"traf", &[tfhd, bx(b"trun", &run)].concat());
        let mut end = [0];
        parse_moof(&moof, 0, &trex, &mut m, &mut end, &mut budget, 1 << 20).unwrap();
        let t = &m.tracks[0];
        assert_eq!((t.samples.len(), t.samples[0].dts, end[0]), (1, 10, 30));
    }

    /// Seeking with presentation times out of decoding order (B frames; Matroska): the last
    /// key frame in decoding order presented at or before the time.
    #[test]
    fn seek_with_unsorted_presentation_times() {
        let s = |dts: i64, sync: bool| SampleInfo {
            offset: 0,
            size: 1,
            dts,
            cts_offset: 0,
            duration: 0,
            sync,
        };
        // decoding order: I0 P300 B100 B200 I400 P700 B500 B600 (ms)
        let order = [(0, true), (300, false), (100, false), (200, false)];
        let mut v: Vec<SampleInfo> = order.iter().map(|&(t, k)| s(t, k)).collect();
        v.extend(order.iter().map(|&(t, _)| s(t + 400, false)));
        v[4].sync = true;
        let mut d = Demuxer::new(one_track(v));
        d.seek(4_500_000); // 450 ms
        assert_eq!(d.next[0], 4);
        d.seek(3_500_000); // 350 ms: the key frame at 0
        assert_eq!(d.next[0], 0);
        d.seek(9_000_000);
        assert_eq!(d.next[0], 4);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 7u32;
        for len in 0..200 {
            let v: Vec<u8> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    (seed >> 16) as u8
                })
                .collect();
            let _ = parse(&mut v.as_slice());
            let _ = parse_moov(&v);
        }
    }
}
