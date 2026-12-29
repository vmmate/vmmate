// SPDX-License-Identifier: LGPL-2.1-or-later AND Zlib (see crates/vmmate-dsmix/LICENSE)
//! FAudio's mixing kernels for 32-bit XAudio2 (OPT-PLAT-RT item 7, docs/designs/faudio-native-i386.md).
//!
//! Wine's i386 xaudio2/xactengine DLLs link FAudio, whose audio thread converts, resamples, mixes
//! and amplifies every voice each quantum. The engine patch (lane patch 0004, renumbered at merge)
//! routes those kernels (i386 only, `VMMATE_FAUDIO_NATIVE=1`) to `vmmate_faudio_kernel(job)`, the export of crates/vmmate-faudio,
//! which VMMate's x86 emulator binds to this code built for arm64 (vmmate-xtajit ndll.rs,
//! `Kind::FaMix`). One [`FaJob32`] names one kernel call.
//!
//! Each kernel is FAudio's scalar reference (FAudio_internal_simd.c: the `_Scalar` converters,
//! resamplers, amplifier and mixers) in the same operation order without fused multiply-adds, so
//! its results equal the scalar path bit for bit; the build for arm64 vectorises the independent
//! lanes. A job is copied, checked, its ranges probed, its inputs copied into a [`FaStage`], the
//! kernel run there and the outputs written back last ([`run_fa_job32_in`]); a refused job changes
//! nothing and the caller runs FAudio's own function.
//!
//! Altered source: a Rust port of FAudio's scalar kernels by the VMMate contributors (2026), not the
//! original software. FAudio's notice, kept as its licence requires, follows.

// FAudio - XAudio Reimplementation for FNA
//
// Copyright (c) 2011-2024 Ethan Lee, Luigi Auriemma, and the MonoGame Team
//
// This software is provided 'as-is', without any express or implied warranty.
// In no event will the authors be held liable for any damages arising from
// the use of this software.
//
// Permission is granted to anyone to use this software for any purpose,
// including commercial applications, and to alter it and redistribute it
// freely, subject to the following restrictions:
//
// 1. The origin of this software must not be misrepresented; you must not
// claim that you wrote the original software. If you use this software in a
// product, an acknowledgment in the product documentation would be
// appreciated but is not required.
//
// 2. Altered source versions must be plainly marked as such, and must not be
// misrepresented as being the original software.
//
// 3. This notice may not be removed or altered from any source distribution.

use crate::{ADDR_END, JOB_INVALID, JOB_OK, Mem32};

/// `FaJob32::magic`: layout version 1 ("FAJ1").
pub const FA_JOB_MAGIC: u32 = 0x314A_4146;
/// ABI version of `vmmate_faudio_kernel` the glue checks (`vmmate_faudio_version`).
pub const FA_ABI_VERSION: u32 = 1;

/// `FAudio_INTERNAL_Convert_U8_To_F32`: `n` bytes at `src` to `n` floats at `dst`.
pub const FA_CONV_U8: u32 = 1;
/// `FAudio_INTERNAL_Convert_S16_To_F32`.
pub const FA_CONV_S16: u32 = 2;
/// `FAudio_INTERNAL_Convert_S32_To_F32`.
pub const FA_CONV_S32: u32 = 3;
/// `FAudio_INTERNAL_Resample{Mono,Stereo,Generic}`: `n` frames of `src_ch` channels from `src` to
/// `dst`; `aux` is the u64 offset (32.32 fixed point), advanced; `step_hi:step_lo` the step.
pub const FA_RESAMPLE: u32 = 4;
/// `FAudio_INTERNAL_Amplify`: `n` floats at `dst` times `volume` (f32 bits), in place.
pub const FA_AMPLIFY: u32 = 5;
/// `FAudio_INTERNAL_Mix_Generic_Scalar`: `n` frames, `src_ch` in, `dst_ch` out, `aux` the
/// `dst_ch x src_ch` coefficients; each product added to `dst` in turn.
pub const FA_MIX: u32 = 6;
/// The `FAudio_INTERNAL_Mix_{1,2}in_*_Scalar` family (`src_ch` 1 or 2): an output's products
/// summed, then added to `dst`.
pub const FA_MIX_SUM: u32 = 7;

/// Most samples or frames one job names.
pub const FA_MAX_N: u32 = 1 << 20;
/// Most channels (XAudio2's limit).
pub const FA_MAX_CH: u32 = 64;
/// Most bytes one job stages (inputs and outputs together).
pub const FA_MAX_BYTES: u64 = 16 << 20;
/// Largest resampling step (32.32): FAudio's highest frequency ratio is 1024 (2^42); with room.
pub const FA_MAX_STEP: u64 = 1 << 48;

const FIXED_FRACTION_MASK: u64 = (1 << 32) - 1;
const DIVBY128: f32 = 0.0078125;
#[allow(
    clippy::excessive_precision,
    reason = "FAudio's literal as written: the f32 it parses to is the reference"
)]
const DIVBY32768: f32 = 0.000_030_517_578_125;
#[allow(
    clippy::excessive_precision,
    reason = "FAudio's literal as written: the f32 it parses to is the reference"
)]
const DIVBY8388607: f32 = 0.000_000_119_209_303_761_637_66;

