//! Matroska/WebM and fragmented/HEVC MP4 demultiplexing on the codecs lane's generated clips
//! (tests/data/make-codec-clips.sh, FFmpeg's synthetic sources): the tracks, codecs and sample
//! counts FFmpeg's own demuxer reports (`ffprobe -count_packets`), key frames, increasing
//! presentation order, and samples read in full. Platform-independent (no decoding).

use vmmate_media::mkv;
use vmmate_media::mp4::{self, Codec, Demuxer, Movie};

const VP9: &[u8] = include_bytes!("data/tiny-vp9.webm");
const VP8: &[u8] = include_bytes!("data/tiny-vp8.webm");
const AV1: &[u8] = include_bytes!("data/tiny-av1.mkv");
const H264_MKV: &[u8] = include_bytes!("data/tiny-h264.mkv");
const HEVC_MKV: &[u8] = include_bytes!("data/tiny-hevc.mkv");
const HEVC_MP4: &[u8] = include_bytes!("data/tiny-hevc.mp4");
const FRAG: &[u8] = include_bytes!("data/tiny-frag.mp4");

fn open(f: &[u8]) -> Movie {
    let mut src = f;
    if mkv::is_matroska(&mut src) {
        mkv::parse(&mut src).expect("mkv")
    } else {
        mp4::parse(&mut src).expect("mp4")
    }
}

fn fourcc(c: &Codec) -> String {
    match c {
        Codec::Video { format, .. } => String::from_utf8_lossy(&format.to_le_bytes()).into(),
        Codec::H264 { .. } => "H264".into(),
        Codec::Hevc { .. } => "HEVC".into(),
        Codec::Aac { .. } => "AAC".into(),
        Codec::Audio { wfx } => format!("wav{:04x}", u16::from_le_bytes([wfx[0], wfx[1]])),
        Codec::Mp4v { .. } => "M4S2".into(),
    }
}

/// (codec, samples) per track, and every sample read back.
fn summary(f: &[u8]) -> Vec<(String, usize)> {
    let m = open(f);
    let out: Vec<(String, usize)> = m
        .tracks
        .iter()
        .map(|t| (fourcc(&t.codec), t.samples.len()))
        .collect();
    let mut d = Demuxer::new(m);
    let mut src = f;
    let mut n = 0;
    let mut first_video_sync = None;
    while let Some(s) = d.read(&mut src).expect("read") {
        assert!(!s.data.is_empty());
        if s.track == 0 && first_video_sync.is_none() {
            first_video_sync = Some(s.sync);
        }
        n += 1;
    }
    assert_eq!(n, out.iter().map(|t| t.1).sum::<usize>());
    assert_eq!(
        first_video_sync,
        Some(true),
        "the first video sample is a key frame"
    );
    out
}

#[test]
fn webm_vp9_opus() {
    assert_eq!(
        summary(VP9),
        vec![
            ("VP90".into(), 10),
            (format!("wav{:04x}", mkv::WAVE_FORMAT_OPUS), 51)
        ]
    );
    let m = open(VP9);
    assert_eq!(m.mime, "video/webm");
    let v = &m.tracks[0];
    // 10 fps: presentation times 0, 100 ms, ... in 100 ns units
    let times: Vec<i64> = v.samples.iter().map(|s| v.hns(s.dts)).collect();
    assert_eq!(times[..3], [0, 1_000_000, 2_000_000]);
    // key frames every 5 (-g 5)
    let keys: Vec<usize> = (0..10).filter(|&i| v.samples[i].sync).collect();
    assert_eq!(keys, vec![0, 5]);
    assert!(
        (9_000_000..=11_000_000).contains(&m.duration),
        "{}",
        m.duration
    );
    let Codec::Video { width, height, .. } = v.codec else {
        panic!()
    };
    assert_eq!((width, height), (320, 240));
}

#[test]
fn webm_vp8() {
    assert_eq!(summary(VP8), vec![("VP80".into(), 10)]);
}

