// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsmix/LICENSE)
// The fx fuzz entry point, shared by fuzz_targets/fx.rs (libFuzzer), tests/fx.rs (fixed cases and
// seeds) and tests/fuzz32.rs (the wine-hosted i686 driver), so all three run the same checks.
//
// A voice with effects: its geometry (kind, channels, block align, buffer frames,
// loop flag, gains), position and step, the window's size and a run of mix calls (output frames,
// step changes, position changes, loop-flag changes) come from the app. Checked on every call:
// 1. the output and the voice's state equal the plain kernel's over a copy of the buffer that
//    the same effect was applied to once (the window path is the kernel on processed frames);
// 2. the effect sees source frames in stream order with none twice and none skipped, from the
//    voice's position after each discontinuity: after a call that mixed, the frames it saw are the
//    consumed ones plus the window's lookahead (at most TAPS, none past a one-shot buffer's end).
// Input: 16 header bytes, then 6 bytes per call.
use vmmate_dsmix::fx::{Window, mix_voice_fx};
use vmmate_dsmix::*;

fn rd(d: &[u8], i: usize) -> u8 {
    d.get(i).copied().unwrap_or(0)
}

/// The test effect, stateless per frame: integers have every byte flipped by 0x5a, floats every
/// mixed sample negated (padding bytes past in_ch samples are flipped too).
fn effect(frame: &mut [u8], kind: u32, in_ch: usize) {
    let b = kind_bytes(kind) as usize;
    if kind == KIND_F32 || kind == KIND_F64 {
        for c in 0..in_ch {
            frame[c * b + b - 1] ^= 0x80;
        }
        for x in &mut frame[in_ch * b..] {
            *x ^= 0x5a;
        }
    } else {
        for x in frame.iter_mut() {
            *x ^= 0x5a;
        }
    }
}