/// One kernel call from i386 FAudio (guest addresses; 32-bit fields only).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FaJob32 {
    pub magic: u32,
    pub op: u32,
    pub n: u32,
    pub src_ch: u32,
    pub dst_ch: u32,
    pub src: u32,
    pub dst: u32,
    pub aux: u32,
    pub step_lo: u32,
    pub step_hi: u32,
    pub volume: u32,
}

const JOB_BYTES: usize = std::mem::size_of::<FaJob32>();
const _: () = assert!(JOB_BYTES == 44);

/// u8 PCM to float (`Convert_U8_To_F32_Scalar`).
pub fn convert_u8(src: &[u8], dst: &mut [f32]) {
    for (d, &s) in dst.iter_mut().zip(src) {
        *d = f32::from(s) * DIVBY128 - 1.0;
    }
}

/// Little-endian s16 PCM to float (`Convert_S16_To_F32_Scalar`).
pub fn convert_s16(src: &[u8], dst: &mut [f32]) {
    for (d, s) in dst.iter_mut().zip(src.as_chunks::<2>().0) {
        *d = f32::from(i16::from_le_bytes(*s)) * DIVBY32768;
    }
}

/// Little-endian s32 PCM to float (`Convert_S32_To_F32_Scalar`: the top 24 bits).
pub fn convert_s32(src: &[u8], dst: &mut [f32]) {
    for (d, s) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
        *d = (i32::from_le_bytes(*s) >> 8) as f32 * DIVBY8388607;
    }
}

/// Scales every sample (`Amplify_Scalar`).
pub fn amplify(dst: &mut [f32], volume: f32) {
    for x in dst {
        *x *= volume;
    }
}

/// Source frames [`resample`] reads for `n` output frames: the last output's frame and the one after.
#[must_use]
pub fn resample_frames(offset: u64, step: u64, n: u32) -> u64 {
    if n == 0 {
        return 0;
    }
    let last = u128::from(offset & FIXED_FRACTION_MASK) + u128::from(n - 1) * u128::from(step);
    (last >> 32) as u64 + 2
}

/// Linear resampling (`ResampleMono_Scalar`, `ResampleStereo_Scalar` and `ResampleGeneric`
/// compute alike): `dst.len() / ch` frames, each channel lerped in double precision between a
/// source frame and the next at the offset's fraction. `src` holds at least [`resample_frames`]
/// frames and `step` is at most [`FA_MAX_STEP`]; `offset` advances by `step` per output frame.
pub fn resample(src: &[f32], dst: &mut [f32], offset: &mut u64, step: u64, ch: usize) {
    let mut cur = *offset & FIXED_FRACTION_MASK;
    let mut base = 0;
    let mut n = 0u64;
    for out in dst.chunks_exact_mut(ch) {
        let t = cur as f64 * (1.0 / 4_294_967_296.0);
        let (a, b) = (&src[base..base + ch], &src[base + ch..base + 2 * ch]);
        for ((o, &x0), &x1) in out.iter_mut().zip(a).zip(b) {
            *o = (f64::from(x0) + f64::from(x1 - x0) * t) as f32;
        }
        cur += step;
        base += (cur >> 32) as usize * ch;
        cur &= FIXED_FRACTION_MASK;
        n += 1;
    }
    *offset = offset.wrapping_add(step.wrapping_mul(n));
}

/// The generic mix (`Mix_Generic_Scalar`): every output adds each input's product in turn.
pub fn mix_generic(src: &[f32], dst: &mut [f32], coef: &[f32], sc: usize, dc: usize) {
    let coef = &coef[..sc * dc];
    for (s, d) in src.chunks_exact(sc).zip(dst.chunks_exact_mut(dc)) {
        for (o, row) in d.iter_mut().zip(coef.chunks_exact(sc)) {
            for (&x, &c) in s.iter().zip(row) {
                *o += x * c;
            }
        }
    }
}

/// The specialised mixes (`Mix_1in_*_Scalar`, `Mix_2in_*_Scalar`): an output's products summed,
/// then added.
pub fn mix_sum(src: &[f32], dst: &mut [f32], coef: &[f32], sc: usize, dc: usize) {
    match (sc, dc) {
        (1, 1) => mix_sum_k::<1, 1>(src, dst, coef),
        (1, 2) => mix_sum_k::<1, 2>(src, dst, coef),
        (1, 6) => mix_sum_k::<1, 6>(src, dst, coef),
        (1, 8) => mix_sum_k::<1, 8>(src, dst, coef),
        (2, 1) => mix_sum_k::<2, 1>(src, dst, coef),
        (2, 2) => mix_sum_k::<2, 2>(src, dst, coef),
        (2, 6) => mix_sum_k::<2, 6>(src, dst, coef),
        (2, 8) => mix_sum_k::<2, 8>(src, dst, coef),
        _ => {
            let coef = &coef[..sc * dc];
            for (s, d) in src.chunks_exact(sc).zip(dst.chunks_exact_mut(dc)) {
                for (o, row) in d.iter_mut().zip(coef.chunks_exact(sc)) {
                    let mut acc = s[0] * row[0];
                    for (&x, &c) in s[1..].iter().zip(&row[1..]) {
                        acc += x * c;
                    }
                    *o += acc;
                }
            }
        }
    }
}

