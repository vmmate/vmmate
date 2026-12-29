//! MP4 multiplexing (ISO/IEC 14496-12 with the 14496-14/-15 AVC and AAC sample entries), for the
//! MPEG-4 media sink: an `ftyp`, one `mdat` whose payload the caller writes as samples arrive,
//! and the `moov` (sample tables) at the end. Written from the standards; platform-independent
//! and without `unsafe`.
//!
//! The payload is not buffered here: [`Muxer::add_sample`] returns the bytes to append (H.264
//! Annex B converted to 4-byte length-prefixed NAL units) and records where they go.
//! The `mdat` header is written with a 64-bit size placeholder that [`Muxer::finish`] fills in.
//!
//! Every input comes from an application: sizes, counts and times are bounded and the
//! arithmetic is checked, so a hostile caller gets an error rather than a huge allocation or a
//! wrapped offset.

use crate::aac::{self, AudioConfig};

/// The largest sample taken (bytes).
pub const MAX_SAMPLE_BYTES: usize = 64 << 20;
/// Samples per track (four hours at 240 frames per second).
pub const MAX_SAMPLES: usize = 4_000_000;
/// Samples in the whole file, all tracks together (what our own demuxer reads back).
pub const MAX_TOTAL_SAMPLES: usize = 4_000_000;
/// Tracks per movie.
pub const MAX_TRACKS: usize = 16;
/// Parameter sets kept per kind (SPS, PPS) and their largest size.
const MAX_PARAM_SETS: usize = 32;
const MAX_PARAM_SET_BYTES: usize = 0xffff;

/// 100 ns units per second (Media Foundation times).
const HNS: i128 = 10_000_000;
/// The movie timescale (mvhd), in units per second.
const MOVIE_TIMESCALE: u32 = 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxError {
    /// A bound was exceeded (sample size or count, track count, file size).
    TooLarge,
    /// The track index or its parameters are not valid.
    Invalid,
    /// Samples after `finish`.
    Finished,
}

type Result<T> = std::result::Result<T, MuxError>;

/// What a track carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackKind {
    /// H.264. `sequence_header`: SPS/PPS as an Annex B byte stream (MF_MT_MPEG_SEQUENCE_HEADER),
    /// or empty: then they are taken from the samples.
    H264 {
        width: u32,
        height: u32,
        sequence_header: Vec<u8>,
    },
    /// AAC. `config`: the AudioSpecificConfig; None: from the first ADTS header, else AAC-LC for
    /// `rate`/`channels`. `adts`: the samples have ADTS headers (stripped here).
    Aac {
        rate: u32,
        channels: u32,
        config: Option<AudioConfig>,
        adts: bool,
        avg_bitrate: u32,
    },
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    offset: u64,
    size: u32,
    /// Presentation time in the track's timescale (None: follows the previous sample).
    pts: Option<i64>,
    duration: Option<i64>,
    sync: bool,
}

#[derive(Debug)]
struct Track {
    kind: TrackKind,
    timescale: u32,
    samples: Vec<Entry>,
    sps: Vec<Vec<u8>>,
    pps: Vec<Vec<u8>>,
    /// The largest sample (the esds buffer size).
    max_size: u32,
    total_bytes: u64,
    /// H.264: the samples' framing, from the first one.
    framing: Option<Framing>,
}

/// The multiplexer of one file.
#[derive(Debug)]
pub struct Muxer {
    tracks: Vec<Track>,
    /// File offset of the mdat payload's first byte, and of the payload's end.
    payload_start: u64,
    end: u64,
    finished: bool,
    /// Samples taken across all tracks (bounded by MAX_TOTAL_SAMPLES).
    total_samples: usize,
}

/// The file header: `ftyp` and the start of `mdat` (its 64-bit size filled in by `finish`).
pub struct Header {
    pub bytes: Vec<u8>,
}

/// What `finish` produces: the mdat size to write at `mdat_size_offset`, then `moov` to append
/// at the end of the payload.
pub struct Trailer {
    pub mdat_size_offset: u64,
    pub mdat_size: [u8; 8],
    pub moov: Vec<u8>,
    pub moov_offset: u64,
}

fn ftyp() -> Vec<u8> {
    let mut b = Boxes::default();
    b.open(b"ftyp");
    b.raw(b"isom");
    b.u32(0x200);
    for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
        b.raw(brand);
    }
    b.close();
    b.out
}

