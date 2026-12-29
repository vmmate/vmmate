//! The MPEG-1 stream splitter's file side: MPEG-1 (and MPEG-2) program streams, MPEG audio
//! elementary streams (layers I-III, with ID3v2 tags skipped) and MPEG video elementary
//! streams. Written from ISO/IEC 11172-1/-2/-3 (pack, system header and packet syntax, the audio
//! frame header, the video sequence header), ISO/IEC 13818-1's PES header, and Microsoft's
//! MPEG1WAVEFORMAT / MPEGLAYER3WAVEFORMAT / MPEG1VIDEOINFO documentation.
//!
//! The whole file is read once, front to back, in bounded windows; every packet lies inside the
//! file and the packet count is capped like the other splitters'.

use super::{
    Error, FORMAT_WAVEFORMATEX, MAX_PACKETS, MEDIATYPE_AUDIO, MEDIATYPE_VIDEO, MediaType, Packet,
    Parsed, Stream, fourcc_guid, muldiv,
};
use crate::mp4::Source;
use crate::mpegvideo;

pub const SUBTYPE_MPEG1_PACKET: u128 = 0xe436eb80_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_MPEG1_PAYLOAD: u128 = 0xe436eb81_524f_11ce_9f53_0020af0ba770;
pub const SUBTYPE_MPEG1_AUDIO_PAYLOAD: u128 = 0x00000050_0000_0010_8000_00aa00389b71;
pub const FORMAT_MPEG_VIDEO: u128 = 0x05589f82_c356_11ce_bf01_00aa0055595a;
/// MEDIASUBTYPE_MPEG2_VIDEO and FORMAT_MPEG2Video (MPEG2VIDEOINFO), offered under
/// VMMATE_MEDIA_GAPS=1 for MPEG-2 video (the built-in decoder behind the MPEG video decoder).
pub const SUBTYPE_MPEG2_VIDEO: u128 = 0xe06d8026_db46_11cf_b4d1_00805f6cbbea;
pub const FORMAT_MPEG2_VIDEO: u128 = 0xe06d80e3_db46_11cf_b4d1_00805f6cbbea;

/// How far a resynchronisation scan looks for the next start code or frame header.
const MAX_RESYNC: u64 = 1 << 20;
/// Bytes kept from the first video packets to find the sequence header in.
const MAX_HEADER_PROBE: usize = 64 << 10;

/// Buffered front-to-back reading of the source.
struct Reader<'a> {
    src: &'a mut dyn Source,
    size: u64,
    /// File offset of buf[0].
    base: u64,
    buf: Vec<u8>,
}

const WINDOW: usize = 256 << 10;

impl<'a> Reader<'a> {
    fn new(src: &'a mut dyn Source) -> Reader<'a> {
        let size = src.size();
        Reader {
            src,
            size,
            base: 0,
            buf: vec![],
        }
    }

    /// Up to `n` bytes at `pos` (fewer at the end of the file); None on a read error.
    fn at(&mut self, pos: u64, n: usize) -> Option<&[u8]> {
        if pos >= self.size {
            return Some(&[]);
        }
        let n = (n as u64).min(self.size - pos) as usize;
        let have = pos >= self.base && pos + n as u64 <= self.base + self.buf.len() as u64;
        if !have {
            let len = (n.max(WINDOW) as u64).min(self.size - pos) as usize;
            self.buf.resize(len, 0);
            if !self.src.read_at(pos, &mut self.buf) {
                self.buf.clear();
                return None;
            }
            self.base = pos;
        }
        let o = (pos - self.base) as usize;
        Some(&self.buf[o..o + n])
    }
}

/// An MPEG audio frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioHeader {
    /// 1 (MPEG-1), 2 (MPEG-2), 25 (MPEG-2.5).
    pub version: u8,
    /// 1, 2 or 3.
    pub layer: u8,
    pub protection_bit: bool,
    pub bitrate: u32,
    pub rate: u32,
    pub padding: bool,
    pub private_bit: bool,
    pub mode: u8,
    pub mode_ext: u8,
    pub copyright: bool,
    pub original: bool,
    pub emphasis: u8,
}