/// [`mix_sum`] for FAudio's specialised shapes, unrolled by the compiler.
fn mix_sum_k<const SC: usize, const DC: usize>(src: &[f32], dst: &mut [f32], coef: &[f32]) {
    let coef = &coef[..SC * DC];
    for (s, d) in src
        .as_chunks::<SC>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<DC>().0)
    {
        for (co, o) in d.iter_mut().enumerate() {
            let mut acc = s[0] * coef[co * SC];
            if SC == 2 {
                acc += s[1] * coef[co * SC + 1];
            }
            *o += acc;
        }
    }
}

/// A guest range a job reads or writes: address and bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range(u32, u64);

impl Range {
    fn overlaps(self, o: Range) -> bool {
        self.1 != 0
            && o.1 != 0
            && u64::from(self.0) < u64::from(o.0) + o.1
            && u64::from(o.0) < u64::from(self.0) + self.1
    }
    /// Empty, or non-null and ending at or below [`ADDR_END`] (no wrap).
    fn in_space(self) -> bool {
        self.1 == 0
            || (self.0 != 0
                && u64::from(self.0)
                    .checked_add(self.1)
                    .is_some_and(|e| e <= ADDR_END))
    }
}

/// The ranges a checked job reads and writes. `dst` is written (and read first when `dst_in`);
/// `aux` is read (and written back when `aux_out`: the resampler's offset).
#[derive(Clone, Copy, Debug)]
struct Plan {
    src: Range,
    aux: Range,
    dst: Range,
    dst_in: bool,
    aux_out: bool,
}

fn step(j: &FaJob32) -> u64 {
    u64::from(j.step_hi) << 32 | u64::from(j.step_lo)
}

/// Checks a copied job (`offset`: a resampling job's offset, read already) and returns the ranges
/// it names, or None: the job is refused.
fn plan(j: &FaJob32, offset: u64) -> Option<Plan> {
    if j.magic != FA_JOB_MAGIC || j.n > FA_MAX_N {
        return None;
    }
    let n = u64::from(j.n);
    let ch_ok = |c: u32| (1..=FA_MAX_CH).contains(&c);
    let none = Range(0, 0);
    let p = match j.op {
        FA_CONV_U8 | FA_CONV_S16 | FA_CONV_S32 => {
            let w = match j.op {
                FA_CONV_U8 => 1,
                FA_CONV_S16 => 2,
                _ => 4,
            };
            Plan {
                src: Range(j.src, n * w),
                aux: none,
                dst: Range(j.dst, n * 4),
                dst_in: false,
                aux_out: false,
            }
        }
        FA_AMPLIFY => Plan {
            src: none,
            aux: none,
            dst: Range(j.dst, n * 4),
            dst_in: true,
            aux_out: false,
        },
        FA_RESAMPLE => {
            if !ch_ok(j.src_ch) || step(j) > FA_MAX_STEP {
                return None;
            }
            let ch = u64::from(j.src_ch);
            Plan {
                src: Range(j.src, resample_frames(offset, step(j), j.n) * ch * 4),
                aux: Range(j.aux, 8),
                dst: Range(j.dst, n * ch * 4),
                dst_in: false,
                aux_out: true,
            }
        }
        FA_MIX | FA_MIX_SUM => {
            if !ch_ok(j.src_ch) || !ch_ok(j.dst_ch) || (j.op == FA_MIX_SUM && j.src_ch > 2) {
                return None;
            }
            let (sc, dc) = (u64::from(j.src_ch), u64::from(j.dst_ch));
            Plan {
                src: Range(j.src, n * sc * 4),
                aux: Range(j.aux, sc * dc * 4),
                dst: Range(j.dst, n * dc * 4),
                dst_in: true,
                aux_out: false,
            }
        }
        _ => return None,
    };
    let staged = p.src.1 + p.aux.1 + p.dst.1 * if p.dst_in { 2 } else { 1 };
    let ok = staged <= FA_MAX_BYTES
        && [p.src, p.aux, p.dst].iter().all(|r| r.in_space())
        && !p.dst.overlaps(p.src)
        && !p.dst.overlaps(p.aux)
        && !(p.aux_out && p.aux.overlaps(p.src));
    ok.then_some(p)
}

/// Scratch space of [`run_fa_job32_in`], reused between calls (its capacity grows to the largest
/// job seen, then nothing is allocated).
#[derive(Default)]
pub struct FaStage {
    raw: Vec<u8>,
    src: Vec<f32>,
    aux: Vec<f32>,
    dst: Vec<f32>,
}

