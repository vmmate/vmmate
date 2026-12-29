//! The decoding parser's file side (`CLSID_decodebin_parser`, `com::dsdecode`): MP4 (plain and
//! fragmented), Matroska/WebM and (behind the gaps switch) AVI files as DirectShow streams whose
//! packets the filter decodes before delivery. Wine's quartz renders such files only through winegstreamer's decodebin
//! filter (one filter that demultiplexes and decodes, MEDIATYPE_Stream in, uncompressed video and
//! PCM out), which vmmate engines do not have (no GStreamer).
//!
//! Which streams the filter keeps: H.264, HEVC, VP9 and AV1 video, AAC, mono/stereo Opus and
//! Vorbis audio (decoded; the decoded types are set by the COM side, which knows what this Mac can
//! decode), and other audio a WAVEFORMATEX describes (MP3 in MP4: delivered as stored, for the
//! ACM wrapper). Under VMMATE_MEDIA_GAPS=1 also VP8 (the built-in decoder), AVI files' WMV1/2
//! and MPEG-4 Part 2 video and MP4 files' MPEG-4 Part 2 video (the FFmpeg subset's decoders;
//! the AVI splitter leaves those AVI files to this filter). Anything else (surround Opus) gets no
//! pin. The file
//! is untrusted: the containers' own parsers bound it (`crate::mp4`, `crate::mkv`), at most
//! [`super::MAX_PACKETS`] packets are listed and each lies inside the file.

use super::{Error, MAX_PACKET, MAX_PACKETS, Packet, Parsed, Stream, audio_type};
use crate::mp4::{self, Codec, Movie, Source};

/// MP4 top-level box types a file starts with (ISO/IEC 14496-12 §4.2, §8.16: `styp` for a
/// fragment file).
const MP4_FIRST: [&[u8; 4]; 8] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"styp", b"moof",
];

/// Whether `src` starts like an MP4 file: a box of a top-level type whose size fits the file.
fn looks_mp4(src: &mut dyn Source) -> bool {
    let mut h = [0u8; 8];
    if src.size() < 8 || !src.read_at(0, &mut h) {
        return false;
    }
    let size = u32::from_be_bytes([h[0], h[1], h[2], h[3]]) as u64;
    // 0: to the end of the file; 1: a 64-bit size follows
    (size == 0 || size == 1 || (8..=src.size()).contains(&size))
        && MP4_FIRST.iter().any(|t| **t == h[4..8])
}

/// What a track becomes: decoded video, decoded audio, audio as stored, or nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Video,
    Audio,
    Stored,
}

fn role(c: &Codec) -> Option<Role> {
    match c {
        Codec::H264 { .. } | Codec::Hevc { .. } => Some(Role::Video),
        Codec::Video { format, .. }
            if *format == u32::from_le_bytes(*b"VP90")
                || *format == u32::from_le_bytes(*b"AV01")
                || (*format == u32::from_le_bytes(*b"VP80") && crate::gaps())
                || ((is_wmv(*format) || is_mpeg4(*format)) && crate::gaps()) =>
        {
            Some(Role::Video)
        }
        Codec::Mp4v { .. } if crate::gaps() => Some(Role::Video),
        Codec::Aac { .. } => Some(Role::Audio),
        Codec::Audio { wfx } if is_opus(wfx) => {
            // decoded when the header is one the decoder takes (mono or stereo)
            (wfx.len() > 18 && crate::opus::Head::parse(&wfx[18..]).is_some())
                .then_some(Role::Audio)
        }
        // the headers were checked by the demultiplexer (mkv: crate::vorbis::stream_layout)
        Codec::Audio { wfx } if is_tag(wfx, crate::mkv::WAVE_FORMAT_VORBIS) && wfx.len() > 18 => {
            Some(Role::Audio)
        }
        Codec::Audio { wfx } if wfx.len() >= 18 => Some(Role::Stored),
        _ => None,
    }
}

/// WMV1 and WMV2 FOURCCs, the FFmpeg subset's WMV video decoders.
pub fn is_wmv(format: u32) -> bool {
    [b"WMV1", b"WMV2"]
        .iter()
        .any(|t| format == u32::from_le_bytes(**t))
}