impl Muxer {
    /// A muxer for `tracks` (in track-id order 1, 2, ...) and its file header, which goes at
    /// offset 0.
    pub fn new(tracks: Vec<TrackKind>) -> Result<(Muxer, Header)> {
        if tracks.len() > MAX_TRACKS {
            return Err(MuxError::TooLarge);
        }
        let mut ts = vec![];
        for kind in tracks {
            let mut t = Track {
                timescale: match &kind {
                    // the H.264 track keeps Media Foundation's own unit: no rounding of times
                    TrackKind::H264 { .. } => HNS as u32,
                    TrackKind::Aac { rate, .. } => {
                        if *rate == 0 || *rate > 384_000 {
                            return Err(MuxError::Invalid);
                        }
                        *rate
                    }
                },
                kind,
                samples: vec![],
                sps: vec![],
                pps: vec![],
                max_size: 0,
                total_bytes: 0,
                framing: None,
            };
            if let TrackKind::H264 {
                sequence_header, ..
            } = &t.kind
            {
                let sh = sequence_header.clone();
                for nal in annexb_nals(&sh) {
                    t.note_param_set(nal);
                }
            }
            ts.push(t);
        }
        let mut bytes = ftyp();
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(b"mdat");
        bytes.extend_from_slice(&0u64.to_be_bytes());
        let start = bytes.len() as u64;
        Ok((
            Muxer {
                tracks: ts,
                payload_start: start,
                end: start,
                finished: false,
                total_samples: 0,
            },
            Header { bytes },
        ))
    }

    pub fn track_count(&self) -> usize {
        self.tracks.len()
    }

    /// Takes one sample of track `track`: `time`/`duration` in 100 ns units (None when the sample
    /// had none), `key` its key-frame flag (None: decided from the data). Returns the bytes to
    /// append to the file (at [`Muxer::payload_end`] before the call).
    pub fn add_sample(
        &mut self,
        track: usize,
        data: &[u8],
        time: Option<i64>,
        duration: Option<i64>,
        key: Option<bool>,
    ) -> Result<Vec<u8>> {
        if self.finished {
            return Err(MuxError::Finished);
        }
        if data.len() > MAX_SAMPLE_BYTES {
            return Err(MuxError::TooLarge);
        }
        let t = self.tracks.get_mut(track).ok_or(MuxError::Invalid)?;
        if t.samples.len() >= MAX_SAMPLES || self.total_samples >= MAX_TOTAL_SAMPLES {
            return Err(MuxError::TooLarge);
        }
        let (payload, sync) = match &mut t.kind {
            TrackKind::H264 { .. } => {
                let (p, idr) = t.h264_payload(data)?;
                (p, key.unwrap_or(idr))
            }
            TrackKind::Aac { adts, config, .. } => {
                // ADTS framing (the type says so, or the sample is exactly one ADTS frame) is
                // not stored in MP4: the header goes, its configuration fills a missing one.
                let mut d = data;
                if let Some(h) = aac::adts_header(d)
                    && (*adts || h.frame_len == d.len())
                {
                    if config.is_none() {
                        *config = Some(h.config.clone());
                    }
                    d = d.get(h.header_len..h.frame_len.min(d.len())).unwrap_or(&[]);
                }
                (d.to_vec(), true)
            }
        };
        let size = u32::try_from(payload.len()).map_err(|_| MuxError::TooLarge)?;
        let to = |v: i64| scale(v, t.timescale);
        let offset = self.end;
        self.end = self
            .end
            .checked_add(payload.len() as u64)
            .ok_or(MuxError::TooLarge)?;
        t.samples.push(Entry {
            offset,
            size,
            pts: time.map(to),
            duration: duration.filter(|&d| d > 0).map(to),
            sync,
        });
        t.max_size = t.max_size.max(size);
        t.total_bytes = t.total_bytes.saturating_add(size as u64);
        self.total_samples += 1;
        Ok(payload)
    }

    /// The file offset where the next payload bytes go.
    pub fn payload_end(&self) -> u64 {
        self.end
    }

    /// Ends the file: the mdat size and the movie box.
    pub fn finish(&mut self) -> Result<Trailer> {
        if self.finished {
            return Err(MuxError::Finished);
        }
        self.finished = true;
        let mdat_size = self.end - self.payload_start + 16;
        let moov = self.moov()?;
        Ok(Trailer {
            mdat_size_offset: self.payload_start - 8,
            mdat_size: mdat_size.to_be_bytes(),
            moov,
            moov_offset: self.end,
        })
    }

