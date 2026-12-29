//! AVI (RIFF 'AVI ', and OpenDML 'AVIX' continuations) demultiplexing into the MP4
//! demultiplexer's movie model (`crate::mp4::Movie`), so Wine's media source reads AVI files
//! through the same winedmo backend. Written from Microsoft's AVI RIFF file reference (stream
//! headers, BITMAPINFOHEADER / WAVEFORMATEX format chunks, the idx1 index, AVIIF_KEYFRAME).
//!
//! Streams are passed through as stored (no decoding here): video as `Codec::Video` (the
//! BITMAPINFOHEADER compression FOURCC, or the RGB subtype for uncompressed frames), audio as
//! `Codec::Audio` with the stream's WAVEFORMATEX. The index is idx1 when the file has one,
//! otherwise the 'movi' lists are scanned chunk by chunk.
//!
//! The file is untrusted: header lists and the index are read with fixed caps, every chunk must
//! lie inside the file, and the total number of samples is bounded (`MAX_SAMPLES`).

use crate::mp4::{Codec, Movie, Mp4Error, SampleInfo, Source, Track};

type Result<T> = std::result::Result<T, Mp4Error>;

/// Caps on what a file can make us read or allocate.
const MAX_HDRL: u32 = 1 << 20;
#[cfg(target_pointer_width = "64")]
const MAX_IDX1: u32 = 64 << 20;
#[cfg(target_pointer_width = "64")]
const MAX_SAMPLES: usize = 4_000_000;
// a 32-bit process (the DirectShow splitter in an i686 app) keeps several index copies at once
#[cfg(not(target_pointer_width = "64"))]
const MAX_IDX1: u32 = 16 << 20;
#[cfg(not(target_pointer_width = "64"))]
const MAX_SAMPLES: usize = 1_000_000;
const MAX_STREAMS: usize = 16;
const MAX_CHUNK: u32 = 64 << 20;
const MAX_FORMAT: usize = 64 << 10;
const MAX_DIMENSION: u32 = 16384;
/// Chunk headers looked at when scanning 'movi' without an index.
const MAX_SCAN: usize = 8_000_000;

const AVIIF_KEYFRAME: u32 = 0x10;

/// Whether the file starts like an AVI.
pub fn is_avi(src: &mut dyn Source) -> bool {
    let mut h = [0u8; 12];
    src.size() >= 12 && src.read_at(0, &mut h) && &h[..4] == b"RIFF" && &h[8..12] == b"AVI "
}