/// MPEG-4 Part 2 (Simple and Advanced Simple Profile) FOURCCs in any letter case: Xvid, DivX 4/5,
/// FFmpeg's, and the ones Microsoft's MPEG-4 Part 2 decoder lists (MP4V, M4S2, MP4S). DIV3/DIV4
/// and MP42/MP43 are Microsoft MPEG-4 v2/v3, other codecs.
pub fn is_mpeg4(format: u32) -> bool {
    let up = format.to_le_bytes().map(|b| b.to_ascii_uppercase());
    [
        b"XVID", b"DIVX", b"DX50", b"FMP4", b"MP4V", b"M4S2", b"MP4S",
    ]
    .iter()
    .any(|t| up == **t)
}

fn is_opus(wfx: &[u8]) -> bool {
    is_tag(wfx, crate::mkv::WAVE_FORMAT_OPUS)
}

fn is_tag(wfx: &[u8], tag: u16) -> bool {
    wfx.len() >= 2 && u16::from_le_bytes([wfx[0], wfx[1]]) == tag
}

/// Parses an MP4 or Matroska/WebM file into the streams the decoding parser offers. Not one of
/// those containers, or none of its tracks usable: `Error::Invalid`, so the graph builder tries
/// the next filter.
pub fn decodebin(src: &mut dyn Source) -> Result<Parsed, Error> {
    let movie = if crate::mkv::is_matroska(src) {
        crate::mkv::parse(src)?
    } else if looks_mp4(src) {
        mp4::parse(src)?
    } else if crate::gaps() && crate::avi::is_avi(src) {
        // WMV1/WMV2 and MPEG-4 Part 2 in AVI (the AVI splitter leaves those files to this filter
        // under the switch)
        crate::avi::parse(src)?
    } else {
        return Err(Error::Invalid("not MP4 or Matroska"));
    };
    streams(&movie, src.size())
}

fn streams(movie: &Movie, file_len: u64) -> Result<Parsed, Error> {
    let mut streams = vec![];
    let mut total = 0usize;
    for t in &movie.tracks {
        let Some(r) = role(&t.codec) else { continue };
        let mut packets = Vec::with_capacity(t.samples.len().min(MAX_PACKETS));
        let mut max_size = 0u32;
        for s in &t.samples {
            if s.size == 0
                || s.size > MAX_PACKET
                || s.offset
                    .checked_add(s.size as u64)
                    .is_none_or(|e| e > file_len)
            {
                continue;
            }
            if total >= MAX_PACKETS {
                return Err(Error::Invalid("too many packets"));
            }
            total += 1;
            let start = t.hns(
                s.dts
                    .saturating_add(s.cts_offset as i64)
                    .saturating_sub(t.shift),
            );
            packets.push(Packet {
                offset: s.offset,
                size: s.size,
                start,
                stop: start.saturating_add(t.hns(s.duration as i64)),
                sync: s.sync || t.all_clean,
                timed: true,
            });
            max_size = max_size.max(s.size);
        }
        if packets.is_empty() {
            continue;
        }
        let name = format!("Stream {:02}", streams.len());
        let (types, decode) = match (r, &t.codec) {
            (Role::Stored, Codec::Audio { wfx }) => (vec![audio_type(wfx)], None),
            // the decoded types come from the COM side (what this Mac decodes, at what size)
            _ => (vec![], Some(t.codec.clone())),
        };
        streams.push(Stream {
            name: name.clone(),
            label: name,
            types,
            packets,
            max_size,
            video: r == Role::Video,
            decode,
            language: t.language.clone(),
        });
    }
    if streams.is_empty() {
        return Err(Error::Invalid("no stream the decoding parser handles"));
    }
    Ok(Parsed {
        streams,
        duration: movie.duration.max(0),
    })
}

/// The 100 ns frame duration of a video stream: the median packet duration, 25 fps without one.
pub fn frame_duration(s: &Stream) -> i64 {
    let mut d: Vec<i64> = s
        .packets
        .iter()
        .take(256)
        .map(|p| p.stop - p.start)
        .filter(|&d| d > 0)
        .collect();
    d.sort_unstable();
    d.get(d.len() / 2).copied().unwrap_or(400_000)
}

