// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsmix/LICENSE)
//! The effects window (src/fx.rs): fixed cases and seeded random inputs through the
//! fuzz body (tests/fuzz_bodies/fx.rs), on every target the crate's tests run on.

mod fx {
    include!("fuzz_bodies/fx.rs");
}

#[expect(
    clippy::too_many_arguments,
    reason = "one test input's header fields, in order"
)]
fn input(
    kind: u8,
    ch: u8,
    block_pad: u8,
    frames: u16,
    out_ch: u8,
    flags: u8,
    step: u8,
    win: u16,
    calls: &[(u16, u8, u8, u8, u8)],
) -> Vec<u8> {
    let mut d = vec![kind, ch, block_pad];
    d.push(0);
    d.extend_from_slice(&frames.to_le_bytes());
    d.push(out_ch);
    d.push(flags);
    d.push(7);
    d.push(step);
    d.push(0x40);
    d.extend_from_slice(&win.to_le_bytes());
    d.extend_from_slice(&[0x33, 0x21, 0]);
    for &(n, op, a, b, c) in calls {
        d.extend_from_slice(&n.to_le_bytes());
        d.extend_from_slice(&[op, a, b, c]);
    }
    d
}

/// 8-bit mono at 22 kHz into 48 kHz stereo (Wine's test DMO's format), looping across many wraps
/// of a short buffer, with a frequency change in the middle.
#[test]
fn u8_mono_upsampled_loops_and_changes_frequency() {
    let calls = [
        (480, 0, 0, 0, 0),
        (480, 0, 0, 0, 0),
        (1440, 1, 0, 0xc0, 0),
        (480, 0, 0, 0, 0),
        (7, 0, 0, 0, 0),
    ];
    fx::run(&input(0, 0, 0, 300, 1, 1, 0, 0, &calls));
}

/// 16-bit stereo at the device rate (the same-rate path), a tiny window (many chunks per call).
#[test]
fn s16_stereo_same_rate_in_chunks() {
    let calls = [(480, 0, 0, 0, 0), (2999, 0, 0, 0, 0), (1, 0, 0, 0, 0)];
    fx::run(&input(1, 1, 0, 1000, 1, 1, 1, 1, &calls));
}

/// A one-shot buffer runs out mid-call: no frame past its end reaches the effect, it ends on the
/// same frame as without effects, and a new position starts a new stream.
#[test]
fn one_shot_ends_then_restarts_at_a_position() {
    let calls = [
        (400, 0, 0, 0, 0),
        (900, 0, 0, 0, 0),
        (300, 2, 1, 3, 0),
        (300, 0, 0, 0, 0),
    ];
    fx::run(&input(1, 0, 2, 777, 2, 0, 2, 200, &calls));
}

/// Down-sampling at the largest step, float and 24-bit, eight channels, loop flag toggled.
#[test]
fn large_steps_float_and_loop_toggle() {
    for kind in [2u8, 4, 5] {
        let calls = [
            (300, 1, 0xbf, 0, 0),
            (300, 3, 0, 0, 0),
            (300, 3, 0, 0, 0),
            (100, 0, 0, 0, 0),
        ];
        fx::run(&input(kind, 7, 3, 3999, 7, 1, 0x80 | 40, 0, &calls));
    }
}

/// Loops shorter than the lookahead (the window wraps the buffer several times), at step 64.
#[test]
fn loops_shorter_than_the_lookahead() {
    for frames in [1u16, 2, 5, 15] {
        let calls = [(100, 0, 0, 0, 0), (37, 1, 0xc0, 0, 0), (50, 0, 0, 0, 0)];
        fx::run(&input(1, 1, 0, frames - 1, 1, 1, 3, 0, &calls));
    }
}

/// The kernel's resampler with the smallest steps (found by the fx body on i686): its chunk bound
/// is a u64 quotient that does not fit a 32-bit usize; truncated it gave a 0-frame chunk and an
/// underflow (debug) or an out-of-bounds scratch read (release, a panic=abort crash).
#[test]
fn kernel_tiny_steps_on_32_bit_targets() {
    use vmmate_dsmix::*;
    let mem = [0x40u8; 64 * 2];
    for step in [1u64, 0xffff, 1 << 16, 1 << 20] {
        let mut v = Voice {
            buf_frames: 64,
            block: 2,
            kind: KIND_S16,
            in_ch: 1,
            flags: FLAG_LOOP,
            frame: 3,
            // with step 1, (room - 1) / 1 + 1 = 4080 << 32 truncates to 0
            frac: 1,
            step_int: 0,
            step_frac: 0,
            ended: 0,
            gains: [0.5; MAX_CH * MAX_CH],
        };
        v.set_step(step);
        let mut out = vec![0f32; 2 * 2000];
        // SAFETY: mem holds 64 frames of 2 bytes; the voice is valid.
        unsafe { mix_voice(mem.as_ptr(), &mut v, &mut out, 2) };
        assert_eq!(v.frame, 3 + ((1 + 2000 * step) >> 32) as u32);
    }
}

/// A step past MAX_STEP_INT (dsound does not clamp it) with the smallest window: no
/// endless chunk loop, the position runs on as the kernel's, and later steps mix normally again.
#[test]
fn steps_past_the_kernel_bound_do_not_hang() {
    let calls = [
        (480, 1, 0xff, 0, 0),
        (480, 0, 0, 0, 0),
        (480, 1, 0x82, 0, 0),
        (480, 0, 0, 0, 0),
    ];
    fx::run(&input(1, 7, 0x80 | 7, 3000, 1, 1, 0xff, 0, &calls));
    fx::run(&input(1, 0, 0, 3000, 1, 1, 0xff, 0, &calls));
}

/// Seeded random inputs (the fuzz target's shape), so every test target runs a few thousand.
#[test]
fn seeded_inputs() {
    let mut s: u64 = 0x2545_f491_4f6c_dd1d;
    for _ in 0..400 {
        let len = 16 + (s % 72) as usize;
        let mut d = Vec::with_capacity(len);
        for _ in 0..len {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            d.push((s >> 24) as u8);
        }
        // keep most buffers and calls small so the run stays quick
        d[4] &= 0x3f;
        d[5] = 0;
        for k in (17..len).step_by(6) {
            d[k] &= 1;
        }
        fx::run(&d);
    }
}
