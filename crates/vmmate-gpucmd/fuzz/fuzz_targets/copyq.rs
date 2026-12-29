#![no_main]
//! The frame copy queue model (copyq, FQ1) under arbitrary frame streams: GPU and app times,
//! presenter wake-ups up to ~65 ms, copy times, staged Presents, failed copies and failed frame
//! batches, Presents with an encode error and up to four swap chains (destroyed or resized now
//! and then) in any order. Both routes must keep every product invariant and publish the same
//! frames, except that the copy queue does not publish a frame whose batch failed (rule 6).

use libfuzzer_sys::fuzz_target;
use vmmate_gpucmd::copyq::sim::{self, Frame, Knobs};

fuzz_target!(|data: &[u8]| {
    // 7 bytes per frame
    let frames: Vec<Frame> = data
        .chunks_exact(7)
        .take(512)
        .map(|c| {
            let us = |b: u8, scale: u64| u64::from(b) * scale;
            Frame {
                encode: us(c[0], 100),
                gpu: us(c[1], 100),
                wake: us(c[2], 256) + u64::from(c[5] & 0x3f),
                copy: us(c[3], 4),
                staged: c[4] & 0x0f == 0,
                fail: c[4] & 0xf0 == 0xf0,
                frame_fail: c[5] & 0xc0 == 0xc0,
                chain: c[6] & 3,
                encode_error: c[6] & 0x1c == 0x1c,
                release: c[6] & 0xe0 == 0xe0,
            }
        })
        .collect();
    let off = sim::run(&Knobs::product(false), &frames);
    let on = sim::run(&Knobs::product(true), &frames);
    assert_eq!(off.check(&Knobs::product(false)), Ok(()));
    assert_eq!(on.check(&Knobs::product(true)), Ok(()));
    let want: Vec<u32> = off
        .published
        .iter()
        .copied()
        .filter(|&i| {
            let f = &frames[i as usize];
            f.staged || !f.frame_fail
        })
        .collect();
    assert_eq!(on.published, want);
    assert!(on.max_rings <= 4);
    if frames.iter().all(|f| !f.staged) {
        assert_eq!(on.render_gate_idle, 0);
    }
});