    fn moov(&self) -> Result<Vec<u8>> {
        let mut b = Boxes::default();
        b.open(b"moov");
        let tables: Vec<Tables> = self.tracks.iter().map(Track::tables).collect();
        let movie_duration = tables
            .iter()
            .zip(&self.tracks)
            .map(|(tb, t)| rescale(tb.duration, t.timescale, MOVIE_TIMESCALE))
            .max()
            .unwrap_or(0);
        // mvhd, version 1 (64-bit times)
        b.open_full(b"mvhd", 1, 0);
        b.u64(0);
        b.u64(0);
        b.u32(MOVIE_TIMESCALE);
        b.u64(movie_duration);
        b.u32(0x0001_0000); // rate 1.0
        b.u16(0x0100); // volume 1.0
        b.zeros(10);
        matrix(&mut b);
        b.zeros(24);
        b.u32(self.tracks.len() as u32 + 1);
        b.close();
        for (i, (t, tb)) in self.tracks.iter().zip(&tables).enumerate() {
            t.trak(
                &mut b,
                i as u32 + 1,
                tb,
                rescale(tb.duration, t.timescale, MOVIE_TIMESCALE),
            )?;
        }
        b.close();
        Ok(b.out)
    }
}

/// `v` (100 ns) in `timescale` units.
fn scale(v: i64, timescale: u32) -> i64 {
    (v as i128 * timescale as i128 / HNS).clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

fn rescale(v: u64, from: u32, to: u32) -> u64 {
    (v as u128 * to as u128 / from.max(1) as u128).min(u64::MAX as u128) as u64
}

/// The NAL units of an Annex B byte stream (start codes of 3 or 4 bytes); a buffer without a
/// start code at its beginning is one unit.
fn annexb_nals(d: &[u8]) -> Vec<&[u8]> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push((i, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    if starts.is_empty() {
        return if d.is_empty() { vec![] } else { vec![d] };
    }
    let mut out = vec![];
    for (k, &(_, s)) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |&(p, _)| p);
        // trailing zero bytes belong to the next start code (4-byte form) or are padding
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&d[s..e]);
        }
    }
    out
}

/// The NAL units of a 4-byte length-prefixed sample, when the lengths chain exactly to its end
/// (no empty unit, no trailing bytes).
fn length_nals(d: &[u8]) -> Option<Vec<&[u8]>> {
    let mut out = vec![];
    let mut p = 0usize;
    while p < d.len() {
        let n = u32::from_be_bytes(d.get(p..p + 4)?.try_into().ok()?) as usize;
        let s = p + 4;
        let e = s.checked_add(n)?;
        if n == 0 || e > d.len() {
            return None;
        }
        out.push(&d[s..e]);
        p = e;
    }
    (!out.is_empty()).then_some(out)
}

/// How a track's H.264 samples are framed, decided from its first sample and kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Framing {
    AnnexB,
    Length,
}

impl Framing {
    /// Media Foundation's H.264 samples are Annex B; a 4-byte start code says so outright. A
    /// sample whose 4-byte lengths chain exactly to its end is length-prefixed, even when its
    /// first length reads like a 3-byte start code (00 00 01 xx: a first unit of 256-511 bytes).
    fn detect(d: &[u8]) -> Framing {
        if d.starts_with(&[0, 0, 0, 1]) {
            Framing::AnnexB
        } else if length_nals(d).is_some() {
            Framing::Length
        } else {
            Framing::AnnexB
        }
    }
}

impl Track {
    fn note_param_set(&mut self, nal: &[u8]) {
        let Some(&h) = nal.first() else { return };
        if nal.len() > MAX_PARAM_SET_BYTES {
            return;
        }
        let list = match h & 0x1f {
            7 if nal.len() >= 4 => &mut self.sps,
            8 => &mut self.pps,
            _ => return,
        };
        if list.len() < MAX_PARAM_SETS && !list.iter().any(|p| p == nal) {
            list.push(nal.to_vec());
        }
    }