pub fn run(d: &[u8]) {
    let kind = u32::from(rd(d, 0)) % 10;
    let in_ch = 1 + usize::from(rd(d, 1)) % MAX_CH;
    let bytes = kind_bytes(kind) as usize;
    let block = in_ch * bytes + usize::from(rd(d, 2) & 7) + if rd(d, 2) & 0x80 != 0 { usize::from(rd(d, 3)) * 16 } else { 0 };
    let buf_frames = 1 + usize::from(u16::from_le_bytes([rd(d, 4), rd(d, 5)])) % 4000;
    if buf_frames * block > 1 << 22 {
        return;
    }
    let out_ch = 1 + usize::from(rd(d, 6)) % MAX_CH;
    let mut flags = 0;
    if rd(d, 7) & 1 != 0 {
        flags |= FLAG_LOOP;
    }
    if rd(d, 7) & 2 != 0 {
        flags |= FLAG_SILENT;
    }
    // 0xff: a step past MAX_STEP_INT (dsound does not clamp a voice's step; the window then may
    // hold no output frame: the voice runs on unheard, positions as the kernel's)
    let step = |a: u8, b: u8, c: u8| -> u64 {
        if a == 0xff {
            return 127 << 32 | u64::from(b) << 24;
        }
        let int = if a & 0x80 != 0 { u64::from(a & 0x7f) } else { u64::from(a % 5) };
        ((int.min(u64::from(MAX_STEP_INT))) << 32 | (u64::from(b) << 24 | u64::from(c) << 16)).max(1)
    };
    let win_frames = usize::from(u16::from_le_bytes([rd(d, 11), rd(d, 12)]));
    // the buffer: integers as given, floats finite (values in [-1, 1])
    let mut mem = vec![0u8; buf_frames * block];
    let mut seed = u32::from(rd(d, 13)) | u32::from(rd(d, 14)) << 8 | 1;
    for f in 0..buf_frames {
        for k in 0..block {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            mem[f * block + k] = (seed >> 16) as u8;
        }
        for c in 0..in_ch {
            let p = f * block + c * bytes;
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let x = ((seed >> 8) & 0xffff) as f32 / 32768.0 - 1.0;
            if kind == KIND_F32 {
                mem[p..p + 4].copy_from_slice(&x.to_le_bytes());
            } else if kind == KIND_F64 {
                mem[p..p + 8].copy_from_slice(&f64::from(x).to_le_bytes());
            }
        }
    }
    let mut processed = mem.clone();
    for f in processed.chunks_exact_mut(block) {
        effect(f, kind, in_ch);
    }
    let mut v = Voice {
        buf_frames: buf_frames as u32,
        block: block as u32,
        kind,
        in_ch: in_ch as u32,
        flags,
        frame: (u32::from(u16::from_le_bytes([rd(d, 8), rd(d, 15)])) as usize % buf_frames) as u32,
        frac: u32::from(rd(d, 10)) << 24,
        step_int: 0,
        step_frac: 0,
        ended: 0,
        gains: [0.0; MAX_CH * MAX_CH],
    };
    v.set_step(step(rd(d, 9), rd(d, 10), rd(d, 13)));
    for o in 0..MAX_CH {
        for c in 0..MAX_CH {
            v.gains[o * MAX_CH + c] = ((o * 3 + c) % 5) as f32 * 0.25 - 0.5;
        }
    }
    assert!(v.valid() || v.step_int > MAX_STEP_INT);
    let mut r = v;
    let mut w = Window::new(block as u32, win_frames);
    assert!(w.capacity() >= fx::MIN_FRAMES);
    // the stream the effect should see: next buffer frame, frames since the last discontinuity
    let mut next = u64::from(v.frame);
    let mut seen: u64 = 0;
    let mut used: u64 = 0;
    let mut ended = false;
    let mut win_loop: Option<bool> = None;
    let calls = d.get(16..).unwrap_or(&[]);
    for c in calls.chunks(6).take(12) {
        let c = |i: usize| c.get(i).copied().unwrap_or(0);
        let frames = usize::from(u16::from_le_bytes([c(0), c(1)])) % 3000;
        match c(2) % 8 {
            1 => {
                let s = step(c(3), c(4), c(5));
                v.set_step(s);
                r.set_step(s);
            }
            2 => {
                let f = (usize::from(c(3)) * 31 + usize::from(c(4))) % buf_frames;
                v.frame = f as u32;
                v.frac = 0;
                r.frame = f as u32;
                r.frac = 0;
                w.invalidate();
                win_loop = None;
            }
            3 => {
                v.flags ^= FLAG_LOOP;
                r.flags ^= FLAG_LOOP;
            }
            _ => {}
        }
        let looping = v.flags & FLAG_LOOP != 0;
        // the window starts again when the loop flag differs from its last mix's (an empty call
        // does not mix), after an end and after a position change
        if frames > 0 && (ended || win_loop != Some(looping)) {
            next = u64::from(v.frame);
            seen = 0;
            used = 0;
            ended = false;
        }
        let mut out = vec![0f32; frames * out_ch];
        let mut want = vec![0f32; frames * out_ch];
        let before = (v.frame, v.frac);
        if v.step_int > MAX_STEP_INT {
            // SAFETY: as below (the kernel reads within the buffer at any step).
            unsafe { mix_voice_fx(mem.as_ptr(), &mut v, &mut w, &mut out, out_ch, &mut |_| {}) };
            // SAFETY: as below.
            unsafe { mix_voice(processed.as_ptr(), &mut r, &mut want, out_ch) };
            assert_eq!((v.frame, v.frac, v.ended), (r.frame, r.frac, r.ended), "position at a wild step");
            w.invalidate();
            win_loop = None;
            continue;
        }
        {
            let mut process = |s: &mut [u8]| {
                assert!(!s.is_empty() && s.len().is_multiple_of(block), "whole frames");
                for f in s.chunks_exact_mut(block) {
                    assert!(looping || next < buf_frames as u64, "a frame past a one-shot end");
                    let at = (next % buf_frames as u64) as usize * block;
                    assert_eq!(&*f, &mem[at..at + block], "source frame out of order or repeated");
                    effect(f, kind, in_ch);
                    next = if looping { (next + 1) % buf_frames as u64 } else { next + 1 };
                    seen += 1;
                }
            };
            // SAFETY: mem holds buf_frames * block bytes; v is valid; w was made for block.
            unsafe { mix_voice_fx(mem.as_ptr(), &mut v, &mut w, &mut out, out_ch, &mut process) };
        }
        // SAFETY: as above, over the processed copy.
        unsafe { mix_voice(processed.as_ptr(), &mut r, &mut want, out_ch) };
        assert_eq!((v.frame, v.frac, v.ended), (r.frame, r.frac, r.ended), "position");
        for (i, (a, b)) in out.iter().zip(&want).enumerate() {
            assert!(a == b, "sample {i}: {a} vs {b}");
        }
        if frames == 0 {
            continue;
        }
        win_loop = Some(looping);
        let t = u64::from(before.1) + frames as u64 * v.step();
        used += t >> 32;
        if v.ended != 0 {
            ended = true;
            continue;
        }
        let ahead = w.frames() as u64;
        assert!(ahead <= TAPS as u64, "lookahead {ahead}");
        if !looping {
            assert!(u64::from(v.frame) + ahead <= buf_frames as u64 + TAPS as u64);
        }
        assert_eq!(seen, used + ahead.min(if looping { u64::MAX } else { buf_frames as u64 - u64::from(v.frame) }), "frames through the effect: each consumed once, plus the lookahead");
    }
}
