//! The native MPEG-1 video decoder (VideoToolbox) gives pictures in display order with the time
//! each access unit came with, and survives malformed access units.
#![cfg(target_os = "macos")]

use vmmate_media::mpegvideo::AuSplitter;
use vmmate_media::vtmpegdec::MpegDecoder;

const CLIP: &[u8] = include_bytes!("data/tiny.m1v");

fn decode(data: &[u8]) -> Vec<(Option<i64>, u32, u32)> {
    let mut sp = AuSplitter::new();
    let mut dec = MpegDecoder::new(false);
    let mut out = vec![];
    let mut aus = sp.push(data, None);
    aus.extend(sp.finish());
    for (t, au) in (0i64..).zip(aus) {
        dec.push(&au.data, Some((t, 400_000)));
        while let Some(p) = dec.pop() {
            out.push((p.time.map(|t| t.0), p.width, p.height));
        }
    }
    dec.drain();
    while let Some(p) = dec.pop() {
        out.push((p.time.map(|t| t.0), p.width, p.height));
    }
    out
}

#[test]
fn display_order_and_times() {
    vmmate_gpulock::gpu_test_guard!();
    // coded I(0) P(1) B(2) P(3): display I, B, P, P
    let got = decode(CLIP);
    assert_eq!(
        got,
        vec![
            (Some(0), 32, 24),
            (Some(2), 32, 24),
            (Some(1), 32, 24),
            (Some(3), 32, 24)
        ]
    );
}

#[test]
fn malformed_units_never_crash() {
    vmmate_gpulock::gpu_test_guard!();
    let mut seed = 9u32;
    for round in 0..60 {
        let mut v = CLIP.to_vec();
        for _ in 0..(1 + round % 5) {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let at = 12 + (seed >> 8) as usize % (v.len() - 12);
            v[at] = (seed >> 16) as u8;
        }
        let _ = decode(&v);
    }
}