    /// An H.264 sample as length-prefixed NAL units, and whether it holds an IDR slice.
    fn h264_payload(&mut self, data: &[u8]) -> Result<(Vec<u8>, bool)> {
        let framing = *self.framing.get_or_insert_with(|| Framing::detect(data));
        let nals = match framing {
            Framing::AnnexB => annexb_nals(data),
            // a sample that does not chain is not taken (its units would be misread)
            Framing::Length => length_nals(data).ok_or(MuxError::Invalid)?,
        };
        let mut out = Vec::with_capacity(data.len() + 4 * nals.len());
        let mut idr = false;
        for nal in nals {
            let ty = nal[0] & 0x1f;
            if ty == 7 || ty == 8 {
                self.note_param_set(nal);
            }
            idr |= ty == 5;
            let n = u32::try_from(nal.len()).map_err(|_| MuxError::TooLarge)?;
            out.extend_from_slice(&n.to_be_bytes());
            out.extend_from_slice(nal);
        }
        if out.len() > MAX_SAMPLE_BYTES {
            return Err(MuxError::TooLarge);
        }
        Ok((out, idr))
    }

    /// Decoding times, composition offsets and durations from the samples' presentation times:
    /// decoding order is arrival order and decoding times are the presentation times sorted
    /// (so reordered video gets composition offsets).
    fn tables(&self) -> Tables {
        let n = self.samples.len();
        let mut pts = Vec::with_capacity(n);
        let mut next = 0i64;
        let default_dur = match &self.kind {
            TrackKind::Aac { .. } => 1024,
            TrackKind::H264 { .. } => HNS as i64 / 30,
        };
        for s in &self.samples {
            let p = s.pts.unwrap_or(next);
            let d = s.duration.unwrap_or(default_dur);
            pts.push(p);
            next = p.saturating_add(d);
        }
        // Decoding times are the presentation times sorted, so the earliest decoding time is the
        // earliest presentation time: the track's timeline starts at it (no edit list), and a
        // sample presented before its decoding time gets a negative offset (ctts version 1).
        let mut dts = pts.clone();
        dts.sort_unstable();
        let mut durations = Vec::with_capacity(n);
        for i in 0..n {
            let d = if i + 1 < n {
                dts[i + 1].saturating_sub(dts[i])
            } else {
                self.samples[i].duration.unwrap_or(if i > 0 {
                    dts[i].saturating_sub(dts[i - 1])
                } else {
                    default_dur
                })
            };
            durations.push(d.clamp(0, u32::MAX as i64) as u32);
        }
        let cts: Vec<i32> = (0..n)
            .map(|i| {
                pts[i]
                    .saturating_sub(dts[i])
                    .clamp(i32::MIN as i64, i32::MAX as i64) as i32
            })
            .collect();
        let duration = durations.iter().map(|&d| d as u64).sum::<u64>();
        Tables {
            durations,
            cts,
            duration,
        }
    }