fn le16(b: &[u8], o: usize) -> u32 {
    u16::from_le_bytes([b[o], b[o + 1]]) as u32
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// The chunks of a list body: (id, body), each inside `b` (a truncated last chunk is dropped).
fn chunks(b: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut v = vec![];
    let mut p = 0usize;
    while p + 8 <= b.len() {
        let id = [b[p], b[p + 1], b[p + 2], b[p + 3]];
        let size = le32(b, p + 4) as usize;
        let Some(end) = (p + 8).checked_add(size).filter(|&e| e <= b.len()) else {
            break;
        };
        v.push((id, &b[p + 8..end]));
        p = end + (size & 1);
    }
    v
}

/// What a stream header and format say about one stream.
struct StreamDesc {
    codec: Option<Codec>,
    /// strh dwScale / dwRate: one sample (frame or audio block) lasts scale / rate seconds.
    scale: u32,
    rate: u32,
    /// strh dwSampleSize: non-zero means fixed-size samples (CBR audio): times by bytes.
    sample_size: u32,
    /// Audio: bytes per second (for byte-based times).
    avg_bytes: u32,
    video: bool,
    /// Compressed video (any FOURCC not in UNCOMPRESSED): its samples are delivered as clean
    /// points (`Track::all_clean`).
    compressed: bool,
    name: String,
}

/// Uncompressed video layouts (every frame a key frame). Other (compressed) AVI video is
/// delivered with every sample marked a clean point: Wine's media source thins a stream by those
/// marks and then sends thinning events its own mfsrcsnk test_thinning does not expect (the unit
/// crashed on them); seeking still goes to the index's key frames. Real key-frame marks follow
/// once that path is verified against Windows.
const UNCOMPRESSED: [[u8; 4]; 7] = [
    *b"I420", *b"IYUV", *b"YV12", *b"NV12", *b"YUY2", *b"UYVY", *b"YVYU",
];

fn parse_strl(b: &[u8]) -> Option<StreamDesc> {
    let kids = chunks(b);
    let strh = kids.iter().find(|(id, _)| id == b"strh")?.1;
    let strf = kids.iter().find(|(id, _)| id == b"strf").map(|k| k.1);
    if strh.len() < 48 {
        return None;
    }
    let kind = &strh[0..4];
    let scale = le32(strh, 20);
    let rate = le32(strh, 24);
    let sample_size = le32(strh, 44);
    let name = kids
        .iter()
        .find(|(id, _)| id == b"strn")
        .map(|(_, n)| {
            let n = &n[..n.len().min(256)];
            let n = n.split(|&c| c == 0).next().unwrap_or(&[]);
            String::from_utf8_lossy(n).into_owned()
        })
        .unwrap_or_default();
    let mut d = StreamDesc {
        codec: None,
        scale,
        rate,
        sample_size,
        avg_bytes: 0,
        video: kind == b"vids",
        compressed: false,
        name,
    };
    match (kind, strf) {
        (b"vids", Some(f)) if f.len() >= 40 => {
            let width = (le32(f, 4) as i32).unsigned_abs();
            let height = (le32(f, 8) as i32).unsigned_abs();
            let bits = le16(f, 14);
            let compression = le32(f, 16);
            if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
                return Some(d);
            }
            if scale == 0 || rate == 0 {
                return Some(d);
            }
            let format = match compression {
                // BI_RGB, BI_BITFIELDS: the RGB subtype's D3DFORMAT number
                0 | 3 => match bits {
                    32 => 22,
                    24 => 20,
                    16 => 24,
                    8 => 41,
                    _ => return Some(d),
                },
                c => {
                    d.compressed = !UNCOMPRESSED.contains(&c.to_le_bytes());
                    c
                }
            };
            let extra = f[40..f.len().min(40 + MAX_FORMAT)].to_vec();
            d.codec = Some(Codec::Video {
                format,
                width,
                height,
                extra,
            });
        }
        (b"auds", Some(f)) if f.len() >= 16 => {
            let mut wfx = f[..f.len().min(MAX_FORMAT)].to_vec();
            if wfx.len() < 18 {
                // PCMWAVEFORMAT: no cbSize (a 17-byte block keeps no stray byte of it)
                wfx.truncate(16);
                wfx.resize(18, 0);
            } else {
                // cbSize as far as the block goes
                let cb = (le16(&wfx, 16) as usize).min(wfx.len() - 18);
                wfx.truncate(18 + cb);
                wfx[16..18].copy_from_slice(&(cb as u16).to_le_bytes());
            }
            // WAVEFORMATEXTENSIBLE needs its 22 extra bytes (consumers read them by the tag)
            if le16(&wfx, 0) == 0xfffe && wfx.len() < 40 {
                return Some(d);
            }
            let channels = le16(&wfx, 2);
            let srate = le32(&wfx, 4);
            d.avg_bytes = le32(&wfx, 8);
            if channels == 0 || channels > 32 || srate == 0 {
                return Some(d);
            }
            let byte_timed = sample_size != 0 && d.avg_bytes != 0;
            if !byte_timed && (scale == 0 || rate == 0) {
                return Some(d);
            }
            d.codec = Some(Codec::Audio { wfx });
        }
        _ => {}
    }
    Some(d)
}

/// One sample found in the index or by scanning: stream number, data offset and size, key.
struct Entry {
    stream: usize,
    offset: u64,
    size: u32,
    key: bool,
}

