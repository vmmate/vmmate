//! The Opus decoder on AudioToolbox with real libopus packets: the Opus tracks of the codecs
//! lane's WebM clips (tests/data/make-codec-clips.sh: FFmpeg's sine source through libopus,
//! 20 ms stereo, 60 ms mono, and tiny-vp9.webm's 16 kb/s mono track). Every packet decodes to
//! its TOC duration (the first one 120 samples short: AudioToolbox's decoder delay), the tone
//! is where the source put it, and hostile packets are refused or decoded, never a crash.
#![cfg(target_os = "macos")]

use vmmate_media::at::{AtOpus, Sample};
use vmmate_media::mkv;
use vmmate_media::mp4::Codec;
use vmmate_media::opus::{self, Head};

const STEREO: &[u8] = include_bytes!("data/tiny-opus.webm");
const MONO60: &[u8] = include_bytes!("data/tiny-opus60.webm");
const VP9: &[u8] = include_bytes!("data/tiny-vp9.webm");

/// The Opus track's OpusHead and packets.
fn opus_track(f: &[u8]) -> (Vec<u8>, Vec<Vec<u8>>) {
    let mut src = f;
    let m = mkv::parse(&mut src).expect("webm");
    let t = m
        .tracks
        .iter()
        .find(|t| matches!(&t.codec, Codec::Audio { wfx } if wfx[..2] == [0x4f, 0x70]))
        .expect("an Opus track");
    let Codec::Audio { wfx } = &t.codec else {
        unreachable!()
    };
    let packets = t
        .samples
        .iter()
        .map(|s| f[s.offset as usize..s.offset as usize + s.size as usize].to_vec())
        .collect();
    (wfx[18..].to_vec(), packets)
}

fn decode_all(head: &Head, packets: &[Vec<u8>], channels: u32) -> Vec<f32> {
    let mut d = AtOpus::new(head, channels, Sample::F32).expect("AudioToolbox Opus decoder");
    let mut buf = vec![0u8; d.max_output()];
    let mut out = vec![];
    for (i, p) in packets.iter().enumerate() {
        let want = opus::packet_samples(p).expect("libopus packet") as usize;
        let n = d.decode(p, &mut buf).expect("decode");
        let frames = n / (4 * channels as usize);
        // the decoder delay: the first packet comes out 120 samples short
        let expect = if i == 0 { want - 120 } else { want };
        assert_eq!(frames, expect, "packet {i}");
        out.extend(
            buf[..n]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c)),
        );
    }
    out
}

/// The power at `freq` Hz in one channel (Goertzel), over `x`'s middle.
fn power(x: &[f32], channels: usize, ch: usize, freq: f64) -> f64 {
    let s: Vec<f64> = x
        .iter()
        .skip(ch)
        .step_by(channels)
        .map(|&v| v as f64)
        .collect();
    let s = &s[s.len() / 4..s.len() * 3 / 4];
    let w = 2.0 * std::f64::consts::PI * freq / 48000.0;
    let (mut a, mut b) = (0f64, 0f64);
    for &v in s {
        let c = v + 2.0 * w.cos() * a - b;
        b = a;
        a = c;
    }
    (a * a + b * b - 2.0 * w.cos() * a * b) / (s.len() as f64).powi(2)
}

#[test]
fn stereo_20ms() {
    let (h, packets) = opus_track(STEREO);
    let head = Head::parse(&h).expect("OpusHead");
    assert_eq!(head.channels, 2);
    let pcm = decode_all(&head, &packets, 2);
    assert!(pcm.len() / 2 >= 47000, "about a second: {}", pcm.len() / 2);
    // left 440 Hz, right 660 Hz (amerge of two sine sources)
    let (l440, l660) = (power(&pcm, 2, 0, 440.0), power(&pcm, 2, 0, 660.0));
    let (r440, r660) = (power(&pcm, 2, 1, 440.0), power(&pcm, 2, 1, 660.0));
    assert!(l440 > 100.0 * l660, "left: {l440} vs {l660}");
    assert!(r660 > 100.0 * r440, "right: {r660} vs {r440}");
}