    fn trak(&self, b: &mut Boxes, id: u32, tb: &Tables, movie_duration: u64) -> Result<()> {
        let video = matches!(self.kind, TrackKind::H264 { .. });
        b.open(b"trak");
        b.open_full(b"tkhd", 1, 7); // enabled, in movie, in preview
        b.u64(0);
        b.u64(0);
        b.u32(id);
        b.u32(0);
        b.u64(movie_duration);
        b.zeros(8);
        b.u16(0); // layer
        b.u16(0); // alternate group
        b.u16(if video { 0 } else { 0x0100 });
        b.u16(0);
        matrix(b);
        let (w, h) = match &self.kind {
            TrackKind::H264 { width, height, .. } => (*width, *height),
            TrackKind::Aac { .. } => (0, 0),
        };
        b.u32(w.min(0xffff) << 16);
        b.u32(h.min(0xffff) << 16);
        b.close();
        b.open(b"mdia");
        b.open_full(b"mdhd", 1, 0);
        b.u64(0);
        b.u64(0);
        b.u32(self.timescale);
        b.u64(tb.duration);
        b.u16(0x55c4); // "und"
        b.u16(0);
        b.close();
        b.open_full(b"hdlr", 0, 0);
        b.u32(0);
        b.raw(if video { b"vide" } else { b"soun" });
        b.zeros(12);
        b.raw(if video {
            b"VideoHandler\0"
        } else {
            b"SoundHandler\0"
        });
        b.close();
        b.open(b"minf");
        if video {
            b.open_full(b"vmhd", 0, 1);
            b.zeros(8);
        } else {
            b.open_full(b"smhd", 0, 0);
            b.zeros(4);
        }
        b.close();
        b.open(b"dinf");
        b.open_full(b"dref", 0, 0);
        b.u32(1);
        b.open_full(b"url ", 0, 1);
        b.close();
        b.close();
        b.close();
        b.open(b"stbl");
        self.stsd(b);
        // stts: runs of equal durations
        let stts = runs(tb.durations.iter().copied());
        b.open_full(b"stts", 0, 0);
        b.u32(stts.len() as u32);
        for (count, d) in stts {
            b.u32(count);
            b.u32(d);
        }
        b.close();
        if tb.cts.iter().any(|&c| c != 0) {
            let negative = tb.cts.iter().any(|&c| c < 0);
            let ctts = runs(tb.cts.iter().map(|&c| c as u32));
            b.open_full(b"ctts", if negative { 1 } else { 0 }, 0);
            b.u32(ctts.len() as u32);
            for (count, c) in ctts {
                b.u32(count);
                b.u32(c);
            }
            b.close();
        }
        if video && self.samples.iter().any(|s| !s.sync) {
            let sync: Vec<u32> = (0..self.samples.len())
                .filter(|&i| self.samples[i].sync)
                .map(|i| i as u32 + 1)
                .collect();
            b.open_full(b"stss", 0, 0);
            b.u32(sync.len() as u32);
            for s in sync {
                b.u32(s);
            }
            b.close();
        }
        // one sample per chunk: offsets of every sample (samples of tracks interleave freely)
        b.open_full(b"stsc", 0, 0);
        if self.samples.is_empty() {
            b.u32(0);
        } else {
            b.u32(1);
            b.u32(1);
            b.u32(1);
            b.u32(1);
        }
        b.close();
        b.open_full(b"stsz", 0, 0);
        b.u32(0);
        b.u32(self.samples.len() as u32);
        for s in &self.samples {
            b.u32(s.size);
        }
        b.close();
        let wide = self.samples.iter().any(|s| s.offset > u32::MAX as u64);
        b.open_full(if wide { b"co64" } else { b"stco" }, 0, 0);
        b.u32(self.samples.len() as u32);
        for s in &self.samples {
            if wide {
                b.u64(s.offset);
            } else {
                b.u32(s.offset as u32);
            }
        }
        b.close();
        b.close(); // stbl
        b.close(); // minf
        b.close(); // mdia
        b.close(); // trak
        Ok(())
    }

    fn stsd(&self, b: &mut Boxes) {
        b.open_full(b"stsd", 0, 0);
        b.u32(1);
        match &self.kind {
            TrackKind::H264 { width, height, .. } => {
                b.open(b"avc1");
                b.zeros(6);
                b.u16(1); // data reference index
                b.zeros(16);
                b.u16((*width).min(0xffff) as u16);
                b.u16((*height).min(0xffff) as u16);
                b.u32(0x0048_0000);
                b.u32(0x0048_0000);
                b.u32(0);
                b.u16(1); // frame count
                b.zeros(32); // compressor name
                b.u16(0x18); // depth
                b.u16(0xffff); // pre-defined -1
                b.open(b"avcC");
                b.u8(1);
                let sps = self.sps.first();
                b.u8(sps.and_then(|s| s.get(1)).copied().unwrap_or(66));
                b.u8(sps.and_then(|s| s.get(2)).copied().unwrap_or(0));
                b.u8(sps.and_then(|s| s.get(3)).copied().unwrap_or(30));
                b.u8(0xff); // 4-byte NAL lengths
                b.u8(0xe0 | self.sps.len().min(31) as u8);
                for s in self.sps.iter().take(31) {
                    b.u16(s.len() as u16);
                    b.raw(s);
                }
                b.u8(self.pps.len().min(255) as u8);
                for p in self.pps.iter().take(255) {
                    b.u16(p.len() as u16);
                    b.raw(p);
                }
                b.close();
                b.close();
            }
            TrackKind::Aac {
                rate,
                channels,
                config,
                avg_bitrate,
                ..
            } => {
                let asc = config
                    .as_ref()
                    .map(|c| c.raw.clone())
                    .or_else(|| AudioConfig::make(2, *rate, (*channels).min(7)).map(|c| c.raw))
                    .unwrap_or_default();
                b.open(b"mp4a");
                b.zeros(6);
                b.u16(1);
                b.zeros(8);
                b.u16((*channels).clamp(1, 0xffff) as u16);
                b.u16(16);
                b.zeros(4);
                b.u32(if *rate <= 0xffff { *rate << 16 } else { 0 });
                b.open_full(b"esds", 0, 0);
                let dsi = descriptor(5, &asc);
                let mut dcd = vec![0x40, 0x15]; // MPEG-4 audio, audio stream
                dcd.extend_from_slice(&self.max_size.min(0xff_ffff).to_be_bytes()[1..]);
                let avg = if *avg_bitrate > 0 {
                    *avg_bitrate
                } else {
                    self.average_bitrate()
                };
                dcd.extend_from_slice(&avg.to_be_bytes()); // max
                dcd.extend_from_slice(&avg.to_be_bytes()); // average
                dcd.extend_from_slice(&dsi);
                let mut es = vec![0, 0, 0]; // ES_ID 0, no flags
                es.extend_from_slice(&descriptor(4, &dcd));
                es.extend_from_slice(&descriptor(6, &[2]));
                b.raw(&descriptor(3, &es));
                b.close();
                b.close();
            }
        }
        b.close();
    }