/// Picture times for a decoder fed decode-order times (AVI and other VfW-style streams carry no
/// presentation times, so a stream with B-frames would show times going back): the k-th picture
/// out takes the k-th smallest time pushed. An empty packet (a dropped-frame placeholder) gives
/// no picture and adds no time. A packet the decoder takes but shows nothing for (an MPEG-4
/// N-VOP, a skipped frame, a picture the glue refuses) leaves its time behind; `next`
/// discards it against the picture's own packet time, so one such packet never shifts the
/// pictures after it. At most `MAX` times wait, the oldest dropped first.
#[derive(Debug)]
pub struct Reorder {
    times: std::collections::BinaryHeap<std::cmp::Reverse<i64>>,
    frame: i64,
}

impl Reorder {
    const MAX: usize = 32;

    /// `frame`: the stream's frame duration (100 ns).
    pub fn new(frame: i64) -> Reorder {
        Reorder {
            times: Default::default(),
            frame: frame.max(1),
        }
    }

    pub fn push(&mut self, len: usize, time: i64) {
        if len == 0 {
            return;
        }
        if self.times.len() == Self::MAX {
            self.times.pop();
        }
        self.times.push(std::cmp::Reverse(time));
    }

    /// The next picture's time (left in place until `take`). `own`: the time of the packet the
    /// picture came from, as the decoder returns it; `reorder`: the decoder delays pictures for
    /// B-frames. Without B-frames a picture shows at its own packet's time, so every older time
    /// is stale; with them a B picture's packet comes one frame after its presentation time
    /// (anchors come earlier), so only times more than a frame older are (half a frame of slack
    /// for rounded AVI times).
    pub fn next(&mut self, own: Option<i64>, reorder: bool) -> Option<i64> {
        if let Some(own) = own {
            let slack = if reorder { self.frame } else { 0 } + self.frame / 2;
            let floor = own.saturating_sub(slack);
            while self.times.peek().is_some_and(|t| t.0 < floor) {
                self.times.pop();
            }
        }
        self.times.peek().map(|t| t.0)
    }

    /// The next picture was delivered or dropped.
    pub fn take(&mut self) {
        self.times.pop();
    }
}