#[test]
fn mono_60ms_and_upmix() {
    let (h, packets) = opus_track(MONO60);
    let head = Head::parse(&h).expect("OpusHead");
    assert_eq!(head.channels, 1);
    assert!(
        packets
            .iter()
            .all(|p| opus::packet_samples(p) == Some(2880))
    );
    let pcm = decode_all(&head, &packets, 1);
    assert!(power(&pcm, 1, 0, 440.0) > 100.0 * power(&pcm, 1, 0, 1000.0));
    // a mono stream decoded to stereo (the MFT's 2-channel output type)
    let st = decode_all(&head, &packets, 2);
    assert!(power(&st, 2, 1, 440.0) > 100.0 * power(&st, 2, 1, 1000.0));
}

#[test]
fn webm_vp9_clip_audio() {
    let (h, packets) = opus_track(VP9);
    let head = Head::parse(&h).expect("OpusHead");
    let pcm = decode_all(&head, &packets, head.channels as u32);
    let c = head.channels as usize;
    assert!(power(&pcm, c, 0, 440.0) > 100.0 * power(&pcm, c, 0, 1000.0));
}

#[test]
fn int16_output() {
    let (h, packets) = opus_track(STEREO);
    let head = Head::parse(&h).unwrap();
    let mut d = AtOpus::new(&head, 2, Sample::I16).unwrap();
    let mut buf = vec![0u8; d.max_output()];
    let n = d.decode(&packets[1], &mut buf).unwrap();
    assert_eq!(n, 960 * 2 * 2 - 120 * 4, "first packet: 840 frames");
    let n = d.decode(&packets[2], &mut buf).unwrap();
    assert_eq!(n, 960 * 2 * 2);
    // the 120 samples are held back only after creation: a reset (seek) decodes in full
    d.reset();
    let n = d.decode(&packets[3], &mut buf).unwrap();
    assert_eq!(n, 960 * 2 * 2);
}

#[test]
fn hostile_packets_never_crash() {
    let (h, packets) = opus_track(STEREO);
    let head = Head::parse(&h).unwrap();
    let mut d = AtOpus::new(&head, 2, Sample::F32).unwrap();
    let mut buf = vec![0u8; d.max_output()];
    // an output too short for the packet's duration is refused, not overrun
    assert!(d.decode(&packets[0], &mut buf[..100]).is_err());
    // malformed TOCs are refused before the decoder
    assert!(d.decode(&[], &mut buf).is_err());
    assert!(
        d.decode(&[0xff], &mut buf).is_err(),
        "code 3 without a count"
    );
    assert!(
        d.decode(&[0xfb, 0x31], &mut buf).is_err(),
        "49 frames: past 120 ms"
    );
    assert!(
        d.decode(&vec![0xfc; opus::MAX_PACKET_BYTES + 1], &mut buf)
            .is_err()
    );
    // mutated real packets: decoded or refused, the output never longer than the TOC says
    let mut seed = 7u32;
    for round in 0..4000 {
        let mut p = packets[round % packets.len()].clone();
        for _ in 0..(1 + round % 5) {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = (seed >> 8) as usize % p.len();
            p[at] = (seed >> 16) as u8;
        }
        if round % 9 == 0 {
            p.truncate(1 + (seed as usize >> 4) % p.len());
        }
        if let Ok(n) = d.decode(&p, &mut buf) {
            let max = opus::packet_samples(&p).unwrap() as usize * 8;
            assert!(n <= max, "round {round}: {n} > {max}");
        }
        if round % 500 == 0 {
            d.reset();
        }
    }
    // and it still decodes a good packet afterwards
    d.reset();
    assert!(d.decode(&packets[5], &mut buf).unwrap() > 0);
}