    fn average_bitrate(&self) -> u32 {
        let dur: u64 = self
            .samples
            .len()
            .saturating_mul(1024)
            .try_into()
            .unwrap_or(u64::MAX);
        if dur == 0 {
            return 0;
        }
        (self.total_bytes as u128 * 8 * self.timescale as u128 / dur as u128).min(u32::MAX as u128)
            as u32
    }
}

struct Tables {
    durations: Vec<u32>,
    cts: Vec<i32>,
    duration: u64,
}

fn runs(v: impl Iterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut out: Vec<(u32, u32)> = vec![];
    for x in v {
        match out.last_mut() {
            Some((n, y)) if *y == x => *n += 1,
            _ => out.push((1, x)),
        }
    }
    out
}

/// An MPEG-4 descriptor (ISO/IEC 14496-1 §8.3.3): tag, 4-byte expandable length, body.
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let n = body.len().min(0x0fff_ffff) as u32;
    let mut d = vec![
        tag,
        0x80 | ((n >> 21) & 0x7f) as u8,
        0x80 | ((n >> 14) & 0x7f) as u8,
        0x80 | ((n >> 7) & 0x7f) as u8,
        (n & 0x7f) as u8,
    ];
    d.extend_from_slice(&body[..n as usize]);
    d
}

fn matrix(b: &mut Boxes) {
    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
        b.u32(v);
    }
}

/// A box writer: nested boxes, sizes patched when each closes.
#[derive(Default)]
struct Boxes {
    out: Vec<u8>,
    open: Vec<usize>,
}