const BITRATES: [[u16; 15]; 5] = [
    // MPEG-1 layer I, II, III
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    // MPEG-2/2.5 layer I, layers II and III
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

impl AudioHeader {
    pub fn parse(b: &[u8]) -> Option<AudioHeader> {
        if b.len() < 4 || b[0] != 0xff || b[1] & 0xe0 != 0xe0 {
            return None;
        }
        let version = match (b[1] >> 3) & 3 {
            0 => 25,
            2 => 2,
            3 => 1,
            _ => return None,
        };
        let layer = match (b[1] >> 1) & 3 {
            1 => 3,
            2 => 2,
            3 => 1,
            _ => return None,
        };
        let bi = (b[2] >> 4) as usize;
        let si = ((b[2] >> 2) & 3) as usize;
        if bi == 0 || bi == 15 || si == 3 {
            return None; // free format and reserved values are not supported
        }
        let table = match (version, layer) {
            (1, l) => (l - 1) as usize,
            (_, 1) => 3,
            _ => 4,
        };
        let base = [44100, 48000, 32000][si];
        let rate = match version {
            1 => base,
            2 => base / 2,
            _ => base / 4,
        };
        Some(AudioHeader {
            version,
            layer,
            protection_bit: b[1] & 1 != 0,
            bitrate: BITRATES[table][bi] as u32 * 1000,
            rate,
            padding: b[2] & 2 != 0,
            private_bit: b[2] & 1 != 0,
            mode: b[3] >> 6,
            mode_ext: (b[3] >> 4) & 3,
            copyright: b[3] & 8 != 0,
            original: b[3] & 4 != 0,
            emphasis: b[3] & 3,
        })
    }

    pub fn samples(&self) -> u32 {
        match (self.layer, self.version) {
            (1, _) => 384,
            (3, v) if v != 1 => 576,
            _ => 1152,
        }
    }

    /// The frame's length in bytes (with padding when `padded`).
    pub fn frame_len(&self, padded: bool) -> u32 {
        let pad = padded as u32;
        if self.layer == 1 {
            (12 * self.bitrate / self.rate + pad) * 4
        } else {
            self.samples() / 8 * self.bitrate / self.rate + pad
        }
    }

    pub fn channels(&self) -> u16 {
        if self.mode == 3 { 1 } else { 2 }
    }

    /// MPEG1WAVEFORMAT (WAVEFORMATEX with WAVE_FORMAT_MPEG and the ACM_MPEG_ fields).
    pub fn mpeg1waveformat(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(40);
        v.extend_from_slice(&0x50u16.to_le_bytes());
        v.extend_from_slice(&self.channels().to_le_bytes());
        v.extend_from_slice(&self.rate.to_le_bytes());
        v.extend_from_slice(&(self.bitrate / 8).to_le_bytes());
        v.extend_from_slice(&(self.frame_len(false) as u16).to_le_bytes());
        v.extend_from_slice(&0u16.to_le_bytes()); // wBitsPerSample
        v.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        let layer: u16 = [1, 2, 4][self.layer as usize - 1];
        v.extend_from_slice(&layer.to_le_bytes());
        v.extend_from_slice(&self.bitrate.to_le_bytes());
        let mode: u16 = [1, 2, 4, 8][self.mode as usize];
        v.extend_from_slice(&mode.to_le_bytes());
        let ext: u16 = if self.mode == 1 {
            1 << self.mode_ext
        } else {
            0
        };
        v.extend_from_slice(&ext.to_le_bytes());
        v.extend_from_slice(&(self.emphasis as u16 + 1).to_le_bytes());
        let flags = self.private_bit as u16
            | (self.copyright as u16) << 1
            | (self.original as u16) << 2
            | (self.protection_bit as u16) << 3
            | ((self.version == 1) as u16) << 4;
        v.extend_from_slice(&flags.to_le_bytes());
        v.extend_from_slice(&[0u8; 8]); // dwPTSLow, dwPTSHigh
        v
    }

    /// MPEGLAYER3WAVEFORMAT (layer III only).
    pub fn mpeglayer3waveformat(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(30);
        v.extend_from_slice(&0x55u16.to_le_bytes());
        v.extend_from_slice(&self.channels().to_le_bytes());
        v.extend_from_slice(&self.rate.to_le_bytes());
        v.extend_from_slice(&(self.bitrate / 8).to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // nBlockAlign
        v.extend_from_slice(&0u16.to_le_bytes());
        v.extend_from_slice(&12u16.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // MPEGLAYER3_ID_MPEG
        v.extend_from_slice(&0u32.to_le_bytes()); // MPEGLAYER3_FLAG_PADDING_ISO
        v.extend_from_slice(&(self.frame_len(false) as u16).to_le_bytes()); // nBlockSize
        v.extend_from_slice(&1u16.to_le_bytes()); // nFramesPerBlock
        v.extend_from_slice(&0u16.to_le_bytes()); // nCodecDelay
        v
    }

    /// The media types an audio pin offers, preferred first.
    pub fn types(&self) -> Vec<MediaType> {
        let t = |sub: u128, format: Vec<u8>| MediaType {
            major: MEDIATYPE_AUDIO,
            sub,
            fixed: true,
            temporal: false,
            sample_size: 1,
            format_type: FORMAT_WAVEFORMATEX,
            format,
        };
        let mut v = vec![
            t(SUBTYPE_MPEG1_AUDIO_PAYLOAD, self.mpeg1waveformat()),
            t(SUBTYPE_MPEG1_PAYLOAD, self.mpeg1waveformat()),
        ];
        if self.layer == 3 {
            v.push(t(fourcc_guid(0x55), self.mpeglayer3waveformat()));
        }
        v
    }
}

/// MPEG1VIDEOINFO for a sequence header (`seq` are its bytes, start code included).
fn video_type(s: &mpegvideo::Sequence, seq: &[u8], time_code: u32) -> MediaType {
    let (num, den) = s.rate.unwrap_or((25, 1));
    let mut f = Vec::with_capacity(56 + seq.len());
    for v in [0i32, 0, s.width as i32, s.height as i32, 0, 0, 0, 0] {
        f.extend_from_slice(&v.to_le_bytes()); // rcSource, rcTarget
    }
    let bit_rate = if s.bit_rate == 0x3ffff {
        0
    } else {
        s.bit_rate.saturating_mul(400)
    };
    f.extend_from_slice(&bit_rate.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&muldiv(den as u64, 10_000_000, num as u64).to_le_bytes());
    // BITMAPINFOHEADER: size, width, height, then zeros but the pixels per metre
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&(s.width as i32).to_le_bytes());
    f.extend_from_slice(&(s.height as i32).to_le_bytes());
    f.extend_from_slice(&[0u8; 12]); // planes, bit count, compression, size image
    f.extend_from_slice(&2000i32.to_le_bytes());
    f.extend_from_slice(&2000i32.to_le_bytes());
    f.extend_from_slice(&[0u8; 8]);
    f.extend_from_slice(&time_code.to_le_bytes());
    f.extend_from_slice(&(seq.len() as u32).to_le_bytes());
    f.extend_from_slice(seq);
    MediaType {
        major: MEDIATYPE_VIDEO,
        sub: SUBTYPE_MPEG1_PAYLOAD,
        fixed: true,
        temporal: false,
        sample_size: 1,
        format_type: FORMAT_MPEG_VIDEO,
        format: f,
    }
}

/// The sequence header at b[0] with the sequence extension that follows it (MPEG2VIDEOINFO's
/// dwSequenceHeader), and the extension's (profile, level) as AM_MPEG2Profile / AM_MPEG2Level.
fn mpeg2_header(b: &[u8], s: &mpegvideo::Sequence) -> (Vec<u8>, u32, u32) {
    let mut end = s.len.min(b.len());
    let (mut profile, mut level) = (0, 0);
    if b.get(end..end + 5)
        .is_some_and(|e| e[..4] == [0, 0, 1, 0xb5] && e[4] >> 4 == 1)
    {
        let next = mpegvideo::start_codes(&b[end + 4..])
            .next()
            .map_or(b.len(), |n| end + 4 + n);
        if let Some(e) = b.get(end + 4..end + 6) {
            let (p, l) = ((e[0] & 7) as u32, (e[1] >> 4) as u32);
            profile = if (1..=5).contains(&p) { 6 - p } else { 0 };
            level = if matches!(l, 4 | 6 | 8 | 10) {
                (12 - l) / 2
            } else {
                0
            };
        }
        end = next.min(end + 256);
    }
    (b[..end].to_vec(), profile, level)
}

/// An MPEG-2 video type: MEDIASUBTYPE_MPEG2_VIDEO with an MPEG2VIDEOINFO (VIDEOINFOHEADER2,
/// dwStartTimeCode, cbSequenceHeader, dwProfile, dwLevel, dwFlags, the sequence header).
fn mpeg2_video_type(s: &mpegvideo::Sequence, probe: &[u8], time_code: u32) -> MediaType {
    let (hdr, profile, level) = mpeg2_header(probe, s);
    let (num, den) = s.rate.unwrap_or((25, 1));
    let mut f = Vec::with_capacity(132 + hdr.len());
    for v in [0i32, 0, s.width as i32, s.height as i32, 0, 0, 0, 0] {
        f.extend_from_slice(&v.to_le_bytes());
    }
    let bit_rate = if s.bit_rate == 0x3ffff {
        0
    } else {
        s.bit_rate.saturating_mul(400)
    };
    f.extend_from_slice(&bit_rate.to_le_bytes());
    f.extend_from_slice(&0u32.to_le_bytes());
    f.extend_from_slice(&muldiv(den as u64, 10_000_000, num as u64).to_le_bytes());
    // aspect_ratio_information (6.3.3, table 6-3): the picture's display aspect
    let (ax, ay) = match hdr.get(7).map(|b| b >> 4) {
        Some(1) => {
            let (w, h) = (s.width.max(1), s.height.max(1));
            let g = gcd(w, h);
            (w / g, h / g)
        }
        Some(3) => (16, 9),
        Some(4) => (221, 100),
        _ => (4, 3),
    };
    // dwInterlaceFlags, dwCopyProtectFlags, picture aspect, control, reserved
    for v in [0u32, 0, ax, ay, 0, 0] {
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&(s.width as i32).to_le_bytes());
    f.extend_from_slice(&(s.height as i32).to_le_bytes());
    f.extend_from_slice(&[0u8; 28]);
    for v in [time_code, hdr.len() as u32, profile, level, 0] {
        f.extend_from_slice(&v.to_le_bytes());
    }
    f.extend_from_slice(&hdr);
    MediaType {
        major: MEDIATYPE_VIDEO,
        sub: SUBTYPE_MPEG2_VIDEO,
        fixed: true,
        temporal: false,
        sample_size: 1,
        format_type: FORMAT_MPEG2_VIDEO,
        format: f,
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The GOP header's time code as MPEG1VIDEOINFO's dwStartTimeCode (its 25 bits).
fn gop_time_code(payload: &[u8]) -> Option<u32> {
    let i =
        mpegvideo::start_codes(payload).find(|&i| payload.get(i + 3) == Some(&mpegvideo::GOP))?;
    let b = payload.get(i + 4..i + 8)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]) >> 7)
}

/// Whether a video payload starts something decodable on its own (sequence header, GOP, or an
/// I picture).
fn video_sync(payload: &[u8]) -> bool {
    mpegvideo::start_codes(payload).any(|i| match payload.get(i + 3) {
        Some(&mpegvideo::SEQUENCE_HEADER) | Some(&mpegvideo::GOP) => true,
        Some(&mpegvideo::PICTURE) => payload.get(i + 5).is_some_and(|b| (b >> 3) & 7 == 1),
        _ => false,
    })
}

/// A program stream's elementary stream being collected.
struct Es {
    packets: Vec<Packet>,
    /// (PTS in 90 kHz) of each packet, or None.
    pts: Vec<Option<u64>>,
    probe: Vec<u8>,
    max_size: u32,
}

impl Es {
    fn new() -> Es {
        Es {
            packets: vec![],
            pts: vec![],
            probe: vec![],
            max_size: 0,
        }
    }
}

fn pts_at(b: &[u8]) -> Option<u64> {
    if b.len() < 5 || b[0] & 1 == 0 || b[2] & 1 == 0 || b[4] & 1 == 0 {
        return None;
    }
    Some(
        (((b[0] >> 1) & 7) as u64) << 30
            | (b[1] as u64) << 22
            | ((b[2] >> 1) as u64) << 15
            | (b[3] as u64) << 7
            | (b[4] >> 1) as u64,
    )
}

/// A parsed MPEG file.
pub fn mpeg(src: &mut dyn Source) -> Result<Parsed, Error> {
    let mut r = Reader::new(src);
    let head = r.at(0, 12).ok_or(Error::Io)?.to_vec();
    if head.len() < 4 || head.starts_with(b"RIFF") {
        return Err(Error::Invalid("not an MPEG stream"));
    }
    match head[..4] {
        [0, 0, 1, 0xba] => system(&mut r),
        [0, 0, 1, 0xb3] => video_es(&mut r),
        _ => audio_es(&mut r),
    }
}

/// Finds the next 00 00 01 prefix at or after `pos` (within MAX_RESYNC).
fn next_start(r: &mut Reader, mut pos: u64) -> Result<Option<u64>, Error> {
    let limit = pos.saturating_add(MAX_RESYNC);
    while pos + 4 <= r.size && pos < limit {
        let b = r.at(pos, 4096).ok_or(Error::Io)?;
        if b.len() < 4 {
            return Ok(None);
        }
        if let Some(i) = mpegvideo::start_codes(b).next() {
            return Ok(Some(pos + i as u64));
        }
        pos += (b.len() - 3) as u64;
    }
    Ok(None)
}

fn system(r: &mut Reader) -> Result<Parsed, Error> {
    let mut audio: Option<(u8, Es)> = None;
    let mut video: Option<(u8, Es)> = None;
    let mut pos = 0u64;
    let mut count = 0usize;
    while let Some(at) = next_start(r, pos)? {
        let h = r.at(at, 16).ok_or(Error::Io)?.to_vec();
        if h.len() < 4 {
            break;
        }
        let code = h[3];
        match code {
            0xba => {
                // pack header: MPEG-2 ('01' after the start code) or MPEG-1 ('0010')
                pos = if h.len() >= 14 && h[4] & 0xc0 == 0x40 {
                    at + 14 + (h[13] & 7) as u64
                } else {
                    at + 12
                };
                continue;
            }
            0xb9 => {
                pos = at + 4;
                continue;
            }
            0xbb..=0xff => {}
            _ => {
                pos = at + 4;
                continue;
            }
        }
        if h.len() < 6 {
            break;
        }
        let len = u16::from_be_bytes([h[4], h[5]]) as u64;
        let end = (at + 6 + len).min(r.size);
        pos = at + 6 + len;
        let is_audio = (0xc0..=0xdf).contains(&code);
        let is_video = (0xe0..=0xef).contains(&code);
        if !is_audio && !is_video {
            continue;
        }
        // the packet header (MPEG-2 PES or MPEG-1)
        let ph = r.at(at + 6, 32).ok_or(Error::Io)?.to_vec();
        let (hdr, pts) = if ph.first().is_some_and(|b| b & 0xc0 == 0x80) {
            if ph.len() < 3 {
                continue;
            }
            let pts = (ph[1] & 0x80 != 0).then(|| pts_at(&ph[3..])).flatten();
            (3 + ph[2] as u64, pts)
        } else {
            let mut i = 0usize;
            while i < 16 && ph.get(i) == Some(&0xff) {
                i += 1;
            }
            if ph.get(i).is_some_and(|b| b & 0xc0 == 0x40) {
                i += 2;
            }
            match ph.get(i).map(|b| b & 0xf0) {
                Some(0x20) => (i as u64 + 5, pts_at(&ph[i..])),
                Some(0x30) => (i as u64 + 10, pts_at(&ph[i..])),
                _ => (i as u64 + 1, None),
            }
        };
        let start = at + 6 + hdr;
        if start >= end {
            continue;
        }
        let size = (end - start) as u32;
        let slot = if is_audio { &mut audio } else { &mut video };
        if slot.is_none() {
            *slot = Some((code, Es::new()));
        }
        let Some((id, es)) = slot.as_mut() else {
            continue;
        };
        if *id != code {
            continue; // only the first stream of each kind
        }
        count += 1;
        if count > MAX_PACKETS {
            return Err(Error::Invalid("too many packets"));
        }
        let sync = if is_video {
            let payload = r.at(start, size as usize).ok_or(Error::Io)?;
            let s = video_sync(payload);
            if es.probe.len() < MAX_HEADER_PROBE {
                let take = payload.len().min(MAX_HEADER_PROBE - es.probe.len());
                es.probe.extend_from_slice(&payload[..take]);
            }
            s
        } else {
            if es.probe.len() < 4 {
                let payload = r.at(start, size.min(4096) as usize).ok_or(Error::Io)?;
                if let Some(i) = (0..payload.len().saturating_sub(3))
                    .find(|&i| AudioHeader::parse(&payload[i..]).is_some())
                {
                    es.probe = payload[i..i + 4].to_vec();
                }
            }
            true
        };
        es.max_size = es.max_size.max(size);
        es.packets.push(Packet {
            offset: start,
            size,
            start: 0,
            stop: 0,
            sync,
            timed: pts.is_some(),
        });
        es.pts.push(pts);
    }
    // times: PTS relative to the first PTS of the file; untimed packets carry the last time
    let base = [&audio, &video]
        .iter()
        .filter_map(|s| {
            s.as_ref()
                .and_then(|(_, es)| es.pts.iter().flatten().next().copied())
        })
        .min()
        .unwrap_or(0);
    let mut streams = vec![];
    let mut duration = 0i64;
    if let Some((vid, mut es)) = video {
        let at = mpegvideo::start_codes(&es.probe)
            .find(|&i| es.probe.get(i + 3) == Some(&mpegvideo::SEQUENCE_HEADER));
        if let Some(i) = at {
            // MPEG-2 video (a sequence extension after the header) is not this splitter's: the
            // decoder behind it is MPEG-1 only, and half a file must not play
            let mpeg2 =
                mpegvideo::start_codes(&es.probe).any(|j| es.probe.get(j + 3) == Some(&0xb5));
            if mpeg2 && !crate::gaps() {
                return Err(Error::Invalid("MPEG-2 video"));
            }
            if let Some(s) = mpegvideo::parse_sequence(&es.probe[i..]) {
                let (num, den) = s.rate.unwrap_or((25, 1));
                let frame = muldiv(den as u64, 10_000_000, num as u64);
                let seq = es.probe[i..i + s.len].to_vec();
                let tc = gop_time_code(&es.probe).unwrap_or(0);
                let end = set_times(&mut es, base, frame, false);
                duration = duration.max(end);
                streams.push(Stream {
                    name: "Video".into(),
                    label: format!("Stream({vid:02X})"),
                    types: vec![if mpeg2 {
                        mpeg2_video_type(&s, &es.probe[i..], tc)
                    } else {
                        video_type(&s, &seq, tc)
                    }],
                    packets: es.packets,
                    max_size: es.max_size,
                    video: true,
                    decode: None,
                    language: String::new(),
                });
            }
        }
    }
    if let Some((aid, mut es)) = audio
        && let Some(h) = AudioHeader::parse(&es.probe)
    {
        let frame = muldiv(h.samples() as u64, 10_000_000, h.rate as u64);
        let end = set_times(&mut es, base, frame, true);
        duration = duration.max(end);
        streams.push(Stream {
            name: "Audio".into(),
            label: format!("Stream({aid:02X})"),
            types: h.types(),
            packets: es.packets,
            max_size: es.max_size,
            video: false,
            decode: None,
            language: String::new(),
        });
    }
    if streams.is_empty() {
        return Err(Error::Invalid("no MPEG audio or video stream"));
    }
    Ok(Parsed { streams, duration })
}

/// Packet times from the PTSs (relative to `base`, 90 kHz): a packet without one carries the
/// last time; every packet ends where the next timed one starts (the last one a `frame` later).
/// Returns the stream's end time.
fn set_times(es: &mut Es, base: u64, frame: i64, monotonic: bool) -> i64 {
    let hns = |p: u64| muldiv(p.saturating_sub(base), 10_000_000, 90_000);
    let mut last = 0i64;
    for (p, pts) in es.packets.iter_mut().zip(&es.pts) {
        if let Some(t) = pts {
            last = if monotonic {
                last.max(hns(*t))
            } else {
                hns(*t)
            };
        }
        p.start = last;
    }
    if monotonic {
        // one backward pass: a packet ends where the next later start is
        let mut next: Option<i64> = None;
        for i in (0..es.packets.len()).rev() {
            let s = es.packets[i].start;
            if let Some(&after) = es.packets.get(i + 1).map(|p| &p.start)
                && after > s
            {
                next = Some(after);
            }
            es.packets[i].stop = next.filter(|&n| n > s).unwrap_or(s.saturating_add(frame));
        }
    } else {
        // video in presentation order with B pictures: one frame each
        for p in &mut es.packets {
            p.stop = p.start.saturating_add(frame);
        }
    }
    es.packets.iter().map(|p| p.stop).max().unwrap_or(0)
}

/// An MPEG audio elementary stream (an ID3v2 tag in front is skipped): one packet per frame.
fn audio_es(r: &mut Reader) -> Result<Parsed, Error> {
    let mut pos = 0u64;
    let id3 = r.at(0, 10).ok_or(Error::Io)?.to_vec();
    if id3.len() == 10 && &id3[..3] == b"ID3" && id3[6..10].iter().all(|b| b & 0x80 == 0) {
        let size = id3[6..10].iter().fold(0u64, |a, &b| (a << 7) | b as u64);
        pos = 10 + size + if id3[5] & 0x10 != 0 { 10 } else { 0 };
    }
    // the first frame: a header whose next frame's header is valid too (or ends the file)
    let limit = pos.saturating_add(MAX_RESYNC);
    let first = loop {
        if pos >= limit || pos + 4 > r.size {
            return Err(Error::Invalid("no MPEG audio frame"));
        }
        let b = r.at(pos, 4).ok_or(Error::Io)?.to_vec();
        if let Some(h) = AudioHeader::parse(&b) {
            let next = pos + h.frame_len(h.padding) as u64;
            let nb = r.at(next, 4).ok_or(Error::Io)?.to_vec();
            if nb.len() < 4
                || AudioHeader::parse(&nb).is_some_and(|n| n.layer == h.layer && n.rate == h.rate)
            {
                break h;
            }
        }
        pos += 1;
    };
    let mut packets = vec![];
    let mut samples = 0u64;
    let mut max_size = 0u32;
    while pos + 4 <= r.size {
        let b = r.at(pos, 4).ok_or(Error::Io)?.to_vec();
        let Some(h) =
            AudioHeader::parse(&b).filter(|h| h.layer == first.layer && h.rate == first.rate)
        else {
            // lost sync (a tag at the end, or damage): look for the next frame
            let mut p = pos + 1;
            let lim = pos.saturating_add(MAX_RESYNC);
            let mut found = None;
            while p + 4 <= r.size && p < lim {
                let w = r.at(p, 4096).ok_or(Error::Io)?.to_vec();
                if w.len() < 4 {
                    break;
                }
                if let Some(i) = (0..w.len() - 3).find(|&i| {
                    AudioHeader::parse(&w[i..])
                        .is_some_and(|n| n.layer == first.layer && n.rate == first.rate)
                }) {
                    found = Some(p + i as u64);
                    break;
                }
                p += (w.len() - 3) as u64;
            }
            match found {
                Some(p) => {
                    pos = p;
                    continue;
                }
                None => break,
            }
        };
        let len = h.frame_len(h.padding) as u64;
        if len < 4 || pos + len > r.size {
            break;
        }
        if packets.len() >= MAX_PACKETS {
            return Err(Error::Invalid("too many frames"));
        }
        let start = muldiv(samples, 10_000_000, first.rate as u64);
        samples += h.samples() as u64;
        packets.push(Packet {
            offset: pos,
            size: len as u32,
            start,
            stop: muldiv(samples, 10_000_000, first.rate as u64),
            sync: true,
            timed: true,
        });
        max_size = max_size.max(len as u32);
        pos += len;
    }
    if packets.is_empty() {
        return Err(Error::Invalid("no MPEG audio frame"));
    }
    let duration = packets.last().map_or(0, |p| p.stop);
    Ok(Parsed {
        streams: vec![Stream {
            name: "Audio".into(),
            label: "Stream(C0)".into(),
            types: first.types(),
            packets,
            max_size,
            video: false,
            decode: None,
            language: String::new(),
        }],
        duration,
    })
}

/// An MPEG video elementary stream: one packet per access unit, times from the frame rate.
fn video_es(r: &mut Reader) -> Result<Parsed, Error> {
    let head = r.at(0, 4096).ok_or(Error::Io)?.to_vec();
    let s = mpegvideo::parse_sequence(&head).ok_or(Error::Invalid("bad sequence header"))?;
    let mpeg2 = mpegvideo::start_codes(&head).any(|j| head.get(j + 3) == Some(&0xb5));
    if mpeg2 && !crate::gaps() {
        return Err(Error::Invalid("MPEG-2 video"));
    }
    let seq = head[..s.len].to_vec();
    let (num, den) = s.rate.unwrap_or((25, 1));
    let frame = muldiv(den as u64, 10_000_000, num as u64);
    let tc = gop_time_code(&head).unwrap_or(0);
    // access unit boundaries: a picture start code ends the unit before it unless the unit
    // has no picture yet (headers belong to the picture after them)
    let mut packets: Vec<Packet> = vec![];
    let mut unit_start = 0u64;
    let mut has_picture = false;
    let mut sync = false;
    let mut pos = 0u64;
    let mut n = 0i64;
    let mut max_size = 0u32;
    let mut close = |at: u64,
                     packets: &mut Vec<Packet>,
                     sync: bool,
                     n: &mut i64,
                     max: &mut u32|
     -> Result<(), Error> {
        if packets.len() >= MAX_PACKETS {
            return Err(Error::Invalid("too many pictures"));
        }
        let size = (at - unit_start).min(mpegvideo::MAX_AU as u64) as u32;
        packets.push(Packet {
            offset: unit_start,
            size,
            start: frame * *n,
            stop: frame * (*n + 1),
            sync,
            timed: true,
        });
        *max = (*max).max(size);
        *n += 1;
        unit_start = at;
        Ok(())
    };
    while let Some(at) = next_start(r, pos)? {
        let b = r.at(at, 6).ok_or(Error::Io)?.to_vec();
        let Some(&code) = b.get(3) else { break };
        pos = at + 4;
        let boundary = matches!(
            code,
            mpegvideo::PICTURE
                | mpegvideo::SEQUENCE_HEADER
                | mpegvideo::GOP
                | mpegvideo::SEQUENCE_END
        );
        if boundary && has_picture {
            close(at, &mut packets, sync, &mut n, &mut max_size)?;
            has_picture = false;
            sync = false;
        }
        match code {
            mpegvideo::SEQUENCE_HEADER | mpegvideo::GOP => sync = true,
            mpegvideo::PICTURE => {
                has_picture = true;
                sync |= b.get(5).is_some_and(|x| (x >> 3) & 7 == 1);
            }
            _ => {}
        }
    }
    if has_picture {
        close(r.size, &mut packets, sync, &mut n, &mut max_size)?;
    }
    if packets.is_empty() {
        return Err(Error::Invalid("no picture"));
    }
    let duration = packets.last().map_or(0, |p| p.stop);
    Ok(Parsed {
        streams: vec![Stream {
            name: "Video".into(),
            label: "Stream(E0)".into(),
            types: vec![if mpeg2 {
                mpeg2_video_type(&s, &head, tc)
            } else {
                video_type(&s, &seq, tc)
            }],
            packets,
            max_size,
            video: true,
            decode: None,
            language: String::new(),
        }],
        duration,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mpeg2_video_info_layout() {
        // 720x480 at 29.97, then a sequence extension for MP@ML (profile 4, level 8)
        let mut b = vec![
            0, 0, 1, 0xb3, 0x2d, 0x01, 0xe0, 0x24, 0x00, 0x13, 0x88, 0x00,
        ];
        b.extend_from_slice(&[0, 0, 1, 0xb5, 0x14, 0x8a, 0x00, 0x01, 0x00, 0x00]);
        b.extend_from_slice(&[0, 0, 1, 0xb8, 0, 0, 0, 0]);
        let s = mpegvideo::parse_sequence(&b).unwrap();
        let t = mpeg2_video_type(&s, &b, 7);
        assert_eq!(t.sub, SUBTYPE_MPEG2_VIDEO);
        let f = &t.format;
        let u32_at = |o: usize| u32::from_le_bytes(f[o..o + 4].try_into().unwrap());
        assert_eq!((u32_at(76), u32_at(80)), (720, 480));
        assert_eq!(u32_at(112), 7);
        assert_eq!(u32_at(116), 22);
        assert_eq!((u32_at(120), u32_at(124)), (2, 2));
        assert_eq!(&f[132..], &b[..22]);
    }
}