#[test]
fn matroska_av1_hevc_h264() {
    assert_eq!(summary(AV1), vec![("AV01".into(), 10)]);
    let m = open(AV1);
    assert_eq!(m.mime, "video/x-matroska");
    // av1C (4 bytes + the sequence header OBU) as user data
    let Codec::Video { extra, .. } = &m.tracks[0].codec else {
        panic!()
    };
    assert!(extra.len() > 4 && extra[0] == 0x81, "{extra:02x?}");
    assert_eq!(summary(HEVC_MKV), vec![("HEVC".into(), 10)]);
    assert_eq!(
        summary(H264_MKV),
        vec![("H264".into(), 10), ("AAC".into(), 48)]
    );
}

/// HEVC samples come out as Annex B with VPS, SPS and PPS ahead of each key frame.
#[test]
fn hevc_annexb() {
    for f in [HEVC_MP4, HEVC_MKV] {
        let m = open(f);
        let Codec::Hevc { params, .. } = &m.tracks[0].codec else {
            panic!()
        };
        let types: Vec<u8> = params.iter().map(|p| (p[0] >> 1) & 0x3f).collect();
        assert_eq!(types, vec![32, 33, 34]);
        let mut d = Demuxer::new(m);
        let mut src = f;
        let s = d.read(&mut src).unwrap().unwrap();
        assert!(s.sync);
        assert_eq!(&s.data[..4], &[0, 0, 0, 1]);
        assert_eq!((s.data[4] >> 1) & 0x3f, 32, "VPS first");
        let s2 = d.read(&mut src).unwrap().unwrap();
        assert!(!s2.sync);
        assert_ne!(
            (s2.data[4] >> 1) & 0x3f,
            32,
            "no parameter sets on other frames"
        );
    }
    assert_eq!(summary(HEVC_MP4), vec![("HEVC".into(), 10)]);
}

/// A fragmented MP4 (empty moov, moof + mdat per key frame): every fragment's samples,
/// timestamps continuing across fragments, sync from the sample flags.
#[test]
fn fragmented_mp4() {
    assert_eq!(summary(FRAG), vec![("H264".into(), 10), ("AAC".into(), 48)]);
    let m = open(FRAG);
    let v = &m.tracks[0];
    let mut pts: Vec<i64> = v
        .samples
        .iter()
        .map(|s| v.hns(s.dts + s.cts_offset as i64 - v.shift))
        .collect();
    pts.sort_unstable();
    assert_eq!(pts.len(), 10);
    // FFmpeg reports 0, 121.387 ms, then 100 ms steps for this clip (its first frame is longer)
    assert_eq!(pts[1], 1_213_867);
    for w in pts[1..].windows(2) {
        assert_eq!(w[1] - w[0], 1_000_000, "{pts:?}");
    }
    assert!(v.samples[0].sync && v.samples[5].sync && !v.samples[1].sync);
    assert!(m.duration >= 9_000_000, "{}", m.duration);
    // seeking lands on the key frame at or before the time
    let mut d = Demuxer::new(m);
    d.seek(7_000_000);
    let mut src = FRAG;
    loop {
        let s = d.read(&mut src).unwrap().unwrap();
        if s.track == 0 {
            assert!(s.sync);
            break;
        }
    }
}

/// Mutated clips: errors or shorter tables, never a panic or an allocation the file cannot
/// back (the platform-independent half of tests/parser_fuzz.rs for these containers).
#[test]
fn mutations_never_panic() {
    let mut seed = 0x5eed_u32;
    for f in [VP9, AV1, HEVC_MKV, H264_MKV, FRAG, HEVC_MP4] {
        for round in 0..400 {
            let mut v = f.to_vec();
            for _ in 0..(1 + round % 8) {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let at = (seed >> 4) as usize % v.len();
                v[at] = (seed >> 16) as u8;
            }
            let mut src: &[u8] = &v;
            let parsed = if mkv::is_matroska(&mut src) {
                mkv::parse(&mut src)
            } else {
                mp4::parse(&mut src)
            };
            if let Ok(m) = parsed {
                let mut d = Demuxer::new(m);
                for _ in 0..200 {
                    match d.read(&mut src) {
                        Ok(Some(_)) => {}
                        _ => break,
                    }
                }
            }
        }
    }
}
