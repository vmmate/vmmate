// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsmix/LICENSE)
//! Buffer effects on the buffer's own format (docs/designs/dsound-fx.md).
//!
//! A voice with effects mixes from a [`Window`]: a copy of its source frames, in the buffer's own
//! format, starting at the voice's position. Each chunk of output consumes `c` source frames; the
//! same-rate path reads exactly those, the resampler at most `c + TAPS`. The window is filled to
//! that many frames from the buffer (wrapping a looping buffer, silence past a one-shot buffer's
//! end), the frames new to the window go through the effects once, and [`mix_voice`] mixes from the
//! window as a one-shot buffer. The consumed frames then leave the window and any lookahead stays,
//! already processed, so every source frame reaches the effects exactly once and in order while the
//! position runs on. Nothing allocates here.

use crate::{FLAG_LOOP, KIND_U8, MAX_STEP_INT, TAPS, Voice, advance, mix_voice};

/// Fewest frames a window holds: one output frame at the largest step, plus the lookahead.
pub const MIN_FRAMES: usize = TAPS + MAX_STEP_INT as usize + 2;
/// Most bytes a window is sized to; [`MIN_FRAMES`] wins over it for a huge block align.
pub const MAX_BYTES: usize = 1 << 20;

/// A voice's processed source frames (see the module docs).
pub struct Window {
    /// the frames, 8-byte aligned (a DMO gets float or wider samples at whole-frame offsets)
    buf: Vec<u64>,
    block: usize,
    cap: usize,
    /// frames in `buf`
    have: usize,
    /// the buffer frame of `buf`'s first frame
    start: u32,
    looping: bool,
    valid: bool,
}

impl Window {
    /// A window for frames of `block` bytes, holding `frames` of them (raised to [`MIN_FRAMES`],
    /// lowered to what [`MAX_BYTES`] allows above that).
    #[must_use]
    pub fn new(block: u32, frames: usize) -> Window {
        Window::try_new(block, frames).expect("effects window")
    }

    /// As [`Window::new`], or None when the memory is not there (SetFX's DSERR_OUTOFMEMORY).
    #[must_use]
    pub fn try_new(block: u32, frames: usize) -> Option<Window> {
        let block = (block as usize).max(1);
        let cap = frames.min(MAX_BYTES / block).max(MIN_FRAMES);
        let words = (cap * block).div_ceil(8);
        let mut buf = Vec::new();
        buf.try_reserve_exact(words).ok()?;
        buf.resize(words, 0);
        Some(Window {
            buf,
            block,
            cap,
            have: 0,
            start: 0,
            looping: false,
            valid: false,
        })
    }

    /// Frames the window holds at most.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// Frames the window holds now: processed, not yet consumed (the lookahead).
    #[must_use]
    pub fn frames(&self) -> usize {
        self.have
    }

    /// Forgets the window's frames: the next mix starts from the voice's position.
    pub fn invalidate(&mut self) {
        self.valid = false;
        self.have = 0;
    }

    fn bytes(&mut self) -> &mut [u8] {
        let len = self.cap * self.block;
        // SAFETY: buf holds at least len bytes (new), any byte pattern is a valid u64.
        unsafe { std::slice::from_raw_parts_mut(self.buf.as_mut_ptr().cast::<u8>(), len) }
    }
}

/// Mixes one voice through its effects into `out` (`out.len() / out_ch` frames), advancing its
/// position as [`mix_voice`] would. `process` gets the source frames new to the window, in the
/// buffer's format, whole frames of `v.block` bytes, in stream order, and changes them in place.
/// A one-shot voice that ends forgets the window (its position restarts at 0).
///
/// # Safety
/// As [`mix_voice`]; `w` was made for `v.block`.
pub unsafe fn mix_voice_fx(
    mem: *const u8,
    v: &mut Voice,
    w: &mut Window,
    out: &mut [f32],
    out_ch: usize,
    process: &mut dyn FnMut(&mut [u8]),
) {
    v.ended = 0;
    let frames = out.len() / out_ch;
    if frames == 0 {
        return;
    }
    debug_assert_eq!(w.block, v.block as usize);
    let looping = v.flags & FLAG_LOOP != 0;
    if !w.valid || w.start != v.frame || w.looping != looping {
        w.have = 0;
        w.start = v.frame;
        w.looping = looping;
        w.valid = true;
    }
    let step = v.step();
    // the largest chunk n has (frac + n * step) >> 32 <= cap - TAPS
    let limit = ((w.cap - TAPS + 1) as u64) << 32;
    let mut done = 0;
    while done < frames {
        let frac = u64::from(v.frac);
        // in u64: on 32-bit targets a tiny step's quotient does not fit a usize
        let n = ((frames - done) as u64).min((limit - 1 - frac) / step) as usize;
        if n == 0 {
            // a step past MAX_STEP_INT (dsound does not clamp a voice's step) that this window
            // cannot hold one output frame of: the voice runs on unheard and unprocessed
            advance(v, frames - done);
            w.invalidate();
            return;
        }
        let used = ((frac + n as u64 * step) >> 32) as usize;
        // the kernel's same-rate path reads exactly the frames it consumes
        let need = if step == 1 << 32 && frac == 0 {
            used
        } else {
            used + TAPS
        };
        // SAFETY: the caller's contract covers the buffer; need <= cap.
        unsafe { fill(mem, v, w, need, process) };
        let mut t = *v;
        t.buf_frames = need as u32;
        t.frame = 0;
        t.flags &= !FLAG_LOOP;
        let (block, have) = (w.block, w.have);
        let win = w.bytes();
        // SAFETY: the window holds at least `need` frames of `block` bytes; t is v over them.
        unsafe {
            mix_voice(
                win.as_ptr(),
                &mut t,
                &mut out[done * out_ch..(done + n) * out_ch],
                out_ch,
            )
        };
        debug_assert!(t.frame as usize == used || (t.ended != 0 && used == need));
        advance(v, n);
        done += n;
        if v.ended != 0 {
            w.invalidate();
            return;
        }
        win.copy_within(used * block..have * block, 0);
        w.have = have - used;
        w.start = v.frame;
    }
}

/// Fills the window to `need` frames from the voice's buffer and runs the new real frames through
/// `process`.
///
/// # Safety
/// As [`mix_voice_fx`]; `need <= w.cap`.
unsafe fn fill(
    mem: *const u8,
    v: &Voice,
    w: &mut Window,
    need: usize,
    process: &mut dyn FnMut(&mut [u8]),
) {
    let from = w.have;
    if need <= from {
        return;
    }
    let (block, start, looping) = (w.block, w.start, w.looping);
    let buf = u64::from(v.buf_frames);
    let win = w.bytes();
    // the window's frame j is source frame start + j
    let mut j = from;
    let mut real = need;
    while j < need {
        let f = u64::from(start) + j as u64;
        let f = if f < buf {
            f
        } else if looping {
            f % buf
        } else {
            real = j;
            let silence = if v.kind == KIND_U8 { 0x80 } else { 0 };
            win[j * block..need * block].fill(silence);
            break;
        };
        let n = (need - j).min((buf - f) as usize);
        let dst = &mut win[j * block..(j + n) * block];
        // SAFETY: f + n <= buf_frames, and buf_frames * block fits in a u32 (Voice::valid); the
        // caller's contract covers the buffer. A raw copy: the app may write the buffer meanwhile.
        unsafe {
            std::ptr::copy_nonoverlapping(mem.add(f as usize * block), dst.as_mut_ptr(), dst.len())
        };
        j += n;
    }
    if real > from {
        process(&mut win[from * block..real * block]);
    }
    w.have = need;
}