/// Copies `count` floats at `addr` into `v` (any bit pattern is an f32).
fn read_f32<M: Mem32>(m: &M, addr: u32, count: usize, v: &mut Vec<f32>) -> bool {
    v.clear();
    v.resize(count, 0.0);
    // SAFETY: the Vec's own initialised floats viewed as bytes; any byte values are an f32.
    let b = unsafe { std::slice::from_raw_parts_mut(v.as_mut_ptr().cast::<u8>(), count * 4) };
    count == 0 || m.read(addr, b)
}

/// Runs the i386 FAudio kernel job at guest address `job`, reaching its memory through `m`.
/// Returns [`JOB_OK`], or [`JOB_INVALID`] with nothing changed.
///
/// The job is copied once and checked (fields; every range inside the 32-bit space; written ranges
/// apart from the ranges read and from the job; at most [`FA_MAX_BYTES`] staged); every range is
/// probed (`usable`, written ones for writing); the inputs are copied into `stage` and the kernel
/// runs there; the outputs are written to the guest last. A host fault while reading (the guest
/// freed a buffer under the mixer) leaves the guest's memory as it was, so a runner that then
/// re-runs the call in guest code (vmmate-xtajit's fault landing pad runs the x86 body) neither
/// applies it twice nor skips it. Only a fault in the final copy can leave it partly written.
///
/// # Safety
/// `m` answers truthfully, and the ranges it accepts stay mapped for the call.
pub unsafe fn run_fa_job32_in<M: Mem32>(m: &M, job: u32, stage: &mut FaStage) -> u32 {
    let jr = Range(job, JOB_BYTES as u64);
    if job == 0 || !jr.in_space() || !m.usable(job, JOB_BYTES as u32, false) {
        return JOB_INVALID;
    }
    let mut b = [0u8; JOB_BYTES];
    if !m.read(job, &mut b) {
        return JOB_INVALID;
    }
    // SAFETY: FaJob32 is plain 32-bit fields; any bytes are a value.
    let j = unsafe { std::ptr::read_unaligned(b.as_ptr().cast::<FaJob32>()) };
    // a resampling job's offset first: the source range depends on it
    let mut offset = 0u64;
    if j.op == FA_RESAMPLE && j.n != 0 {
        let ar = Range(j.aux, 8);
        let mut ob = [0u8; 8];
        if !ar.in_space() || ar.overlaps(jr) || !m.usable(j.aux, 8, true) || !m.read(j.aux, &mut ob)
        {
            return JOB_INVALID;
        }
        offset = u64::from_le_bytes(ob);
    }
    let Some(p) = plan(&j, offset) else {
        return JOB_INVALID;
    };
    if p.dst.overlaps(jr) {
        return JOB_INVALID;
    }
    if j.n == 0 {
        return JOB_OK;
    }
    let probe = |r: Range, write: bool| r.1 == 0 || m.usable(r.0, r.1 as u32, write);
    if !probe(p.src, false) || !probe(p.dst, true) || !probe(p.aux, p.aux_out) {
        return JOB_INVALID;
    }
    let FaStage { raw, src, aux, dst } = stage;
    let n = j.n as usize;
    let (sc, dc) = (j.src_ch as usize, j.dst_ch as usize);
    let ok = match j.op {
        FA_CONV_U8 | FA_CONV_S16 | FA_CONV_S32 => {
            raw.clear();
            raw.resize(p.src.1 as usize, 0);
            m.read(j.src, raw) && {
                dst.clear();
                dst.resize(n, 0.0);
                match j.op {
                    FA_CONV_U8 => convert_u8(raw, dst),
                    FA_CONV_S16 => convert_s16(raw, dst),
                    _ => convert_s32(raw, dst),
                }
                true
            }
        }
        FA_AMPLIFY => {
            read_f32(m, j.dst, n, dst) && {
                amplify(dst, f32::from_bits(j.volume));
                true
            }
        }
        FA_RESAMPLE => {
            read_f32(m, j.src, p.src.1 as usize / 4, src) && {
                dst.clear();
                dst.resize(n * sc, 0.0);
                resample(src, dst, &mut offset, step(&j), sc);
                true
            }
        }
        _ => {
            read_f32(m, j.src, n * sc, src)
                && read_f32(m, j.aux, sc * dc, aux)
                && read_f32(m, j.dst, n * dc, dst)
                && {
                    if j.op == FA_MIX {
                        mix_generic(src, dst, aux, sc, dc);
                    } else {
                        mix_sum(src, dst, aux, sc, dc);
                    }
                    true
                }
        }
    };
    if !ok {
        return JOB_INVALID;
    }
    // SAFETY: dst was probed writable for dst.len() floats (p.dst), apart from every range read
    // and from the job; the stage is the source, apart from guest memory.
    unsafe {
        std::ptr::copy_nonoverlapping(dst.as_ptr().cast::<u8>(), m.host(j.dst), dst.len() * 4)
    };
    if p.aux_out {
        // SAFETY: aux was probed writable for 8 bytes, apart from dst and the job.
        unsafe { std::ptr::write_unaligned(m.host(j.aux).cast::<u64>(), offset.to_le()) };
    }
    JOB_OK
}