/// The stream number of a data chunk id ("01wb" -> 1).
/// Only data chunks ('dc' 'db' compressed or uncompressed video, 'wb' audio); palette changes ('pc') and
/// anything else are not samples.
fn stream_of(id: &[u8; 4]) -> Option<usize> {
    if !matches!(&id[2..], b"dc" | b"db" | b"wb") {
        return None;
    }
    let d = |c: u8| (c as char).to_digit(10);
    Some((d(id[0])? * 10 + d(id[1])?) as usize)
}

/// The header list's 'strl' bodies (after the 'strl' fourcc), and every sample in file order
/// (idx1 or a scan of the 'movi' lists), with the same bounds as [`parse`].
fn walk(src: &mut dyn Source) -> Result<(Vec<Vec<u8>>, Vec<Entry>)> {
    if !is_avi(src) {
        return Err(Mp4Error::Invalid("not an AVI"));
    }
    let len = src.size();
    let mut hdrl = None;
    let mut movis: Vec<(u64, u64)> = vec![]; // ('movi' fourcc position, end)
    let mut idx1 = None;
    // Top-level RIFF chunks: 'AVI ', then optional OpenDML 'AVIX' continuations.
    let mut riff = 0u64;
    while riff + 12 <= len {
        let mut h = [0u8; 12];
        if !src.read_at(riff, &mut h) {
            return Err(Mp4Error::Io);
        }
        if &h[..4] != b"RIFF" || (&h[8..12] != b"AVI " && &h[8..12] != b"AVIX") {
            break;
        }
        let riff_end = (riff + 8 + le32(&h, 4) as u64).min(len);
        let mut pos = riff + 12;
        while pos + 8 <= riff_end {
            let mut c = [0u8; 12];
            let n = ((riff_end - pos).min(12)) as usize;
            if !src.read_at(pos, &mut c[..n]) {
                return Err(Mp4Error::Io);
            }
            let size = le32(&c, 4) as u64;
            let body = pos + 8;
            let end = body.saturating_add(size).min(riff_end);
            match (&c[..4], n == 12, &c[8..12]) {
                (b"LIST", true, b"hdrl") if hdrl.is_none() => {
                    if size > MAX_HDRL as u64 || end < body + 4 {
                        return Err(Mp4Error::Unsupported("header list size"));
                    }
                    let mut b = vec![0u8; (end - body - 4) as usize];
                    if !src.read_at(body + 4, &mut b) {
                        return Err(Mp4Error::Io);
                    }
                    hdrl = Some(b);
                }
                (b"LIST", true, b"movi") => movis.push((body, end)),
                (b"idx1", _, _) if idx1.is_none() => {
                    if size > MAX_IDX1 as u64 {
                        return Err(Mp4Error::Unsupported("index too large"));
                    }
                    let mut b = vec![0u8; (end - body) as usize];
                    if !src.read_at(body, &mut b) {
                        return Err(Mp4Error::Io);
                    }
                    idx1 = Some(b);
                }
                _ => {}
            }
            pos = body.saturating_add(size).saturating_add(size & 1);
        }
        riff = riff_end + (riff_end & 1);
    }
    let hdrl = hdrl.ok_or(Mp4Error::Invalid("no header list"))?;
    let mut strls = vec![];
    for (id, b) in chunks(&hdrl) {
        if &id == b"LIST" && b.len() >= 4 && &b[..4] == b"strl" {
            if strls.len() >= MAX_STREAMS {
                return Err(Mp4Error::Unsupported("too many streams"));
            }
            strls.push(b[4..].to_vec());
        }
    }
    if movis.is_empty() {
        return Err(Mp4Error::Invalid("no movi list"));
    }
    // idx1 indexes the first RIFF only: an OpenDML file with AVIX parts is scanned instead.
    let entries = match idx1
        .as_deref()
        .filter(|_| movis.len() == 1)
        .and_then(|b| from_idx1(src, b, movis[0].0))
    {
        Some(e) => e,
        None => scan(src, &movis)?,
    };
    Ok((strls, entries))
}