impl Boxes {
    fn open(&mut self, ty: &[u8; 4]) {
        self.open.push(self.out.len());
        self.out.extend_from_slice(&[0, 0, 0, 0]);
        self.out.extend_from_slice(ty);
    }
    fn open_full(&mut self, ty: &[u8; 4], version: u8, flags: u32) {
        self.open(ty);
        self.u32(((version as u32) << 24) | (flags & 0xff_ffff));
    }
    fn close(&mut self) {
        if let Some(start) = self.open.pop() {
            let n = (self.out.len() - start).min(u32::MAX as usize) as u32;
            self.out[start..start + 4].copy_from_slice(&n.to_be_bytes());
        }
    }
    fn raw(&mut self, b: &[u8]) {
        self.out.extend_from_slice(b);
    }
    fn zeros(&mut self, n: usize) {
        self.out.resize(self.out.len() + n, 0);
    }
    fn u8(&mut self, v: u8) {
        self.out.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.raw(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.raw(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.raw(&v.to_be_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::{self, Codec};

    const SPS: &[u8] = &[
        0x67, 0x64, 0x00, 0x1e, 0xac, 0xd9, 0x41, 0x41, 0xfb, 0x01, 0x10,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];

    fn file(tracks: Vec<TrackKind>, feed: impl FnOnce(&mut Muxer, &mut Vec<u8>)) -> Vec<u8> {
        let (mut m, h) = Muxer::new(tracks).unwrap();
        let mut f = h.bytes;
        feed(&mut m, &mut f);
        assert_eq!(m.payload_end(), f.len() as u64);
        let t = m.finish().unwrap();
        let o = t.mdat_size_offset as usize;
        f[o..o + 8].copy_from_slice(&t.mdat_size);
        assert_eq!(t.moov_offset, f.len() as u64);
        f.extend_from_slice(&t.moov);
        f
    }

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = vec![];
        for n in nals {
            v.extend_from_slice(&[0, 0, 0, 1]);
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn h264_and_aac_round_trip() {
        let mut seq = vec![0, 0, 0, 1];
        seq.extend_from_slice(SPS);
        seq.extend_from_slice(&[0, 0, 1]);
        seq.extend_from_slice(PPS);
        let asc = AudioConfig::make(2, 44100, 1).unwrap();
        let f = file(
            vec![
                TrackKind::H264 {
                    width: 96,
                    height: 96,
                    sequence_header: seq,
                },
                TrackKind::Aac {
                    rate: 44100,
                    channels: 1,
                    config: Some(asc.clone()),
                    adts: false,
                    avg_bitrate: 0,
                },
            ],
            |m, f| {
                for i in 0..10i64 {
                    let idr: &[u8] = &[0x65, 0x88, i as u8];
                    let p: &[u8] = &[0x41, 0x9a, i as u8];
                    let s = annexb(&[if i % 5 == 0 { idr } else { p }]);
                    f.extend(
                        m.add_sample(0, &s, Some(i * 333_333), Some(333_333), None)
                            .unwrap(),
                    );
                    f.extend(
                        m.add_sample(1, &[i as u8; 7], Some(i * 232_199), Some(232_199), None)
                            .unwrap(),
                    );
                }
            },
        );
        let movie = mp4::parse(&mut f.as_slice()).unwrap();
        assert_eq!(movie.tracks.len(), 2);
        let v = &movie.tracks[0];
        match &v.codec {
            Codec::H264 {
                sps,
                pps,
                width,
                height,
                nal_length,
                ..
            } => {
                assert_eq!((sps[0].as_slice(), pps[0].as_slice()), (SPS, PPS));
                assert_eq!((*width, *height, *nal_length), (96, 96, 4));
            }
            c => panic!("{c:?}"),
        }
        assert_eq!(v.samples.len(), 10);
        assert!(v.samples[0].sync && !v.samples[1].sync && v.samples[5].sync);
        assert_eq!(v.hns(v.samples[3].dts), 999_999);
        match &movie.tracks[1].codec {
            Codec::Aac { config, rate, .. } => {
                assert_eq!((config.raw.clone(), *rate), (asc.raw.clone(), 44100))
            }
            c => panic!("{c:?}"),
        }
        let mut d = mp4::Demuxer::new(movie);
        let (mut n, mut audio) = (0, 0u8);
        let mut src = f.as_slice();
        while let Some(s) = d.read(&mut src).unwrap() {
            if s.track == 1 {
                assert_eq!(s.data, vec![audio; 7]);
                audio += 1;
            }
            n += 1;
        }
        assert_eq!((n, audio), (20, 10));
    }

    #[test]
    fn parameter_sets_from_samples_and_reordering() {
        let f = file(
            vec![TrackKind::H264 {
                width: 64,
                height: 48,
                sequence_header: vec![],
            }],
            |m, f| {
                // decode order I P B B: presentation 0 3 1 2
                for (i, t) in [0i64, 3, 1, 2].into_iter().enumerate() {
                    let nal: &[u8] = if i == 0 { &[0x65, 1] } else { &[0x41, 2] };
                    let s = if i == 0 {
                        annexb(&[SPS, PPS, nal])
                    } else {
                        annexb(&[nal])
                    };
                    f.extend(
                        m.add_sample(0, &s, Some(t * 400_000), Some(400_000), None)
                            .unwrap(),
                    );
                }
            },
        );
        let movie = mp4::parse(&mut f.as_slice()).unwrap();
        let t = &movie.tracks[0];
        let Codec::H264 { sps, .. } = &t.codec else {
            panic!()
        };
        assert_eq!(sps[0], SPS);
        let pts: Vec<i64> = t
            .samples
            .iter()
            .map(|s| t.hns(s.dts + s.cts_offset as i64))
            .collect();
        assert_eq!(pts, [0, 1_200_000, 400_000, 800_000]);
    }

    fn lengths(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = vec![];
        for n in nals {
            v.extend_from_slice(&(n.len() as u32).to_be_bytes());
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn length_prefixed_samples() {
        // a first unit of 300 bytes: its length (00 00 01 2c) reads like a 3-byte start code
        let mut big = vec![0x65u8];
        big.resize(300, 0x11);
        let f = file(
            vec![TrackKind::H264 {
                width: 16,
                height: 16,
                sequence_header: vec![],
            }],
            |m, f| {
                let s0 = lengths(&[&big, SPS, PPS]);
                assert!(s0.starts_with(&[0, 0, 1]));
                f.extend(m.add_sample(0, &s0, Some(0), Some(1), None).unwrap());
                let s1 = lengths(&[&[0x41, 7]]);
                f.extend(m.add_sample(0, &s1, Some(1), Some(1), None).unwrap());
                // a sample that does not chain is refused, not misread
                assert_eq!(
                    m.add_sample(0, &[0, 0, 0, 9, 1], None, None, None),
                    Err(MuxError::Invalid)
                );
            },
        );
        let movie = mp4::parse(&mut f.as_slice()).unwrap();
        let t = &movie.tracks[0];
        let Codec::H264 { sps, pps, .. } = &t.codec else {
            panic!()
        };
        assert_eq!((sps[0].as_slice(), pps[0].as_slice()), (SPS, PPS));
        assert!(t.samples[0].sync && !t.samples[1].sync);
        assert_eq!(
            t.samples[0].size as usize,
            4 * 3 + 300 + SPS.len() + PPS.len()
        );
    }

    #[test]
    fn adts_is_stripped_and_configures() {
        let cfg = AudioConfig::make(2, 48000, 2).unwrap();
        // a 7-byte ADTS header (no CRC) for AAC-LC 48 kHz stereo, frame length 10
        let len = 10usize;
        let hdr = [
            0xff,
            0xf1,
            (1 << 6) | (3 << 2),
            (2 << 6) | ((len >> 11) as u8 & 3),
            (len >> 3) as u8,
            ((len & 7) as u8) << 5 | 0x1f,
            0xfc,
        ];
        let mut frame = hdr.to_vec();
        frame.extend_from_slice(&[9, 8, 7]);
        let f = file(
            vec![TrackKind::Aac {
                rate: 48000,
                channels: 2,
                config: None,
                adts: true,
                avg_bitrate: 0,
            }],
            |m, f| {
                f.extend(m.add_sample(0, &frame, Some(0), None, None).unwrap());
            },
        );
        let movie = mp4::parse(&mut f.as_slice()).unwrap();
        match &movie.tracks[0].codec {
            Codec::Aac { config, .. } => assert_eq!(config.raw, cfg.raw),
            c => panic!("{c:?}"),
        }
        assert_eq!(movie.tracks[0].samples[0].size, 3);
    }

    #[test]
    fn bounds() {
        let (mut m, _) = Muxer::new(vec![TrackKind::Aac {
            rate: 8000,
            channels: 1,
            config: None,
            adts: false,
            avg_bitrate: 0,
        }])
        .unwrap();
        assert_eq!(
            m.add_sample(1, &[1], None, None, None),
            Err(MuxError::Invalid)
        );
        assert_eq!(
            m.add_sample(0, &vec![0; MAX_SAMPLE_BYTES + 1], None, None, None),
            Err(MuxError::TooLarge)
        );
        // hostile times do not overflow
        m.add_sample(0, &[1], Some(i64::MAX), Some(i64::MAX), None)
            .unwrap();
        m.add_sample(0, &[1], Some(i64::MIN), None, None).unwrap();
        let t = m.finish().unwrap();
        assert!(!t.moov.is_empty());
        assert_eq!(
            m.add_sample(0, &[1], None, None, None),
            Err(MuxError::Finished)
        );
        assert!(
            Muxer::new(vec![
                TrackKind::H264 {
                    width: 1,
                    height: 1,
                    sequence_header: vec![]
                };
                MAX_TRACKS + 1
            ])
            .is_err()
        );
    }

    #[test]
    fn empty_movie() {
        let f = file(vec![], |_, _| {});
        // no tracks: ftyp + mdat + moov, which our demuxer rightly refuses
        assert!(mp4::parse(&mut f.as_slice()).is_err());
        assert_eq!(&f[4..8], b"ftyp");
    }
}