/// A packet's bytes as the native decoder takes them: H.264 and HEVC from length-prefixed NAL
/// units to Annex B with the parameter sets ahead of a sync sample; everything else as stored.
pub fn decoder_input(codec: &Codec, raw: Vec<u8>, sync: bool) -> Result<Vec<u8>, Error> {
    Ok(match codec {
        Codec::H264 {
            sps,
            pps,
            nal_length,
            ..
        } => {
            let lists = [sps, pps];
            mp4::annexb(&raw, *nal_length, sync.then_some(&lists[..]))?
        }
        Codec::Hevc {
            params, nal_length, ..
        } => {
            let lists = [params];
            mp4::annexb(&raw, *nal_length, sync.then_some(&lists[..]))?
        }
        _ => raw,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(f: &[u8]) -> Result<Parsed, Error> {
        let mut src = f;
        decodebin(&mut src)
    }

    #[test]
    fn reorder_gives_presentation_order() {
        /// Pushes (packet size, time), then takes one time per picture (own packet time).
        fn run(reorder: bool, pushed: &[(usize, i64)], pictures: &[i64]) -> Vec<i64> {
            let mut r = Reorder::new(10);
            for &(len, t) in pushed {
                r.push(len, t);
            }
            pictures
                .iter()
                .map(|&own| {
                    let t = r.next(Some(own), reorder).unwrap();
                    r.take();
                    t
                })
                .collect()
        }
        // I0 P3 B1 B2 in decode order (AVI slots 0..30), one empty placeholder chunk
        let seen = run(
            true,
            &[(9, 0), (9, 10), (0, 20), (9, 20), (9, 30)],
            &[0, 20, 30, 10],
        );
        assert_eq!(seen, [0, 10, 20, 30]);
        // ASP with an N-VOP (an Xvid frame drop, 7 bytes, no picture) after B2: decode order
        // I0@0 P3@10 B1@20 B2@30 N@40 P6@50 B4@60 B5@70; the pictures after it keep their slots
        let seen = run(
            true,
            &[
                (9, 0),
                (9, 10),
                (9, 20),
                (9, 30),
                (7, 40),
                (9, 50),
                (9, 60),
                (9, 70),
            ],
            &[0, 20, 30, 10, 60, 70, 50],
        );
        assert_eq!(seen, [0, 10, 20, 30, 50, 60, 70]);
        // Simple Profile with two N-VOPs: every picture keeps its own time
        let seen = run(
            false,
            &[(9, 0), (9, 10), (7, 20), (9, 30), (7, 40), (9, 50)],
            &[0, 10, 30, 50],
        );
        assert_eq!(seen, [0, 10, 30, 50]);
        // without the decoder's times (older glue) the order alone is kept; at most MAX wait
        let mut r = Reorder::new(10);
        for t in 0..40 {
            r.push(1, t);
        }
        assert_eq!(r.next(None, false), Some(8));
    }

    #[test]
    fn wmv_fourccs() {
        for t in [b"WMV1", b"WMV2"] {
            assert!(is_wmv(u32::from_le_bytes(*t)), "{t:?}");
        }
        for t in [b"WMV3", b"WVC1", b"WMVA", b"WMVP", b"WVP2", b"VC1S"] {
            assert!(!is_wmv(u32::from_le_bytes(*t)), "{t:?}");
        }
    }

    #[test]
    fn mpeg4_fourccs() {
        for t in [
            b"XVID", b"xvid", b"DivX", b"DX50", b"FMP4", b"mp4v", b"M4S2", b"MP4S",
        ] {
            assert!(is_mpeg4(u32::from_le_bytes(*t)), "{t:?}");
        }
        for t in [b"DIV3", b"MP42", b"MP43", b"WMV3", b"H264", b"XVI\0"] {
            assert!(!is_mpeg4(u32::from_le_bytes(*t)), "{t:?}");
        }
    }

    #[test]
    fn webm_vp9_with_opus() {
        let p = parse(include_bytes!("../../tests/data/tiny-vp9.webm")).unwrap();
        assert_eq!(p.streams.len(), 2);
        let v = p.streams.iter().find(|s| s.video).unwrap();
        assert!(
            matches!(&v.decode, Some(Codec::Video { format, .. }) if *format == u32::from_le_bytes(*b"VP90"))
        );
        assert!(v.packets[0].sync && v.types.is_empty());
        let a = p.streams.iter().find(|s| !s.video).unwrap();
        assert!(matches!(&a.decode, Some(Codec::Audio { wfx }) if is_opus(wfx)));
        assert_eq!(p.streams[0].name, "Stream 00");
        assert!(p.duration > 0);
        assert!(frame_duration(v) > 0);
    }

    #[test]
    fn h264_hevc_av1_and_fragments() {
        for (f, n) in [
            (
                &include_bytes!("../../tests/data/tiny-h264.mkv")[..],
                "h264.mkv",
            ),
            (
                &include_bytes!("../../tests/data/tiny-hevc.mkv")[..],
                "hevc.mkv",
            ),
            (
                &include_bytes!("../../tests/data/tiny-hevc.mp4")[..],
                "hevc.mp4",
            ),
            (
                &include_bytes!("../../tests/data/tiny-frag.mp4")[..],
                "frag.mp4",
            ),
            (
                &include_bytes!("../../tests/data/tiny-av1.mkv")[..],
                "av1.mkv",
            ),
        ] {
            let p = parse(f).unwrap_or_else(|e| panic!("{n}: {e:?}"));
            let v = p
                .streams
                .iter()
                .find(|s| s.video)
                .unwrap_or_else(|| panic!("{n}"));
            assert!(v.decode.is_some(), "{n}");
            for pk in &v.packets {
                assert!(pk.offset + pk.size as u64 <= f.len() as u64, "{n}");
            }
            // the first packet is a key frame and decodes to Annex B (H.264/HEVC)
            let first = v.packets[0];
            assert!(first.sync, "{n}");
            let raw = f[first.offset as usize..][..first.size as usize].to_vec();
            let data = decoder_input(v.decode.as_ref().unwrap(), raw.clone(), true).unwrap();
            match v.decode.as_ref().unwrap() {
                Codec::H264 { .. } | Codec::Hevc { .. } => {
                    assert!(data.starts_with(&[0, 0, 0, 1]), "{n}: Annex B")
                }
                _ => assert_eq!(data, raw, "{n}"),
            }
        }
    }

    /// VP8 (no Apple decoder) gets no pin with the gap codecs off (`VMMATE_MEDIA_GAPS=0`; on, the
    /// built-in decoder takes it: tests/gaps_on.rs): a file with nothing usable is refused, so
    /// the graph builder moves on; so are files that are not MP4 or Matroska.
    #[test]
    fn refuses_what_it_cannot_play() {
        let vp8 = parse(include_bytes!("../../tests/data/tiny-vp8.webm"));
        // the clip may carry an Opus track: then only that one is offered
        if let Ok(p) = &vp8
            && !crate::gaps()
        {
            assert!(p.streams.iter().all(|s| !s.video));
        }
        assert!(parse(include_bytes!("../../tests/data/tiny.mpg")).is_err());
        assert!(parse(include_bytes!("../../tests/data/tiny.mp3")).is_err());
        assert!(parse(b"RIFF\x10\0\0\0AVI LIST").is_err());
        assert!(parse(&[]).is_err());
        // a box type MP4 files start with, but a size past the end
        assert!(parse(b"\x7f\0\0\0ftypisom").is_err());
    }

    /// VP8 + Vorbis (old WebM): the Vorbis track is decoded; VP8 gets a pin only with the gap
    /// codecs on (the default; `VMMATE_MEDIA_GAPS=0` none).
    #[test]
    fn webm_vorbis_is_decoded() {
        let p = parse(include_bytes!("../../tests/data/tiny-vp8-vorbis.webm")).unwrap();
        assert_eq!(
            p.streams.iter().filter(|s| s.video).count(),
            usize::from(crate::gaps())
        );
        let audio: Vec<_> = p.streams.iter().filter(|s| !s.video).collect();
        assert_eq!(audio.len(), 1);
        let a = audio[0];
        assert!(!a.video);
        assert!(
            matches!(&a.decode, Some(Codec::Audio { wfx }) if is_tag(wfx, crate::mkv::WAVE_FORMAT_VORBIS))
        );
        // Vorbis has no priming shift: the first packet starts at 0
        assert_eq!(a.packets[0].start, 0);
    }

    /// Opus is shifted by its codec delay: the first packet starts before 0 (the decoders drop
    /// what plays before 0); two language tracks keep their languages.
    #[test]
    fn opus_priming_and_languages() {
        let p = parse(include_bytes!("../../tests/data/tiny-vp9-2audio.webm")).unwrap();
        let audio: Vec<&Stream> = p.streams.iter().filter(|s| !s.video).collect();
        assert_eq!(audio.len(), 2);
        assert_eq!(audio[0].language, "eng");
        assert_eq!(audio[1].language, "deu");
        for a in &audio {
            // libopus' 312-sample pre-skip: 6.5 ms
            assert_eq!(a.packets[0].start, -65_000, "{:?}", a.packets[0]);
        }
        let v = p.streams.iter().find(|s| s.video).unwrap();
        assert_eq!(v.packets[0].start, 0);
    }

    /// Hostile variations of a real file: parsed or refused, never a panic, packets in bounds.
    #[test]
    fn mutated_files_stay_bounded() {
        let base = include_bytes!("../../tests/data/tiny-hevc.mp4").to_vec();
        let mkv = include_bytes!("../../tests/data/tiny-vp9.webm").to_vec();
        let mut seed = 99u32;
        for round in 0..600 {
            let mut f = if round % 2 == 0 {
                base.clone()
            } else {
                mkv.clone()
            };
            for _ in 0..(1 + round % 7) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (seed >> 8) as usize % f.len();
                f[at] = (seed >> 16) as u8;
            }
            if round % 11 == 0 {
                f.truncate((seed as usize >> 3) % f.len());
            }
            if let Ok(p) = parse(&f) {
                for s in &p.streams {
                    for pk in &s.packets {
                        assert!(pk.offset + pk.size as u64 <= f.len() as u64);
                    }
                }
            }
        }
    }
}