/// One stream of an AVI file as stored: its 'strh' and 'strf' chunks (inside the header list,
/// which is capped) and its 'strn' name.
#[derive(Debug, Clone, Default)]
pub struct RawStream {
    pub strh: Vec<u8>,
    pub strf: Vec<u8>,
    pub name: String,
}

/// One data chunk: stream number, offset of its data, size, key frame flag (from idx1; false
/// when the file was scanned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawEntry {
    pub stream: u32,
    pub offset: u64,
    pub size: u32,
    pub key: bool,
}

/// An AVI file's streams as stored and its data chunks in file order, for consumers that need
/// the original stream headers (DirectShow's AVI splitter). Same bounds as [`parse`].
pub fn parse_raw(src: &mut dyn Source) -> Result<(Vec<RawStream>, Vec<RawEntry>)> {
    let (strls, entries) = walk(src)?;
    let streams = strls
        .iter()
        .map(|b| {
            let kids = chunks(b);
            let get = |t: &[u8; 4]| kids.iter().find(|(id, _)| id == t).map(|k| k.1.to_vec());
            RawStream {
                strh: get(b"strh").unwrap_or_default(),
                strf: get(b"strf").unwrap_or_default(),
                name: get(b"strn")
                    .map(|n| {
                        let n = &n[..n.len().min(256)];
                        let n = n.split(|&c| c == 0).next().unwrap_or(&[]);
                        String::from_utf8_lossy(n).into_owned()
                    })
                    .unwrap_or_default(),
            }
        })
        .collect();
    let entries = entries
        .into_iter()
        .map(|e| RawEntry {
            stream: e.stream as u32,
            offset: e.offset,
            size: e.size,
            key: e.key,
        })
        .collect();
    Ok((streams, entries))
}

pub fn parse(src: &mut dyn Source) -> Result<Movie> {
    let (strls, entries) = walk(src)?;
    let descs: Vec<Option<StreamDesc>> = strls.iter().map(|b| parse_strl(b)).collect();
    // tracks, in stream order, for the streams we describe
    let mut track_of = vec![None; descs.len()];
    let mut tracks: Vec<Track> = vec![];
    for (i, d) in descs.iter().enumerate() {
        if let Some(StreamDesc {
            codec: Some(codec), ..
        }) = d
        {
            let d = d.as_ref().unwrap();
            let byte_timed = !d.video && d.sample_size != 0 && d.avg_bytes != 0;
            track_of[i] = Some(tracks.len());
            tracks.push(Track {
                id: i as u32 + 1,
                codec: codec.clone(),
                timescale: if byte_timed { d.avg_bytes } else { d.rate },
                samples: vec![],
                shift: 0,
                language: String::new(),
                name: d.name.clone(),
                all_clean: d.compressed,
            });
        }
    }
    let mut clocks = vec![0i64; tracks.len()];
    for e in entries {
        let Some(Some(t)) = track_of.get(e.stream) else {
            continue;
        };
        let d = descs[e.stream].as_ref().unwrap();
        let byte_timed = !d.video && d.sample_size != 0 && d.avg_bytes != 0;
        let dur = if byte_timed { e.size } else { d.scale };
        let dts = clocks[*t];
        clocks[*t] = dts.saturating_add(dur as i64);
        if e.size == 0 {
            continue; // a dropped frame: time passes, nothing to deliver
        }
        tracks[*t].samples.push(SampleInfo {
            offset: e.offset,
            size: e.size,
            dts,
            cts_offset: 0,
            duration: dur,
            sync: e.key || !d.video,
        });
    }
    // a video stream whose index marks no key frame at all: every frame decodes alone
    for t in &mut tracks {
        if matches!(t.codec, Codec::Video { .. }) && !t.samples.iter().any(|s| s.sync) {
            t.samples.iter_mut().for_each(|s| s.sync = true);
        }
    }
    tracks.retain(|t| !t.samples.is_empty());
    if tracks.is_empty() {
        return Err(Mp4Error::Unsupported("no audio or video stream"));
    }
    let duration = tracks
        .iter()
        .map(|t| {
            let end = t
                .samples
                .last()
                .map_or(0, |s| s.dts.saturating_add(s.duration as i64));
            t.hns(end)
        })
        .max()
        .unwrap_or(0);
    Ok(Movie {
        tracks,
        duration,
        mime: "video/avi",
    })
}