/// Runs an i386 FAudio job in the calling 32-bit process ([`run_fa_job32_in`] over
/// [`crate::OwnMem`], with this thread's stage).
///
/// # Safety
/// The job and everything it names is the process's memory.
#[cfg(target_pointer_width = "32")]
pub unsafe fn run_fa_job32(job: *mut FaJob32) -> u32 {
    thread_local! {
        static STAGE: std::cell::RefCell<FaStage> = std::cell::RefCell::new(FaStage::default());
    }
    STAGE.with(|s| {
        // SAFETY: the caller's contract.
        unsafe { run_fa_job32_in(&crate::OwnMem, job as usize as u32, &mut s.borrow_mut()) }
    })
}

#[cfg(test)]
#[allow(
    clippy::needless_range_loop,
    reason = "the scalar reference is FAudio's C loops, ported literally"
)]
mod tests {
    use super::*;
    use std::cell::{Cell, UnsafeCell};

    // ---- FAudio's scalar reference, ported literally (pointer walks kept as indexes) ----

    fn ref_u8(src: &[u8], dst: &mut [f32]) {
        for i in 0..src.len() {
            dst[i] = (src[i] as f32 * DIVBY128) - 1.0;
        }
    }
    fn ref_s16(src: &[i16], dst: &mut [f32]) {
        for i in 0..src.len() {
            dst[i] = src[i] as f32 * DIVBY32768;
        }
    }
    fn ref_s32(src: &[i32], dst: &mut [f32]) {
        for i in 0..src.len() {
            dst[i] = (src[i] >> 8) as f32 * DIVBY8388607;
        }
    }
    /// ResampleGeneric (Mono and Stereo are its 1- and 2-channel unrollings).
    fn ref_resample(d: &[f32], out: &mut [f32], offset: &mut u64, step: u64, n: u64, ch: usize) {
        let mut cur = *offset & FIXED_FRACTION_MASK;
        let (mut dc, mut rc) = (0usize, 0usize);
        for _ in 0..n {
            for j in 0..ch {
                let fixed_to_double = (cur >> 32) as f64
                    + ((cur & FIXED_FRACTION_MASK) as f64 * (1.0 / (1u64 << 32) as f64));
                out[rc] = (d[dc + j] as f64 + (d[dc + j + ch] - d[dc + j]) as f64 * fixed_to_double)
                    as f32;
                rc += 1;
            }
            *offset = offset.wrapping_add(step);
            cur += step;
            dc += (cur >> 32) as usize * ch;
            cur &= FIXED_FRACTION_MASK;
        }
    }
    fn ref_mix_generic(n: usize, sc: usize, dc: usize, src: &[f32], dst: &mut [f32], c: &[f32]) {
        for i in 0..n {
            for co in 0..dc {
                for ci in 0..sc {
                    dst[i * dc + co] += src[i * sc + ci] * c[co * sc + ci];
                }
            }
        }
    }
    /// Mix_1in_*_Scalar / Mix_2in_*_Scalar as written (one line per output).
    fn ref_mix_special(n: usize, sc: usize, dc: usize, src: &[f32], dst: &mut [f32], c: &[f32]) {
        for i in 0..n {
            let (s, d) = (&src[i * sc..], &mut dst[i * dc..]);
            for co in 0..dc {
                if sc == 1 {
                    d[co] += s[0] * c[co];
                } else {
                    d[co] += (s[0] * c[co * 2]) + (s[1] * c[co * 2 + 1]);
                }
            }
        }
    }