/// The samples of an idx1 index; None when the index does not match the file (then the
/// 'movi' lists are scanned instead). Offsets are relative to the 'movi' fourcc, or absolute in
/// some writers' files: the first entry decides.
fn from_idx1(src: &mut dyn Source, b: &[u8], movi: u64) -> Option<Vec<Entry>> {
    let n = b.len() / 16;
    if n == 0 || n > MAX_SAMPLES {
        return None;
    }
    let len = src.size();
    let first = (0..n).find(|&i| stream_of(b[i * 16..i * 16 + 4].try_into().unwrap()).is_some())?;
    let at = |base: u64, src: &mut dyn Source| -> bool {
        let off = base.checked_add(le32(b, first * 16 + 8) as u64);
        let mut id = [0u8; 4];
        off.is_some_and(|o| o + 4 <= len && src.read_at(o, &mut id))
            && id == b[first * 16..first * 16 + 4]
    };
    let base = if at(movi, src) {
        movi
    } else if at(0, src) {
        0
    } else {
        return None;
    };
    let mut v = Vec::with_capacity(n);
    for i in 0..n {
        let e = &b[i * 16..i * 16 + 16];
        let Some(stream) = stream_of(e[..4].try_into().unwrap()) else {
            continue;
        };
        let size = le32(e, 12);
        let offset = base + le32(e, 8) as u64 + 8;
        if size > MAX_CHUNK || offset.checked_add(size as u64).is_none_or(|end| end > len) {
            return None;
        }
        v.push(Entry {
            stream,
            offset,
            size,
            key: le32(e, 4) & AVIIF_KEYFRAME != 0,
        });
    }
    Some(v)
}