    // ---- inputs ----

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        /// audio-like floats, with now and then a large, tiny or subnormal value
        fn sample(&mut self) -> f32 {
            match self.below(16) {
                0 => f32::from_bits(self.next() as u32 & 0x007f_ffff),
                1 => (self.next() as i32) as f32,
                _ => (self.next() as i32) as f32 / 2_147_483_648.0,
            }
        }
        fn samples(&mut self, n: usize) -> Vec<f32> {
            (0..n).map(|_| self.sample()).collect()
        }
    }

    fn same(a: &[f32], b: &[f32]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
    }

    #[test]
    fn converters_match_reference() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        for _ in 0..200 {
            let n = r.below(1500) as usize;
            let b: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
            let (mut a, mut e) = (vec![0.0; n], vec![0.0; n]);
            convert_u8(&b, &mut a);
            ref_u8(&b, &mut e);
            assert!(same(&a, &e));
            let s: Vec<i16> = (0..n).map(|_| r.next() as i16).collect();
            let sb: Vec<u8> = s.iter().flat_map(|v| v.to_le_bytes()).collect();
            convert_s16(&sb, &mut a);
            ref_s16(&s, &mut e);
            assert!(same(&a, &e));
            let s: Vec<i32> = (0..n).map(|_| r.next() as i32).collect();
            let sb: Vec<u8> = s.iter().flat_map(|v| v.to_le_bytes()).collect();
            convert_s32(&sb, &mut a);
            ref_s32(&s, &mut e);
            assert!(same(&a, &e));
        }
        let (mut a, mut e) = (vec![0.0; 4], vec![0.0; 4]);
        let ext = [i32::MIN, -1, 0, i32::MAX];
        convert_s32(
            &ext.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>(),
            &mut a,
        );
        ref_s32(&ext, &mut e);
        assert!(same(&a, &e));
    }

    #[test]
    fn amplify_matches_reference() {
        let mut r = Rng(7);
        for _ in 0..100 {
            let n = r.below(2000) as usize;
            let v = r.samples(n);
            let vol = r.sample();
            let mut a = v.clone();
            amplify(&mut a, vol);
            let e: Vec<f32> = v.iter().map(|x| x * vol).collect();
            assert!(same(&a, &e));
        }
    }

    #[test]
    fn resample_matches_reference() {
        let mut r = Rng(0x1234_5678);
        for _ in 0..300 {
            let ch = [1, 2, 2, 1, 6, 8, 3][r.below(7) as usize];
            let n = r.below(1200) as u32;
            // down- and up-sampling, exact ratios and odd ones (FAudio: ratio up to 1024)
            let step = match r.below(4) {
                0 => 1u64 << 32,
                1 => r.below(1 << 32) + 1,
                2 => r.below(8 << 32) + 1,
                _ => r.below(1024 << 32) + 1,
            };
            let offset = r.next();
            let frames = resample_frames(offset, step, n) as usize;
            let src = r.samples(frames * ch);
            let (mut a, mut e) = (vec![0.0; n as usize * ch], vec![0.0; n as usize * ch]);
            let (mut oa, mut oe) = (offset, offset);
            resample(&src, &mut a, &mut oa, step, ch);
            ref_resample(&src, &mut e, &mut oe, step, u64::from(n), ch);
            assert!(same(&a, &e), "ch {ch} n {n} step {step:#x}");
            assert_eq!(oa, oe);
        }
    }

    #[test]
    fn mixes_match_reference() {
        let mut r = Rng(42);
        for _ in 0..400 {
            let generic = r.below(2) == 0;
            let sc = if generic {
                r.below(8) as usize + 1
            } else {
                r.below(2) as usize + 1
            };
            let dc = [1, 2, 6, 8, 4, 3][r.below(6) as usize];
            let n = r.below(1000) as usize;
            let (src, c, d) = (r.samples(n * sc), r.samples(sc * dc), r.samples(n * dc));
            let (mut a, mut e) = (d.clone(), d.clone());
            if generic {
                mix_generic(&src, &mut a, &c, sc, dc);
                ref_mix_generic(n, sc, dc, &src, &mut e, &c);
            } else {
                mix_sum(&src, &mut a, &c, sc, dc);
                ref_mix_special(n, sc, dc, &src, &mut e, &c);
            }
            assert!(same(&a, &e), "generic {generic} {sc}x{dc} n {n}");
        }
    }

    // ---- the job path ----

    const BASE: u32 = 0x0001_0000;
    const SIZE: usize = 1 << 22;

    /// Guest memory at BASE; `hole` is unmapped (never usable), `fail` makes every copy fail.
    struct Arena {
        mem: UnsafeCell<Vec<u8>>,
        hole: Cell<Option<(u32, u32)>>,
        fail: Cell<bool>,
        ro: Cell<Option<(u32, u32)>>,
    }

    impl Arena {
        fn new() -> Self {
            Arena {
                mem: UnsafeCell::new(vec![0xA5; SIZE]),
                hole: Cell::new(None),
                fail: Cell::new(false),
                ro: Cell::new(None),
            }
        }
        #[allow(
            clippy::mut_from_ref,
            reason = "test arena: guest memory the kernel writes through host(); single-threaded"
        )]
        fn bytes(&self) -> &mut Vec<u8> {
            // SAFETY: single-threaded tests; no reference outlives the statement using it.
            unsafe { &mut *self.mem.get() }
        }
        fn put(&self, at: u32, b: &[u8]) {
            let o = (at - BASE) as usize;
            self.bytes()[o..o + b.len()].copy_from_slice(b);
        }
        fn put_f32(&self, at: u32, v: &[f32]) {
            self.put(
                at,
                &v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
            );
        }
        fn get_f32(&self, at: u32, n: usize) -> Vec<f32> {
            let o = (at - BASE) as usize;
            self.bytes()[o..o + n * 4]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect()
        }
        fn job(&self, at: u32, j: &FaJob32) {
            let w = [
                j.magic, j.op, j.n, j.src_ch, j.dst_ch, j.src, j.dst, j.aux, j.step_lo, j.step_hi,
                j.volume,
            ];
            self.put(
                at,
                &w.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<_>>(),
            );
        }
        fn snapshot(&self) -> Vec<u8> {
            self.bytes().clone()
        }
    }

    fn hits(r: Option<(u32, u32)>, addr: u32, len: u32) -> bool {
        r.is_some_and(|(a, l)| {
            u64::from(addr) < u64::from(a) + u64::from(l)
                && u64::from(a) < u64::from(addr) + u64::from(len)
        })
    }

    impl Mem32 for Arena {
        fn read(&self, addr: u32, dst: &mut [u8]) -> bool {
            if self.fail.get() {
                return false;
            }
            let o = (addr - BASE) as usize;
            dst.copy_from_slice(&self.bytes()[o..o + dst.len()]);
            true
        }
        fn usable(&self, addr: u32, len: u32, write: bool) -> bool {
            addr >= BASE
                && u64::from(addr) + u64::from(len) <= u64::from(BASE) + SIZE as u64
                && !hits(self.hole.get(), addr, len)
                && !(write && hits(self.ro.get(), addr, len))
        }
        fn host(&self, addr: u32) -> *mut u8 {
            // SAFETY: addr is inside the arena (asked only for ranges `usable` accepted).
            unsafe { self.bytes().as_mut_ptr().add((addr - BASE) as usize) }
        }
    }

    const JOB: u32 = BASE + 0x100;
    const SRC: u32 = BASE + 0x1000;
    const AUX: u32 = BASE + 0x20_0000;
    const DST: u32 = BASE + 0x28_0000;

    fn run(m: &Arena, st: &mut FaStage) -> u32 {
        // SAFETY: the arena answers truthfully and stays mapped.
        unsafe { run_fa_job32_in(m, JOB, st) }
    }

    fn mix_job(op: u32, n: u32, sc: u32, dc: u32) -> FaJob32 {
        FaJob32 {
            magic: FA_JOB_MAGIC,
            op,
            n,
            src_ch: sc,
            dst_ch: dc,
            src: SRC,
            dst: DST,
            aux: AUX,
            ..Default::default()
        }
    }

    #[test]
    fn jobs_match_reference() {
        let mut r = Rng(99);
        let mut st = FaStage::default();
        for round in 0..120 {
            let m = Arena::new();
            let n = r.below(1100) as u32 + 1;
            match round % 6 {
                0 => {
                    let b: Vec<u8> = (0..n * 2).map(|_| r.next() as u8).collect();
                    m.put(SRC, &b);
                    m.job(
                        JOB,
                        &FaJob32 {
                            magic: FA_JOB_MAGIC,
                            op: FA_CONV_S16,
                            n,
                            src: SRC,
                            dst: DST,
                            ..Default::default()
                        },
                    );
                    assert_eq!(run(&m, &mut st), JOB_OK);
                    let s: Vec<i16> = b
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| i16::from_le_bytes(*c))
                        .collect();
                    let mut e = vec![0.0; n as usize];
                    ref_s16(&s, &mut e);
                    assert!(same(&m.get_f32(DST, n as usize), &e));
                }
                1 => {
                    let b: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
                    m.put(SRC, &b);
                    m.job(
                        JOB,
                        &FaJob32 {
                            magic: FA_JOB_MAGIC,
                            op: FA_CONV_U8,
                            n,
                            src: SRC,
                            dst: DST,
                            ..Default::default()
                        },
                    );
                    assert_eq!(run(&m, &mut st), JOB_OK);
                    let mut e = vec![0.0; n as usize];
                    ref_u8(&b, &mut e);
                    assert!(same(&m.get_f32(DST, n as usize), &e));
                }
                2 => {
                    let v = r.samples(n as usize);
                    let vol = r.sample();
                    m.put_f32(DST, &v);
                    m.job(
                        JOB,
                        &FaJob32 {
                            magic: FA_JOB_MAGIC,
                            op: FA_AMPLIFY,
                            n,
                            dst: DST,
                            volume: vol.to_bits(),
                            ..Default::default()
                        },
                    );
                    assert_eq!(run(&m, &mut st), JOB_OK);
                    let e: Vec<f32> = v.iter().map(|x| x * vol).collect();
                    assert!(same(&m.get_f32(DST, n as usize), &e));
                }
                3 => {
                    let ch = r.below(2) as u32 + 1;
                    let step = r.below(3 << 32) + 1;
                    let offset = r.next();
                    let frames = resample_frames(offset, step, n) as usize;
                    let src = r.samples(frames * ch as usize);
                    m.put_f32(SRC, &src);
                    m.put(AUX, &offset.to_le_bytes());
                    m.job(
                        JOB,
                        &FaJob32 {
                            magic: FA_JOB_MAGIC,
                            op: FA_RESAMPLE,
                            n,
                            src_ch: ch,
                            src: SRC,
                            dst: DST,
                            aux: AUX,
                            step_lo: step as u32,
                            step_hi: (step >> 32) as u32,
                            ..Default::default()
                        },
                    );
                    assert_eq!(run(&m, &mut st), JOB_OK);
                    let mut e = vec![0.0; (n * ch) as usize];
                    let mut oe = offset;
                    ref_resample(&src, &mut e, &mut oe, step, u64::from(n), ch as usize);
                    assert!(same(&m.get_f32(DST, (n * ch) as usize), &e));
                    let o = (AUX - BASE) as usize;
                    assert_eq!(
                        u64::from_le_bytes(m.bytes()[o..o + 8].try_into().unwrap()),
                        oe
                    );
                }
                _ => {
                    let generic = round % 6 == 4;
                    let (sc, dc) = (r.below(2) as u32 + 1, [1, 2, 6, 8][r.below(4) as usize]);
                    let (src, c, d) = (
                        r.samples((n * sc) as usize),
                        r.samples((sc * dc) as usize),
                        r.samples((n * dc) as usize),
                    );
                    m.put_f32(SRC, &src);
                    m.put_f32(AUX, &c);
                    m.put_f32(DST, &d);
                    m.job(
                        JOB,
                        &mix_job(if generic { FA_MIX } else { FA_MIX_SUM }, n, sc, dc),
                    );
                    assert_eq!(run(&m, &mut st), JOB_OK);
                    let mut e = d.clone();
                    if generic {
                        ref_mix_generic(n as usize, sc as usize, dc as usize, &src, &mut e, &c);
                    } else {
                        ref_mix_special(n as usize, sc as usize, dc as usize, &src, &mut e, &c);
                    }
                    assert!(same(&m.get_f32(DST, (n * dc) as usize), &e));
                }
            }
        }
    }

    /// Every refused job leaves guest memory exactly as it was.
    #[test]
    fn bad_jobs_change_nothing() {
        let mut st = FaStage::default();
        let good = mix_job(FA_MIX_SUM, 64, 2, 2);
        type Setup = Box<dyn Fn(&Arena)>;
        let mut cases: Vec<(&str, FaJob32, Setup)> = Vec::new();
        let none = || -> Box<dyn Fn(&Arena)> { Box::new(|_| {}) };
        cases.push(("magic", FaJob32 { magic: 0, ..good }, none()));
        cases.push(("op", FaJob32 { op: 99, ..good }, none()));
        cases.push((
            "n",
            FaJob32 {
                n: FA_MAX_N + 1,
                ..good
            },
            none(),
        ));
        cases.push(("channels 0", FaJob32 { src_ch: 0, ..good }, none()));
        cases.push(("channels 65", FaJob32 { dst_ch: 65, ..good }, none()));
        cases.push(("sum of 3", FaJob32 { src_ch: 3, ..good }, none()));
        cases.push((
            "dst over src",
            FaJob32 {
                dst: SRC + 8,
                ..good
            },
            none(),
        ));
        cases.push((
            "dst over coefficients",
            FaJob32 {
                dst: AUX - 8,
                ..good
            },
            none(),
        ));
        cases.push((
            "dst over job",
            FaJob32 {
                dst: JOB - 16,
                ..good
            },
            none(),
        ));
        cases.push(("null src", FaJob32 { src: 0, ..good }, none()));
        cases.push((
            "past 4 GiB",
            FaJob32 {
                src: u32::MAX - 100,
                ..good
            },
            none(),
        ));
        cases.push((
            "too big",
            FaJob32 {
                n: FA_MAX_N,
                src_ch: 8,
                dst_ch: 8,
                op: FA_MIX,
                ..good
            },
            none(),
        ));
        cases.push((
            "src unmapped",
            good,
            Box::new(|m: &Arena| m.hole.set(Some((SRC + 100, 4)))),
        ));
        cases.push((
            "dst read-only",
            good,
            Box::new(|m: &Arena| m.ro.set(Some((DST, 4)))),
        ));
        cases.push(("copy fails", good, Box::new(|m: &Arena| m.fail.set(true))));
        let rs = FaJob32 {
            op: FA_RESAMPLE,
            src_ch: 2,
            step_hi: 1,
            ..good
        };
        cases.push((
            "step too big",
            FaJob32 {
                step_hi: (FA_MAX_STEP >> 32) as u32 + 1,
                ..rs
            },
            none(),
        ));
        cases.push((
            "offset over src",
            FaJob32 {
                aux: SRC + 16,
                ..rs
            },
            none(),
        ));
        cases.push(("offset over job", FaJob32 { aux: JOB + 4, ..rs }, none()));
        cases.push((
            "offset read-only",
            rs,
            Box::new(|m: &Arena| m.ro.set(Some((AUX, 8)))),
        ));
        for (what, j, setup) in cases {
            let m = Arena::new();
            m.job(JOB, &j);
            m.put(AUX, &0u64.to_le_bytes());
            setup(&m);
            let before = m.snapshot();
            assert_eq!(run(&m, &mut st), JOB_INVALID, "{what}");
            assert!(m.snapshot() == before, "{what}: memory changed");
        }
        let m = Arena::new();
        m.hole.set(Some((JOB, 4)));
        assert_eq!(run(&m, &mut st), JOB_INVALID, "job unmapped");
        // the job is fine again: the same arena runs it
        let m = Arena::new();
        m.job(JOB, &good);
        assert_eq!(run(&m, &mut st), JOB_OK);
    }

    #[test]
    fn empty_jobs_touch_nothing() {
        let mut st = FaStage::default();
        for op in [
            FA_CONV_U8,
            FA_CONV_S16,
            FA_CONV_S32,
            FA_AMPLIFY,
            FA_RESAMPLE,
            FA_MIX,
            FA_MIX_SUM,
        ] {
            let m = Arena::new();
            m.job(
                JOB,
                &FaJob32 {
                    op,
                    n: 0,
                    src_ch: 2,
                    ..mix_job(op, 0, 2, 2)
                },
            );
            let before = m.snapshot();
            assert_eq!(run(&m, &mut st), JOB_OK, "op {op}");
            assert!(m.snapshot() == before, "op {op}");
        }
    }
}