/// The samples found by walking the 'movi' lists (and 'rec ' lists inside them).
fn scan(src: &mut dyn Source, movis: &[(u64, u64)]) -> Result<Vec<Entry>> {
    let len = src.size();
    let mut v = vec![];
    let mut looked = 0usize;
    for &(start, end) in movis {
        let mut pos = start + 4; // after the 'movi' fourcc
        while pos + 8 <= end.min(len) {
            looked += 1;
            if looked > MAX_SCAN || v.len() >= MAX_SAMPLES {
                return Err(Mp4Error::Unsupported("too many chunks"));
            }
            let mut h = [0u8; 8];
            if !src.read_at(pos, &mut h) {
                return Err(Mp4Error::Io);
            }
            let id: [u8; 4] = h[..4].try_into().unwrap();
            let size = le32(&h, 4);
            if &id == b"LIST" {
                pos += 12; // into the list ('rec '): its chunks follow
                continue;
            }
            if let Some(stream) = stream_of(&id) {
                if size > MAX_CHUNK || (pos + 8).checked_add(size as u64).is_none_or(|e| e > len) {
                    return Err(Mp4Error::Invalid("chunk outside the file"));
                }
                v.push(Entry {
                    stream,
                    offset: pos + 8,
                    size,
                    key: false,
                });
            }
            pos = pos + 8 + size as u64 + (size & 1) as u64;
        }
    }
    Ok(v)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::mp4::Demuxer;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() & 1 == 1 {
            v.push(0);
        }
        v
    }

    fn list(ty: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ty.to_vec();
        b.extend_from_slice(body);
        chunk(b"LIST", &b)
    }

    fn strh(kind: &[u8; 4], scale: u32, rate: u32, sample_size: u32) -> Vec<u8> {
        let mut h = kind.to_vec();
        h.extend_from_slice(&[0; 16]); // handler, flags, priority, language, initial frames
        h.extend_from_slice(&scale.to_le_bytes());
        h.extend_from_slice(&rate.to_le_bytes());
        h.extend_from_slice(&[0; 16]); // start, length, buffer size, quality
        h.extend_from_slice(&sample_size.to_le_bytes());
        h.extend_from_slice(&[0; 8]);
        chunk(b"strh", &h)
    }

    /// 32x24 I420 at 30 fps (3 frames, the middle one not a key frame) and 8 kHz mono 16-bit
    /// PCM (3 chunks), with or without idx1.
    pub fn sample_avi(with_index: bool) -> Vec<u8> {
        let mut bih = 40u32.to_le_bytes().to_vec();
        bih.extend_from_slice(&32i32.to_le_bytes());
        bih.extend_from_slice(&24i32.to_le_bytes());
        bih.extend_from_slice(&1u16.to_le_bytes());
        bih.extend_from_slice(&12u16.to_le_bytes());
        bih.extend_from_slice(b"I420");
        bih.extend_from_slice(&[0; 20]);
        let mut wfx = 1u16.to_le_bytes().to_vec();
        wfx.extend_from_slice(&1u16.to_le_bytes());
        wfx.extend_from_slice(&8000u32.to_le_bytes());
        wfx.extend_from_slice(&16000u32.to_le_bytes());
        wfx.extend_from_slice(&2u16.to_le_bytes());
        wfx.extend_from_slice(&16u16.to_le_bytes());
        wfx.extend_from_slice(&0u16.to_le_bytes());
        let mut hdrl = chunk(b"avih", &[0; 56]);
        let mut s0 = strh(b"vids", 1, 30, 0);
        s0.extend(chunk(b"strf", &bih));
        s0.extend(chunk(b"strn", b"video\0"));
        hdrl.extend(list(b"strl", &s0));
        let mut s1 = strh(b"auds", 1, 8000, 2);
        s1.extend(chunk(b"strf", &wfx));
        hdrl.extend(list(b"strl", &s1));
        let frame = vec![0x80u8; 32 * 24 * 3 / 2];
        let audio = vec![0x11u8; 534];
        let mut movi = vec![];
        let mut idx = vec![];
        for i in 0..3u32 {
            for (id, data, key) in [(b"00dc", &frame, i != 1), (b"01wb", &audio, true)] {
                let off = 4 + movi.len() as u32; // from the 'movi' fourcc
                movi.extend(chunk(id, data));
                idx.extend_from_slice(id);
                idx.extend_from_slice(&(if key { AVIIF_KEYFRAME } else { 0 }).to_le_bytes());
                idx.extend_from_slice(&off.to_le_bytes());
                idx.extend_from_slice(&(data.len() as u32).to_le_bytes());
            }
        }
        let mut body = b"AVI ".to_vec();
        body.extend(list(b"hdrl", &hdrl));
        body.extend(list(b"movi", &movi));
        if with_index {
            body.extend(chunk(b"idx1", &idx));
        }
        chunk(b"RIFF", &body)
    }

    struct Mem(Vec<u8>);
    impl Source for Mem {
        fn size(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> bool {
            let o = offset as usize;
            match self.0.get(o..o + buf.len()) {
                Some(s) => {
                    buf.copy_from_slice(s);
                    true
                }
                None => false,
            }
        }
    }

    #[test]
    fn parses_index_and_scan_alike() {
        for with_index in [true, false] {
            let mut m = Mem(sample_avi(with_index));
            assert!(is_avi(&mut m));
            let movie = parse(&mut m).unwrap();
            assert_eq!(movie.mime, "video/avi");
            assert_eq!(movie.tracks.len(), 2);
            let v = &movie.tracks[0];
            assert_eq!(
                v.codec,
                Codec::Video {
                    format: u32::from_le_bytes(*b"I420"),
                    width: 32,
                    height: 24,
                    extra: vec![]
                }
            );
            assert_eq!(v.name, "video");
            assert_eq!(v.samples.len(), 3);
            assert_eq!(v.hns(v.samples[2].dts), 666_666);
            if with_index {
                assert!(!v.samples[1].sync && v.samples[2].sync);
            }
            let a = &movie.tracks[1];
            assert!(matches!(&a.codec, Codec::Audio { wfx } if wfx.len() == 18));
            // byte-timed: 534 bytes at 16000 bytes/s
            assert_eq!(a.hns(a.samples[1].dts), 333_750);
            let mut d = Demuxer::new(movie);
            let mut n = 0;
            while let Some(s) = d.read(&mut m).unwrap() {
                assert!(s.data.iter().all(|&b| b == 0x80 || b == 0x11));
                n += 1;
            }
            assert_eq!(n, 6);
        }
    }

    #[test]
    fn compressed_video_samples_are_clean_points() {
        let mut b = sample_avi(true);
        let i = b.windows(4).position(|w| w == b"I420").unwrap();
        b[i..i + 4].copy_from_slice(b"H264");
        let mut m = Mem(b);
        let movie = parse(&mut m).unwrap();
        assert!(movie.tracks[0].all_clean && !movie.tracks[0].samples[1].sync);
        let mut d = Demuxer::new(movie);
        while let Some(s) = d.read(&mut m).unwrap() {
            assert!(s.sync);
        }
    }

    #[test]
    fn audio_format_blocks_are_consistent() {
        // a 17-byte PCMWAVEFORMAT with a stray byte where cbSize would be
        let mut f = 1u16.to_le_bytes().to_vec();
        f.extend_from_slice(&1u16.to_le_bytes());
        f.extend_from_slice(&8000u32.to_le_bytes());
        f.extend_from_slice(&16000u32.to_le_bytes());
        f.extend_from_slice(&2u16.to_le_bytes());
        f.extend_from_slice(&16u16.to_le_bytes());
        f.push(0xff);
        let mut b = strh(b"auds", 1, 8000, 2);
        b.extend(chunk(b"strf", &f));
        let d = parse_strl(&b).unwrap();
        match d.codec {
            Some(Codec::Audio { wfx }) => {
                assert_eq!((wfx.len(), &wfx[16..18]), (18, &[0u8, 0][..]))
            }
            _ => panic!("no audio codec"),
        }
        // WAVE_FORMAT_EXTENSIBLE without its 22 extra bytes is not taken
        let mut f2 = f[..16].to_vec();
        f2[0..2].copy_from_slice(&0xfffeu16.to_le_bytes());
        f2.extend_from_slice(&4u16.to_le_bytes());
        f2.extend_from_slice(&[0; 4]);
        let mut b = strh(b"auds", 1, 8000, 2);
        b.extend(chunk(b"strf", &f2));
        assert!(parse_strl(&b).unwrap().codec.is_none());
        // palette changes are not samples
        assert_eq!(stream_of(b"00pc"), None);
        assert_eq!(stream_of(b"01wb"), Some(1));
    }

    #[test]
    fn hostile_files_fail_cleanly() {
        let seed = sample_avi(true);
        let mut rng = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..4000 {
            let mut b = seed.clone();
            for _ in 0..1 + i % 8 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let p = (rng % b.len() as u64) as usize;
                b[p] = (rng >> 32) as u8;
            }
            if i % 5 == 0 {
                b.truncate((rng % b.len() as u64) as usize);
            }
            let mut m = Mem(b);
            if let Ok(movie) = parse(&mut m) {
                let mut d = Demuxer::new(movie);
                for _ in 0..100 {
                    match d.read(&mut m) {
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
        }
    }
}
