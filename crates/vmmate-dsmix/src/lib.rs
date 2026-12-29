// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsmix/LICENSE)
//! vmmate's DirectSound mixing kernel (docs/designs/wine-exit.md §6 rank 7 phase 2).
//!
//! One call mixes a set of playing secondary buffers ("voices") into the device's interleaved
//! float mix: each voice's samples are decoded (unsigned 8-bit, signed 16/24/32-bit, 32/64-bit
//! float), resampled when the buffer's frequency differs from the device's (a polyphase
//! windowed-sinc filter: 16 taps, 256 phases interpolated linearly, the cut-off lowered for
//! down-sampling), channel-mapped and volume-scaled by one gain matrix (out x in, at most 8 x 8),
//! and added. A voice's position (frame + 32-bit fraction) advances; a looping voice wraps, a
//! non-looping one that runs past its end reads silence and reports `ended`.
//!
//! The kernel is a leaf: no locks, no allocation (a 16 KiB stack scratch), no system calls, no
//! callbacks. That is what lets VMMate's x86 emulator run it natively for i386 guests: the i386
//! build of vmmate-dsound exports [`run_job32`] as `vmmate_dsound_mix`, and the emulator binds that
//! export to this same code built for arm64 (vmmate-xtajit `ndll.rs`, `Kind::DsMix`). The i386
//! job layout ([`Job32`], [`Src32`]) is all 32-bit fields so both builds read it alike. A job is
//! reached through [`Mem32`] (the emulator's probes and fault-safe copies; the process's own
//! memory on the i386 face), copied before it is checked, checked before anything is touched
//! ([`run_job32_in`]): every range inside the guest's 4 GiB and usable; an invalid job changes
//! nothing.
//!
//! Written for vmmate from the WAVEFORMATEX and DirectSound documentation; no Wine code.

use std::sync::OnceLock;

pub mod faudio;
pub mod fx;

/// Channels per frame the kernel mixes (in and out).
pub const MAX_CH: usize = 8;
/// Filter taps per output frame when resampling.
pub const TAPS: usize = 16;
const PHASES: usize = 256;
/// Frames of delay the resampling filter adds (its centre).
pub const DELAY: usize = TAPS / 2 - 1;

pub const KIND_U8: u32 = 0;
pub const KIND_S16: u32 = 1;
pub const KIND_S24: u32 = 2;
pub const KIND_S32: u32 = 3;
pub const KIND_F32: u32 = 4;
pub const KIND_F64: u32 = 5;
/// Signed integers wider than 32 bits (40, 48, 56, 64): their top 32 bits are mixed.
pub const KIND_S40: u32 = 6;
pub const KIND_S48: u32 = 7;
pub const KIND_S56: u32 = 8;
pub const KIND_S64: u32 = 9;

/// The voice loops (DSBPLAY_LOOPING).
pub const FLAG_LOOP: u32 = 1;
/// Nothing to hear (every gain 0): positions advance, nothing is read or added.
pub const FLAG_SILENT: u32 = 2;

/// `Job32::magic`: layout version 1.
pub const JOB_MAGIC: u32 = 0x3158_5344; // "DSX1"
/// Upper bounds a job is checked against (a native caller trusts nothing it is handed).
pub const MAX_FRAMES: u32 = 1 << 20;
pub const MAX_VOICES: u32 = 4096;
/// Highest input/output frame ratio (DSBFREQUENCY_MAX over the lowest device rate, with room).
pub const MAX_STEP_INT: u32 = 64;

/// The bytes per sample of a kind, or 0 for an unknown kind.
#[must_use]
pub const fn kind_bytes(kind: u32) -> u32 {
    match kind {
        KIND_U8 => 1,
        KIND_S16 => 2,
        KIND_S24 => 3,
        KIND_S32 | KIND_F32 => 4,
        KIND_S40 => 5,
        KIND_S48 => 6,
        KIND_S56 => 7,
        KIND_F64 | KIND_S64 => 8,
        _ => 0,
    }
}

/// One voice's mixing state (identical on every face).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Voice {
    /// frames in the buffer (> 0)
    pub buf_frames: u32,
    /// bytes per frame (the buffer's nBlockAlign; >= in_ch * sample bytes)
    pub block: u32,
    pub kind: u32,
    /// channels mixed: the first `in_ch` samples of each frame (1..=8)
    pub in_ch: u32,
    pub flags: u32,
    /// in/out: the next input frame
    pub frame: u32,
    /// in/out: the fraction of a frame past `frame` (resampling)
    pub frac: u32,
    /// input frames per output frame, 32.32 fixed point
    pub step_int: u32,
    pub step_frac: u32,
    /// out: 1 when a non-looping voice ran past its end in this call (`frame` is then 0)
    pub ended: u32,
    /// out x in gains, row `o` at `o * MAX_CH`
    pub gains: [f32; MAX_CH * MAX_CH],
}

impl Voice {
    #[must_use]
    pub fn step(&self) -> u64 {
        (u64::from(self.step_int) << 32) | u64::from(self.step_frac)
    }

    pub fn set_step(&mut self, step: u64) {
        self.step_int = (step >> 32) as u32;
        self.step_frac = step as u32;
    }

    /// Whether the voice's description is one the kernel can run.
    #[must_use]
    pub fn valid(&self) -> bool {
        let b = kind_bytes(self.kind);
        b != 0
            && (1..=MAX_CH as u32).contains(&self.in_ch)
            && self.buf_frames > 0
            && u64::from(self.block) >= u64::from(self.in_ch) * u64::from(b)
            && u64::from(self.buf_frames) * u64::from(self.block) <= u64::from(u32::MAX)
            && self.step() > 0
            && self.step_int <= MAX_STEP_INT
            && self.gains.iter().all(|g| g.is_finite())
    }
}

/// A voice in an i386 job: its buffer's guest address and its state.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Src32 {
    pub mem: u32,
    pub v: Voice,
}

/// An i386 job (guest addresses; 32-bit fields only).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Job32 {
    pub magic: u32,
    /// the interleaved f32 mix (`frames * out_ch` values, 4-byte aligned), added to
    pub out: u32,
    pub frames: u32,
    pub out_ch: u32,
    pub nsrc: u32,
    /// `nsrc` x [`Src32`]
    pub srcs: u32,
}

/// Status codes of [`run_job32_in`].
pub const JOB_OK: u32 = 0;
pub const JOB_INVALID: u32 = 1;

/// The end of a 32-bit guest's address space: no range a job names may reach past it (a native
/// runner must never be steered into host memory above the guest's 4 GiB).
pub const ADDR_END: u64 = 1 << 32;

const JOB_BYTES: usize = std::mem::size_of::<Job32>();
const SRC_BYTES: u32 = std::mem::size_of::<Src32>() as u32;
/// Offsets in a [`Src32`] of the state written back: `frame` and `frac` (adjacent), `ended`.
const OFF_FRAME: u32 = 4 + 20;
const OFF_ENDED: u32 = 4 + 36;

/// The memory an i386 job names, as the code running the job reaches it.
pub trait Mem32 {
    /// Copies `dst.len()` bytes at `addr` (inside a range `usable` accepted) into `dst`; false,
    /// without faulting, when they are no longer all readable.
    fn read(&self, addr: u32, dst: &mut [u8]) -> bool;
    /// Whether `[addr, addr + len)` (non-empty, ending at or below [`ADDR_END`]) is mapped
    /// readable, and writable too when `write`.
    fn usable(&self, addr: u32, len: u32, write: bool) -> bool;
    /// The host address of guest address `addr` (asked only inside ranges `usable` accepted).
    fn host(&self, addr: u32) -> *mut u8;
}

/// The calling process's own memory, trusted: the i386 face, a 32-bit process whose addresses
/// are its pointers (a bad range faults there as that process's own access violation).
#[cfg(target_pointer_width = "32")]
pub struct OwnMem;

#[cfg(target_pointer_width = "32")]
impl Mem32 for OwnMem {
    fn read(&self, addr: u32, dst: &mut [u8]) -> bool {
        // SAFETY: the process's own memory (run_job32's contract).
        unsafe {
            std::ptr::copy_nonoverlapping(addr as usize as *const u8, dst.as_mut_ptr(), dst.len())
        };
        true
    }
    fn usable(&self, _: u32, _: u32, _: bool) -> bool {
        true
    }
    fn host(&self, addr: u32) -> *mut u8 {
        addr as usize as *mut u8
    }
}

/// Whether `[addr, addr + len)` is non-null and ends at or below [`ADDR_END`] (no wrap).
fn in_space(addr: u32, len: u64) -> bool {
    addr != 0
        && u64::from(addr)
            .checked_add(len)
            .is_some_and(|e| e <= ADDR_END)
}

fn overlap(a: u32, alen: u64, b: u32, blen: u64) -> bool {
    alen != 0
        && blen != 0
        && u64::from(a) < u64::from(b) + blen
        && u64::from(b) < u64::from(a) + alen
}

fn out_bytes(j: &Job32) -> u64 {
    u64::from(j.frames) * u64::from(j.out_ch) * 4
}

fn src_bytes(j: &Job32) -> u64 {
    u64::from(j.nsrc) * u64::from(SRC_BYTES)
}

/// Checks a copied i386 job header: its fields, and that `out` and the voice array lie inside
/// the 32-bit space, `out` aligned and apart from the voice array.
#[must_use]
pub fn header_ok(j: &Job32) -> bool {
    let (ob, sb) = (out_bytes(j), src_bytes(j));
    j.magic == JOB_MAGIC
        && j.frames <= MAX_FRAMES
        && (1..=MAX_CH as u32).contains(&j.out_ch)
        && j.nsrc <= MAX_VOICES
        && (j.nsrc == 0 || in_space(j.srcs, sb))
        && (j.frames == 0 || (in_space(j.out, ob) && j.out.is_multiple_of(4)))
        && !overlap(j.out, ob, j.srcs, sb)
}

/// Bytes of a voice's buffer (`buf_frames * block`; [`Voice::valid`] keeps it in 32 bits).
fn mem_bytes(v: &Voice) -> u64 {
    u64::from(v.buf_frames) * u64::from(v.block)
}

/// Checks a copied voice of a job whose header passed [`header_ok`]: its description, and that
/// its buffer lies inside the 32-bit space, apart from `out` and the voice array (it is read
/// while those are written).
#[must_use]
pub fn src_ok(j: &Job32, s: &Src32) -> bool {
    let mb = mem_bytes(&s.v);
    s.v.valid()
        && in_space(s.mem, mb)
        && !overlap(s.mem, mb, j.out, out_bytes(j))
        && !overlap(s.mem, mb, j.srcs, src_bytes(j))
}

fn read_job<M: Mem32>(m: &M, addr: u32) -> Option<Job32> {
    // probed first: `read` copies only inside ranges `usable` accepted
    if !in_space(addr, JOB_BYTES as u64) || !m.usable(addr, JOB_BYTES as u32, false) {
        return None;
    }
    let mut b = [0u8; JOB_BYTES];
    // SAFETY: Job32 is plain 32-bit fields; any bytes are a value.
    m.read(addr, &mut b)
        .then(|| unsafe { std::ptr::read_unaligned(b.as_ptr() as *const Job32) })
}

fn read_src<M: Mem32>(m: &M, addr: u32) -> Option<Src32> {
    let mut b = [0u8; SRC_BYTES as usize];
    // SAFETY: Src32 is plain 32-bit fields and f32s; any bytes are a value (NaN gains fail
    // `valid`).
    m.read(addr, &mut b)
        .then(|| unsafe { std::ptr::read_unaligned(b.as_ptr() as *const Src32) })
}

/// Voices whose probed buffer range is remembered between the passes of [`run_job32_in`].
const SEEN: usize = 64;

/// A copied voice fit to run: checked, and its buffer readable (a silent voice reads nothing).
/// `seen` is the buffer range already probed for this voice, if any: the same range is not probed
/// again.
fn voice_usable<M: Mem32>(m: &M, j: &Job32, s: &Src32, seen: Option<(u32, u32)>) -> bool {
    if !src_ok(j, s) {
        return false;
    }
    let range = (s.mem, mem_bytes(&s.v) as u32);
    s.v.flags & FLAG_SILENT != 0 || seen == Some(range) || m.usable(range.0, range.1, false)
}

/// Runs the i386 job at guest address `job`, reaching its memory through `m`: every voice mixed
/// into `out`. Returns [`JOB_OK`], or [`JOB_INVALID`] with nothing changed.
///
/// Nothing the guest can change is read twice and trusted: the header is copied once and
/// checked (fields; `out` and the voice array inside the 32-bit space and writable); every voice
/// is copied and checked (fields; its buffer inside the space and readable), any failure is
/// [`JOB_INVALID`]. Then each voice is copied again and checked again (another guest thread may
/// have changed it meanwhile: one that no longer checks is skipped), mixed from that copy, and
/// only its state (`frame`, `frac`, `ended`) is written back.
///
/// # Safety
/// `m` answers truthfully, and the ranges it accepts stay mapped for the call.
pub unsafe fn run_job32_in<M: Mem32>(m: &M, job: u32) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { run_job32_impl(m, job, None) }
}

/// Scratch space of [`run_job32_staged_in`], reused between calls (its capacity grows to the
/// largest job seen, then nothing is allocated).
#[derive(Default)]
pub struct Stage {
    out: Vec<f32>,
    /// per voice mixed: its address in the voice array and `frame`, `frac`, `ended`
    state: Vec<(u32, [u32; 3])>,
}

/// [`run_job32_in`], but every voice is mixed into `stage` first and the guest's memory (`out`
/// and the voices' state) is written only after the last voice buffer was read: a host fault
/// while reading a voice (the guest freed its buffer under the mixer) leaves the job as it was,
/// so a runner that then re-runs the job in guest code (vmmate-xtajit's fault landing pad runs
/// the x86 body) neither mixes the earlier voices twice nor skips their samples. Only a fault
/// in the final copy (the guest unmapped `out` or the voice array itself) can leave the job
/// partly written.
///
/// # Safety
/// As [`run_job32_in`].
pub unsafe fn run_job32_staged_in<M: Mem32>(m: &M, job: u32, stage: &mut Stage) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { run_job32_impl(m, job, Some(stage)) }
}

/// # Safety
/// As [`run_job32_in`].
unsafe fn run_job32_impl<M: Mem32>(m: &M, job: u32, stage: Option<&mut Stage>) -> u32 {
    let Some(j) = read_job(m, job) else {
        return JOB_INVALID;
    };
    if !header_ok(&j) {
        return JOB_INVALID;
    }
    let (ob, sb) = (out_bytes(&j) as u32, src_bytes(&j) as u32);
    if (ob != 0 && !m.usable(j.out, ob, true)) || (sb != 0 && !m.usable(j.srcs, sb, true)) {
        return JOB_INVALID;
    }
    // the buffer range probed per voice (pass 2 probes again only a range that changed)
    let mut seen = [None; SEEN];
    for i in 0..j.nsrc {
        match read_src(m, j.srcs + i * SRC_BYTES) {
            Some(s) if voice_usable(m, &j, &s, None) => {
                if let Some(k) = seen.get_mut(i as usize) {
                    *k = Some((s.mem, mem_bytes(&s.v) as u32));
                }
            }
            _ => return JOB_INVALID,
        }
    }
    if j.frames == 0 {
        return JOB_OK;
    }
    let (n, gp) = ((j.frames * j.out_ch) as usize, m.host(j.out) as *mut f32);
    // staged: mixed into the stage's copy of out, the voices' state collected, both written to
    // the guest only after the last voice was read
    let (out, mut states): (&mut [f32], _) = match stage {
        Some(Stage { out: so, state: ss }) => {
            so.clear();
            // SAFETY: out is readable (checked writable above), n values.
            so.extend_from_slice(unsafe { std::slice::from_raw_parts(gp, n) });
            ss.clear();
            (&mut so[..], Some(ss))
        }
        // SAFETY: out is inside the space, 4-byte aligned, writable (checked above), apart from
        // the voice array and every buffer read (src_ok).
        None => (unsafe { std::slice::from_raw_parts_mut(gp, n) }, None),
    };
    for i in 0..j.nsrc {
        let at = j.srcs + i * SRC_BYTES;
        let Some(mut s) = read_src(m, at) else {
            continue;
        };
        if !voice_usable(m, &j, &s, seen.get(i as usize).copied().flatten()) {
            continue;
        }
        // SAFETY: the copy was checked: its buffer is readable for buf_frames * block bytes.
        unsafe { mix_voice(m.host(s.mem), &mut s.v, out, j.out_ch as usize) };
        let st = (at, [s.v.frame, s.v.frac, s.v.ended]);
        match states.as_deref_mut() {
            Some(ss) => ss.push(st),
            // SAFETY: inside the voice array (writable, checked above).
            None => unsafe { write_state(m, st) },
        }
    }
    if let Some(ss) = states {
        // SAFETY: out is writable for n values; `out` is the stage's copy (n values), apart.
        unsafe { std::ptr::copy_nonoverlapping(out.as_ptr(), gp, n) };
        for &st in ss.iter() {
            // SAFETY: inside the voice array (writable, checked above).
            unsafe { write_state(m, st) };
        }
    }
    JOB_OK
}

/// Writes a voice's state back into the job's voice array (unaligned writes).
///
/// # Safety
/// `at` is a voice inside a voice array `m` accepted as writable.
unsafe fn write_state<M: Mem32>(m: &M, (at, [frame, frac, ended]): (u32, [u32; 3])) {
    // SAFETY: the caller's contract.
    unsafe {
        std::ptr::write_unaligned(m.host(at + OFF_FRAME) as *mut [u32; 2], [frame, frac]);
        std::ptr::write_unaligned(m.host(at + OFF_ENDED) as *mut u32, ended);
    }
}

/// Runs an i386 job in the calling 32-bit process ([`run_job32_in`] over [`OwnMem`]).
///
/// # Safety
/// The job and everything it names is the process's memory.
#[cfg(target_pointer_width = "32")]
pub unsafe fn run_job32(job: *mut Job32) -> u32 {
    // SAFETY: the caller's contract.
    unsafe { run_job32_in(&OwnMem, job as usize as u32) }
}

trait Sample {
    const BYTES: usize;
    /// # Safety
    /// `p` points to `BYTES` readable bytes.
    unsafe fn get(p: *const u8) -> f32;
}

struct U8;
struct S16;
struct S24;
struct S32;
struct F32;
struct F64;

impl Sample for U8 {
    const BYTES: usize = 1;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract.
        (f32::from(unsafe { *p }) - 128.0) * (1.0 / 128.0)
    }
}
impl Sample for S16 {
    const BYTES: usize = 2;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract (unaligned reads: blocks may be odd-sized).
        f32::from(unsafe { (p as *const i16).read_unaligned() }) * (1.0 / 32768.0)
    }
}
impl Sample for S24 {
    const BYTES: usize = 3;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract.
        let b = unsafe { [*p, *p.add(1), *p.add(2)] };
        let v = i32::from_le_bytes([0, b[0], b[1], b[2]]);
        v as f32 * (1.0 / 2_147_483_648.0)
    }
}
impl Sample for S32 {
    const BYTES: usize = 4;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract.
        (unsafe { (p as *const i32).read_unaligned() }) as f32 * (1.0 / 2_147_483_648.0)
    }
}
impl Sample for F32 {
    const BYTES: usize = 4;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract.
        unsafe { (p as *const f32).read_unaligned() }
    }
}
impl Sample for F64 {
    const BYTES: usize = 8;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract.
        (unsafe { (p as *const f64).read_unaligned() }) as f32
    }
}

/// A signed little-endian integer of `N` > 4 bytes: its top 32 bits.
struct SWide<const N: usize>;
impl<const N: usize> Sample for SWide<N> {
    const BYTES: usize = N;
    #[inline(always)]
    unsafe fn get(p: *const u8) -> f32 {
        // SAFETY: the caller's contract (N bytes readable; N > 4).
        (unsafe { (p.add(N - 4) as *const i32).read_unaligned() }) as f32 * (1.0 / 2_147_483_648.0)
    }
}

/// Mixes one voice into `out` (`out.len() / out_ch` frames), advancing its position.
///
/// # Safety
/// `mem` holds the voice's `buf_frames * block` bytes; the voice is [`Voice::valid`];
/// `1 <= out_ch <= MAX_CH`.
pub unsafe fn mix_voice(mem: *const u8, v: &mut Voice, out: &mut [f32], out_ch: usize) {
    v.ended = 0;
    let frames = out.len() / out_ch;
    if frames == 0 {
        return;
    }
    if v.flags & FLAG_SILENT != 0 {
        advance(v, frames);
        return;
    }
    // SAFETY: forwarded contract.
    unsafe {
        match v.kind {
            KIND_U8 => mix_kind::<U8>(mem, v, out, out_ch),
            KIND_S16 => mix_kind::<S16>(mem, v, out, out_ch),
            KIND_S24 => mix_kind::<S24>(mem, v, out, out_ch),
            KIND_S32 => mix_kind::<S32>(mem, v, out, out_ch),
            KIND_F32 => mix_kind::<F32>(mem, v, out, out_ch),
            KIND_S40 => mix_kind::<SWide<5>>(mem, v, out, out_ch),
            KIND_S48 => mix_kind::<SWide<6>>(mem, v, out, out_ch),
            KIND_S56 => mix_kind::<SWide<7>>(mem, v, out, out_ch),
            KIND_S64 => mix_kind::<SWide<8>>(mem, v, out, out_ch),
            _ => mix_kind::<F64>(mem, v, out, out_ch),
        }
    }
}

/// Positions only (a silent voice): what mixing `frames` would consume.
fn advance(v: &mut Voice, frames: usize) {
    let t = u64::from(v.frac) + frames as u64 * v.step();
    let adv = t >> 32;
    v.frac = t as u32;
    let f = u64::from(v.frame) + adv;
    if f >= u64::from(v.buf_frames) {
        if v.flags & FLAG_LOOP != 0 {
            v.frame = (f % u64::from(v.buf_frames)) as u32;
        } else {
            end(v);
        }
    } else {
        v.frame = f as u32;
    }
}

fn end(v: &mut Voice) {
    v.frame = 0;
    v.frac = 0;
    v.ended = 1;
}

/// Wraps or ends a voice whose frame reached the buffer's end.
fn settle(v: &mut Voice) {
    if v.frame >= v.buf_frames {
        if v.flags & FLAG_LOOP != 0 {
            v.frame %= v.buf_frames;
        } else {
            end(v);
        }
    }
}

/// # Safety
/// As [`mix_voice`], with `S` the voice's kind.
unsafe fn mix_kind<S: Sample>(mem: *const u8, v: &mut Voice, out: &mut [f32], out_ch: usize) {
    // SAFETY: forwarded contract.
    unsafe {
        if v.step() == 1 << 32 && v.frac == 0 {
            match (v.in_ch, out_ch) {
                (1, 1) => direct::<S, 1, 1>(mem, v, out),
                (1, 2) => direct::<S, 1, 2>(mem, v, out),
                (2, 2) => direct::<S, 2, 2>(mem, v, out),
                (2, 1) => direct::<S, 2, 1>(mem, v, out),
                _ => direct_any::<S>(mem, v, out, out_ch),
            }
        } else {
            resample::<S>(mem, v, out, out_ch);
        }
    }
}

/// Same rate, `I` in and `O` out channels (constant: unrolled and vectorised).
///
/// # Safety
/// As [`mix_voice`].
unsafe fn direct<S: Sample, const I: usize, const O: usize>(
    mem: *const u8,
    v: &mut Voice,
    out: &mut [f32],
) {
    let frames = out.len() / O;
    let block = v.block as usize;
    let mut g = [[0f32; I]; O];
    for (o, row) in g.iter_mut().enumerate() {
        row.copy_from_slice(&v.gains[o * MAX_CH..o * MAX_CH + I]);
    }
    let mut done = 0;
    while done < frames {
        if v.frame >= v.buf_frames {
            if v.flags & FLAG_LOOP != 0 {
                v.frame %= v.buf_frames;
            } else {
                end(v);
                return;
            }
        }
        let n = (frames - done).min((v.buf_frames - v.frame) as usize);
        // SAFETY: frame + n <= buf_frames (the caller's contract covers the buffer).
        let base = unsafe { mem.add(v.frame as usize * block) };
        let dst = &mut out[done * O..(done + n) * O];
        for (f, d) in dst.as_chunks_mut::<O>().0.iter_mut().enumerate() {
            // SAFETY: frame f of n, sample c < I <= in_ch.
            let p = unsafe { base.add(f * block) };
            let mut x = [0f32; I];
            for (c, s) in x.iter_mut().enumerate() {
                // SAFETY: as above.
                *s = unsafe { S::get(p.add(c * S::BYTES)) };
            }
            for (o, dv) in d.iter_mut().enumerate() {
                let mut acc = 0.0;
                for (c, s) in x.iter().enumerate() {
                    acc += g[o][c] * s;
                }
                *dv += acc;
            }
        }
        v.frame += n as u32;
        done += n;
    }
    settle(v);
}

/// Same rate, any channel counts.
///
/// # Safety
/// As [`mix_voice`].
unsafe fn direct_any<S: Sample>(mem: *const u8, v: &mut Voice, out: &mut [f32], out_ch: usize) {
    let frames = out.len() / out_ch;
    let block = v.block as usize;
    let in_ch = v.in_ch as usize;
    let mut done = 0;
    while done < frames {
        if v.frame >= v.buf_frames {
            if v.flags & FLAG_LOOP != 0 {
                v.frame %= v.buf_frames;
            } else {
                end(v);
                return;
            }
        }
        let n = (frames - done).min((v.buf_frames - v.frame) as usize);
        // SAFETY: frame + n <= buf_frames.
        let base = unsafe { mem.add(v.frame as usize * block) };
        for f in 0..n {
            let mut x = [0f32; MAX_CH];
            // SAFETY: frame f of n.
            let p = unsafe { base.add(f * block) };
            for (c, s) in x.iter_mut().enumerate().take(in_ch) {
                // SAFETY: c < in_ch.
                *s = unsafe { S::get(p.add(c * S::BYTES)) };
            }
            let d = &mut out[(done + f) * out_ch..(done + f + 1) * out_ch];
            for (o, dv) in d.iter_mut().enumerate() {
                let row = &v.gains[o * MAX_CH..o * MAX_CH + in_ch];
                *dv += row.iter().zip(&x).map(|(g, s)| g * s).sum::<f32>();
            }
        }
        v.frame += n as u32;
        done += n;
    }
    settle(v);
}

/// Floats of the resampler's stack scratch (planar: `in_ch` planes of `SCRATCH / in_ch` frames).
const SCRATCH: usize = 4096;

/// Decodes `need` frames from the voice's position into planar scratch (`cap` frames per plane),
/// wrapping a looping voice and reading silence past a non-looping one's end.
///
/// # Safety
/// As [`mix_voice`]; `need <= cap`, `scratch.len() >= in_ch * cap`.
unsafe fn decode_planar<S: Sample>(
    mem: *const u8,
    v: &Voice,
    need: usize,
    scratch: &mut [f32],
    cap: usize,
) {
    let block = v.block as usize;
    let in_ch = v.in_ch as usize;
    let buf = v.buf_frames as usize;
    let mut j = 0;
    let mut f = v.frame as usize;
    while j < need {
        if f >= buf {
            if v.flags & FLAG_LOOP != 0 {
                f %= buf;
            } else {
                for c in 0..in_ch {
                    scratch[c * cap + j..c * cap + need].fill(0.0);
                }
                return;
            }
        }
        let n = (need - j).min(buf - f);
        for k in 0..n {
            // SAFETY: f + k < buf.
            let p = unsafe { mem.add((f + k) * block) };
            for c in 0..in_ch {
                // SAFETY: c < in_ch.
                scratch[c * cap + j + k] = unsafe { S::get(p.add(c * S::BYTES)) };
            }
        }
        j += n;
        f += n;
    }
}

/// Resampling path.
///
/// # Safety
/// As [`mix_voice`].
unsafe fn resample<S: Sample>(mem: *const u8, v: &mut Voice, out: &mut [f32], out_ch: usize) {
    let frames = out.len() / out_ch;
    let in_ch = v.in_ch as usize;
    let cap = SCRATCH / in_ch;
    let step = v.step();
    let table = table_for(step);
    let mut scratch = [0f32; SCRATCH];
    let room = ((cap - TAPS) as u64) << 32;
    let mut done = 0;
    while done < frames {
        let frac = u64::from(v.frac);
        // the bound in u64: on 32-bit targets a tiny step's quotient does not fit a usize
        let n = ((frames - done) as u64).min((room - frac) / step + 1) as usize;
        let last = ((frac + (n as u64 - 1) * step) >> 32) as usize;
        let need = last + TAPS;
        // SAFETY: need <= cap - TAPS + TAPS = cap (n's bound); the forwarded contract.
        unsafe { decode_planar::<S>(mem, v, need, &mut scratch, cap) };
        let dst = &mut out[done * out_ch..(done + n) * out_ch];
        for (i, d) in dst.chunks_exact_mut(out_ch).enumerate() {
            let t = frac + i as u64 * step;
            let ip = (t >> 32) as usize;
            let ph = t as u32;
            let pi = (ph >> 24) as usize;
            let w = ((ph >> 8) & 0xffff) as f32 * (1.0 / 65536.0);
            let r0 = &table[pi * TAPS..(pi + 1) * TAPS];
            let r1 = &table[(pi + 1) * TAPS..(pi + 2) * TAPS];
            let mut c = [0f32; TAPS];
            for k in 0..TAPS {
                c[k] = r0[k] + w * (r1[k] - r0[k]);
            }
            let mut x = [0f32; MAX_CH];
            for (ch, xv) in x.iter_mut().enumerate().take(in_ch) {
                *xv = dot16(&c, &scratch[ch * cap + ip..ch * cap + ip + TAPS]);
            }
            for (o, dv) in d.iter_mut().enumerate() {
                let row = &v.gains[o * MAX_CH..o * MAX_CH + in_ch];
                *dv += row.iter().zip(&x).map(|(g, s)| g * s).sum::<f32>();
            }
        }
        let t = frac + n as u64 * step;
        let f = u64::from(v.frame) + (t >> 32);
        v.frac = t as u32;
        done += n;
        if f >= u64::from(v.buf_frames) {
            if v.flags & FLAG_LOOP != 0 {
                v.frame = (f % u64::from(v.buf_frames)) as u32;
            } else {
                end(v);
                return;
            }
        } else {
            v.frame = f as u32;
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn dot16(c: &[f32; TAPS], x: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    assert!(x.len() >= TAPS);
    // SAFETY: both slices hold TAPS (16) floats; NEON is part of the aarch64 baseline.
    unsafe {
        let a = c.as_ptr();
        let b = x.as_ptr();
        let mut s = vmulq_f32(vld1q_f32(a), vld1q_f32(b));
        s = vfmaq_f32(s, vld1q_f32(a.add(4)), vld1q_f32(b.add(4)));
        s = vfmaq_f32(s, vld1q_f32(a.add(8)), vld1q_f32(b.add(8)));
        s = vfmaq_f32(s, vld1q_f32(a.add(12)), vld1q_f32(b.add(12)));
        vaddvq_f32(s)
    }
}

#[cfg(not(target_arch = "aarch64"))]
#[inline(always)]
fn dot16(c: &[f32; TAPS], x: &[f32]) -> f32 {
    let x = &x[..TAPS];
    let mut s = [0f32; 4];
    for k in (0..TAPS).step_by(4) {
        for l in 0..4 {
            s[l] += c[k + l] * x[k + l];
        }
    }
    (s[0] + s[1]) + (s[2] + s[3])
}

/// Cut-off buckets: bucket k has cut-off 0.97 / 2^(k/2) (half-octave steps), chosen so the
/// cut-off is at most 0.97 / ratio when down-sampling.
const BUCKETS: usize = 13;

fn bucket(step: u64) -> usize {
    let ratio = step as f64 / 4_294_967_296.0;
    if ratio <= 1.0 {
        return 0;
    }
    ((ratio.log2() * 2.0).ceil() as usize).min(BUCKETS - 1)
}

fn table_for(step: u64) -> &'static [f32] {
    static TABLES: [OnceLock<Box<[f32]>>; BUCKETS] = [const { OnceLock::new() }; BUCKETS];
    let k = bucket(step);
    TABLES[k].get_or_init(|| make_table(0.97 / 2f64.powf(k as f64 / 2.0)))
}

fn bh_window(x: f64) -> f64 {
    let t = 2.0 * std::f64::consts::PI * x;
    0.35875 - 0.48829 * t.cos() + 0.14128 * (2.0 * t).cos() - 0.01168 * (3.0 * t).cos()
}

/// (PHASES + 1) x TAPS coefficients: row p is the filter for an output `p / PHASES` of a frame
/// past tap DELAY, each row normalised to unity gain.
fn make_table(cutoff: f64) -> Box<[f32]> {
    let mut t = vec![0f32; (PHASES + 1) * TAPS];
    for p in 0..=PHASES {
        let frac = p as f64 / PHASES as f64;
        let mut tmp = [0f64; TAPS];
        let mut sum = 0.0;
        for (k, c) in tmp.iter_mut().enumerate() {
            let x = k as f64 - DELAY as f64 - frac;
            let s = if x.abs() < 1e-12 {
                1.0
            } else {
                let a = std::f64::consts::PI * x * cutoff;
                a.sin() / a
            };
            let w = bh_window((x + TAPS as f64 / 2.0) / TAPS as f64);
            *c = s * w.max(0.0);
            sum += *c;
        }
        for (r, c) in t[p * TAPS..(p + 1) * TAPS].iter_mut().zip(tmp) {
            *r = (c / sum) as f32;
        }
    }
    t.into_boxed_slice()
}

/// The 32.32 step for a buffer frequency over the device's.
#[must_use]
pub fn step_for(freq: u32, device_rate: u32) -> u64 {
    if device_rate == 0 {
        return 1 << 32;
    }
    ((u128::from(freq) << 32) / u128::from(device_rate)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voice(kind: u32, in_ch: u32, frames: u32, flags: u32) -> Voice {
        let mut v = Voice {
            buf_frames: frames,
            block: in_ch * kind_bytes(kind),
            kind,
            in_ch,
            flags,
            frame: 0,
            frac: 0,
            step_int: 1,
            step_frac: 0,
            ended: 0,
            gains: [0.0; 64],
        };
        for c in 0..in_ch as usize {
            v.gains[c * MAX_CH + c] = 1.0;
        }
        v
    }

    #[test]
    fn s16_stereo_direct_and_wrap() {
        let pcm: Vec<i16> = (0..8).map(|i| i * 1000).collect(); // 4 frames
        let mem = pcm.as_ptr() as *const u8;
        let mut v = voice(KIND_S16, 2, 4, FLAG_LOOP);
        let mut out = vec![0f32; 2 * 6];
        // SAFETY: mem holds 4 stereo frames.
        unsafe { mix_voice(mem, &mut v, &mut out, 2) };
        assert_eq!(v.frame, 2);
        assert_eq!(v.ended, 0);
        assert!((out[0] - 0.0).abs() < 1e-6);
        assert!((out[3] - 3000.0 / 32768.0).abs() < 1e-6);
        assert!((out[8] - 0.0).abs() < 1e-6, "wrapped to frame 0");
        let mut v = voice(KIND_S16, 2, 4, 0);
        let mut out = vec![0f32; 2 * 6];
        // SAFETY: as above.
        unsafe { mix_voice(mem, &mut v, &mut out, 2) };
        assert_eq!((v.frame, v.ended), (0, 1));
        assert_eq!(out[8], 0.0, "silence past a one-shot's end");
    }

    #[test]
    fn mono_to_stereo_gains_and_u8() {
        let pcm = [0u8, 128, 255, 64];
        let mut v = voice(KIND_U8, 1, 4, FLAG_LOOP);
        v.gains = [0.0; 64];
        v.gains[0] = 0.5;
        v.gains[MAX_CH] = 1.0;
        let mut out = vec![0f32; 8];
        // SAFETY: 4 mono frames.
        unsafe { mix_voice(pcm.as_ptr(), &mut v, &mut out, 2) };
        assert_eq!(out[0], -0.5);
        assert_eq!(out[1], -1.0);
        assert_eq!(out[2], 0.0);
        assert!((out[5] - 127.0 / 128.0).abs() < 1e-6);
    }

    #[test]
    fn resample_dc_and_positions() {
        // a constant signal stays constant through the filter (unity DC gain)
        let pcm = vec![8192i16; 2 * 22050];
        let mut v = voice(KIND_S16, 2, 22050, FLAG_LOOP);
        v.set_step(step_for(22050, 48000));
        let mut out = vec![0f32; 2 * 4800];
        // SAFETY: 22050 stereo frames.
        unsafe { mix_voice(pcm.as_ptr() as *const u8, &mut v, &mut out, 2) };
        for s in &out {
            assert!((s - 0.25).abs() < 1e-3, "{s}");
        }
        // 4800 frames at 48 kHz = 0.1 s = 2205 input frames
        assert!((2204..=2205).contains(&v.frame), "{}", v.frame);
        // down-sampling keeps unity gain too, and positions add up across calls
        let mut v = voice(KIND_S16, 2, 22050, FLAG_LOOP);
        v.set_step(step_for(96000, 48000));
        for _ in 0..10 {
            let mut out = vec![0f32; 2 * 1000];
            // SAFETY: as above.
            unsafe { mix_voice(pcm.as_ptr() as *const u8, &mut v, &mut out, 2) };
            assert!((out[1000] - 0.25).abs() < 1e-3);
        }
        assert_eq!(v.frame, 20000);
    }

    #[test]
    fn sine_through_resampler_is_clean() {
        // 1 kHz at 44.1 kHz -> 48 kHz: the output matches the ideal sine (allowing the filter's
        // delay) within -60 dB
        let n = 44100;
        let pcm: Vec<f32> = (0..n)
            .map(|i| (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / 44100.0).sin() as f32 * 0.5)
            .collect();
        let mut v = voice(KIND_F32, 1, n as u32, FLAG_LOOP);
        v.set_step(step_for(44100, 48000));
        let mut out = vec![0f32; 4800];
        // SAFETY: n mono float frames.
        unsafe { mix_voice(pcm.as_ptr() as *const u8, &mut v, &mut out, 1) };
        let mut err = 0f64;
        for (i, s) in out.iter().enumerate().skip(64) {
            let t = i as f64 / 48000.0 + DELAY as f64 / 44100.0;
            let want = (2.0 * std::f64::consts::PI * 1000.0 * t).sin() * 0.5;
            err = err.max((f64::from(*s) - want).abs());
        }
        assert!(err < 1e-3, "max error {err}");
    }

    #[test]
    fn silent_voice_only_advances() {
        let mut v = voice(KIND_S16, 2, 100, 0);
        v.flags |= FLAG_SILENT;
        let mut out = vec![0f32; 2 * 60];
        // SAFETY: a silent voice reads nothing (a dangling pointer is never touched).
        unsafe {
            mix_voice(
                std::ptr::NonNull::<u8>::dangling().as_ptr(),
                &mut v,
                &mut out,
                2,
            )
        };
        assert_eq!(v.frame, 60);
        // SAFETY: as above.
        unsafe {
            mix_voice(
                std::ptr::NonNull::<u8>::dangling().as_ptr(),
                &mut v,
                &mut out,
                2,
            )
        };
        assert_eq!((v.frame, v.ended), (0, 1));
        assert!(out.iter().all(|s| *s == 0.0));
    }

    #[test]
    fn wide_integers_mix_their_top_bits() {
        // 48-bit stereo: frame 0 = (+0.5, -0.25), the low 16 bits noise the kernel ignores
        let mut pcm = Vec::new();
        for v in [0x4000_0000i32, -0x2000_0000] {
            pcm.extend_from_slice(&[0x34, 0x12]);
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        let mut v = voice(KIND_S48, 2, 1, FLAG_LOOP);
        assert_eq!(v.block, 12);
        let mut out = vec![0f32; 2];
        // SAFETY: one 12-byte frame.
        unsafe { mix_voice(pcm.as_ptr(), &mut v, &mut out, 2) };
        assert_eq!(out, [0.5, -0.25]);
        let mut v = voice(KIND_S64, 1, 1, 0);
        let mut out = [0f32; 1];
        let s = (-0x4000_0000_0000_0000i64).to_le_bytes();
        // SAFETY: one 8-byte frame.
        unsafe { mix_voice(s.as_ptr(), &mut v, &mut out, 1) };
        assert_eq!(out, [-0.5]);
    }

    #[test]
    fn job32_layout_and_validation() {
        assert_eq!(std::mem::size_of::<Voice>(), 40 + 256);
        assert_eq!(std::mem::size_of::<Src32>(), 4 + 40 + 256);
        assert_eq!(std::mem::size_of::<Job32>(), 24);
        let mut v = voice(KIND_S16, 2, 4, 0);
        assert!(v.valid());
        v.kind = 9;
        assert!(!v.valid());
        v.kind = KIND_S16;
        v.block = 2;
        assert!(!v.valid(), "block smaller than a frame");
        v.block = 4;
        v.gains[3] = f32::NAN;
        assert!(!v.valid());
    }

    /// A guest address space for job tests: `ARENA` bytes at guest addresses `[0, ARENA)`,
    /// `PROT_NONE` around it, so any access the kernel did not have accepted faults the test.
    struct Arena {
        base: *mut u8,
    }

    const ARENA: u32 = 1 << 20;
    const GUARD: usize = 1 << 20;

    // SAFETY: the arena is plain memory, shared with the tests' writer threads on purpose.
    unsafe impl Sync for Arena {}

    #[cfg(windows)]
    mod vm {
        use core::ffi::c_void;
        pub const MEM_COMMIT: u32 = 0x1000;
        pub const MEM_RESERVE: u32 = 0x2000;
        pub const MEM_RELEASE: u32 = 0x8000;
        pub const PAGE_NOACCESS: u32 = 0x01;
        pub const PAGE_READWRITE: u32 = 0x04;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            pub fn VirtualAlloc(a: *mut c_void, n: usize, ty: u32, prot: u32) -> *mut c_void;
            pub fn VirtualProtect(a: *mut c_void, n: usize, prot: u32, old: *mut u32) -> i32;
            pub fn VirtualFree(a: *mut c_void, n: usize, ty: u32) -> i32;
        }
    }

    #[cfg(windows)]
    impl Arena {
        fn new() -> Self {
            // SAFETY: a fresh committed region, all PAGE_NOACCESS; only its middle is opened.
            unsafe {
                let p = vm::VirtualAlloc(
                    std::ptr::null_mut(),
                    2 * GUARD + ARENA as usize,
                    vm::MEM_RESERVE | vm::MEM_COMMIT,
                    vm::PAGE_NOACCESS,
                );
                assert!(!p.is_null());
                let base = (p as *mut u8).add(GUARD);
                let mut old = 0;
                assert_ne!(
                    vm::VirtualProtect(base.cast(), ARENA as usize, vm::PAGE_READWRITE, &mut old),
                    0
                );
                Arena { base }
            }
        }
    }

    #[cfg(windows)]
    impl Drop for Arena {
        fn drop(&mut self) {
            // SAFETY: the region allocated in new().
            unsafe { vm::VirtualFree(self.base.sub(GUARD).cast(), 0, vm::MEM_RELEASE) };
        }
    }

    #[cfg(unix)]
    impl Arena {
        fn new() -> Self {
            // SAFETY: a fresh anonymous mapping; only its middle is made accessible.
            unsafe {
                let p = libc::mmap(
                    std::ptr::null_mut(),
                    2 * GUARD + ARENA as usize,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                );
                assert_ne!(p, libc::MAP_FAILED);
                let base = (p as *mut u8).add(GUARD);
                assert_eq!(
                    libc::mprotect(
                        base.cast(),
                        ARENA as usize,
                        libc::PROT_READ | libc::PROT_WRITE
                    ),
                    0
                );
                Arena { base }
            }
        }
    }

    impl Arena {
        fn put<T: Copy>(&self, addr: u32, v: T) {
            assert!(addr as usize + std::mem::size_of::<T>() <= ARENA as usize);
            // SAFETY: inside the arena.
            unsafe { std::ptr::write_unaligned(self.base.add(addr as usize) as *mut T, v) };
        }
        fn get<T: Copy>(&self, addr: u32) -> T {
            assert!(addr as usize + std::mem::size_of::<T>() <= ARENA as usize);
            // SAFETY: inside the arena.
            unsafe { std::ptr::read_unaligned(self.base.add(addr as usize) as *const T) }
        }
        fn atomic(&self, addr: u32) -> &std::sync::atomic::AtomicU32 {
            assert!(addr.is_multiple_of(4) && addr + 4 <= ARENA);
            // SAFETY: inside the arena, aligned.
            unsafe { &*(self.base.add(addr as usize) as *const std::sync::atomic::AtomicU32) }
        }
    }

    #[cfg(unix)]
    impl Drop for Arena {
        fn drop(&mut self) {
            // SAFETY: the mapping made in new().
            unsafe { libc::munmap(self.base.sub(GUARD).cast(), 2 * GUARD + ARENA as usize) };
        }
    }

    impl Mem32 for Arena {
        fn read(&self, addr: u32, dst: &mut [u8]) -> bool {
            if u64::from(addr) + dst.len() as u64 > u64::from(ARENA) {
                return false;
            }
            // SAFETY: inside the arena.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.base.add(addr as usize),
                    dst.as_mut_ptr(),
                    dst.len(),
                )
            };
            true
        }
        fn usable(&self, addr: u32, len: u32, _: bool) -> bool {
            assert!(len > 0, "empty range probed");
            assert!(
                u64::from(addr) + u64::from(len) <= ADDR_END,
                "range past 4 GiB reached the probe: {addr:#x}+{len:#x}"
            );
            addr >= 0x1000 && u64::from(addr) + u64::from(len) <= u64::from(ARENA)
        }
        fn host(&self, addr: u32) -> *mut u8 {
            // wrapping: an unchecked address would land in the guard region (or further) and
            // fault the test instead of being UB at the pointer arithmetic
            self.base.wrapping_add(addr as usize)
        }
    }

    const JOB: u32 = 0x1000;
    const SRCS: u32 = 0x2000;
    const OUT: u32 = 0x8000;
    const PCM: u32 = 0x10000;

    /// One s16 stereo voice of 64 frames at PCM (every sample 0x4000), mixing 32 frames.
    fn job_in(a: &Arena) {
        for i in 0..128 {
            a.put(PCM + i * 2, 0x4000i16);
        }
        a.put(
            SRCS,
            Src32 {
                mem: PCM,
                v: voice(KIND_S16, 2, 64, FLAG_LOOP),
            },
        );
        a.put(
            JOB,
            Job32 {
                magic: JOB_MAGIC,
                out: OUT,
                frames: 32,
                out_ch: 2,
                nsrc: 1,
                srcs: SRCS,
            },
        );
    }

    fn src_at(a: &Arena) -> Src32 {
        a.get(SRCS)
    }

    #[test]
    fn job32_through_mem_mixes_and_writes_state_back() {
        let a = Arena::new();
        job_in(&a);
        // SAFETY: the arena answers truthfully.
        assert_eq!(unsafe { run_job32_in(&a, JOB) }, JOB_OK);
        assert_eq!(a.get::<f32>(OUT), 0.5);
        assert_eq!(a.get::<f32>(OUT + 63 * 4), 0.5);
        assert_eq!(src_at(&a).v.frame, 32);
    }

    #[test]
    fn job32_staged_matches_direct_and_reuses_its_stage() {
        let (a, b) = (Arena::new(), Arena::new());
        job_in(&a);
        job_in(&b);
        // out is added to: its earlier contents survive the staging copy
        a.put(OUT, 0.25f32);
        b.put(OUT, 0.25f32);
        let mut st = Stage::default();
        for round in 1..=2u32 {
            // SAFETY: the arenas answer truthfully.
            assert_eq!(unsafe { run_job32_staged_in(&a, JOB, &mut st) }, JOB_OK);
            // SAFETY: as above.
            assert_eq!(unsafe { run_job32_in(&b, JOB) }, JOB_OK);
            assert!((0..64).all(|i| a.get::<f32>(OUT + i * 4) == b.get::<f32>(OUT + i * 4)));
            assert_eq!(src_at(&a).v, src_at(&b).v);
            assert_eq!(src_at(&a).v.frame, (32 * round) % 64);
        }
        assert_eq!(a.get::<f32>(OUT), 1.25);
        // a refused job leaves the guest untouched on the staged path too
        a.put(SRCS, 0x0080_0000u32);
        let before = (src_at(&a).v, a.get::<f32>(OUT));
        assert_eq!(
            // SAFETY: the arena answers truthfully.
            unsafe { run_job32_staged_in(&a, JOB, &mut st) },
            JOB_INVALID
        );
        assert_eq!((src_at(&a).v, a.get::<f32>(OUT)), before);
    }

    /// Runs a job expected to be refused: nothing in out or the voice changes.
    fn refused(a: &Arena) {
        let before = src_at(a).v;
        // SAFETY: the arena answers truthfully.
        assert_eq!(unsafe { run_job32_in(a, JOB) }, JOB_INVALID);
        assert_eq!(src_at(a).v, before);
        assert!((0..64).all(|i| a.get::<f32>(OUT + i * 4) == 0.0));
    }

    #[test]
    fn job32_out_of_range_guest_pointers_are_refused() {
        let a = Arena::new();
        // a voice buffer past the mapped arena (inside the 32-bit space)
        job_in(&a);
        a.put(SRCS, 0x0080_0000u32);
        refused(&a);
        // a buffer running off the arena's end
        a.put(SRCS, ARENA - 16);
        refused(&a);
        // out and the voice array unmapped, the job itself unmapped or null
        job_in(&a);
        a.put(JOB + 4, ARENA + 0x1000);
        refused(&a);
        job_in(&a);
        a.put(JOB + 20, 0x10u32);
        refused(&a);
        job_in(&a);
        // SAFETY: as above.
        assert_eq!(unsafe { run_job32_in(&a, 0x0090_0000) }, JOB_INVALID);
        // SAFETY: as above.
        assert_eq!(unsafe { run_job32_in(&a, 0) }, JOB_INVALID);
        // out misaligned, out overlapping the voice array, a buffer overlapping out
        a.put(JOB + 4, OUT + 2);
        refused(&a);
        a.put(JOB + 4, SRCS + 0x100);
        // SAFETY: as above.
        assert_eq!(unsafe { run_job32_in(&a, JOB) }, JOB_INVALID);
        job_in(&a);
        a.put(SRCS, OUT + 64);
        refused(&a);
    }

    #[test]
    fn job32_ranges_past_4gib_never_reach_memory() {
        let a = Arena::new();
        // the voice's buffer starts below 4 GiB and ends above it (buf_frames * block = 256 KiB)
        job_in(&a);
        a.put(SRCS, 0xffff_0000u32);
        a.put(SRCS + 4, 0x1_0000u32); // buf_frames
        refused(&a);
        // out ending past 4 GiB (32 frames x 2 x 4 bytes from 4 GiB - 16)
        job_in(&a);
        a.put(JOB + 4, 0xffff_fff0u32);
        refused(&a);
        // the voice array ending past 4 GiB
        job_in(&a);
        a.put(JOB + 20, 0xffff_ff00u32);
        refused(&a);
        // the job header itself at the top
        // SAFETY: as above.
        assert_eq!(unsafe { run_job32_in(&a, 0xffff_fff8) }, JOB_INVALID);
        // the largest buffer a voice may describe, at the top of the space: refused before any probe
        job_in(&a);
        let mut s = src_at(&a);
        s.mem = 0x8000_0000;
        s.v.buf_frames = 0x1000_0000;
        s.v.block = 15;
        a.put(SRCS, s);
        refused(&a);
    }

    #[test]
    fn job32_concurrent_modification_never_faults() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let a = Arena::new();
        job_in(&a);
        // a second voice, so a modification can land between its check and its use
        let s0 = src_at(&a);
        a.put(SRCS + SRC_BYTES, s0);
        a.put(JOB + 16, 2u32);
        let stop = AtomicBool::new(false);
        // fields of the voices the writer flips between valid and hostile values
        let mem0 = a.atomic(SRCS);
        let frames1 = a.atomic(SRCS + SRC_BYTES + 4);
        let block1 = a.atomic(SRCS + SRC_BYTES + 8);
        let inch0 = a.atomic(SRCS + 4 + 12);
        let mut ok = 0u32;
        std::thread::scope(|t| {
            t.spawn(|| {
                let mut i = 0u32;
                while !stop.load(Ordering::Relaxed) {
                    i = i.wrapping_add(1);
                    let bad = i & 1 != 0;
                    // a buffer running into the guard region, a huge one, a frame wider than
                    // its block
                    mem0.store(if bad { ARENA - 64 } else { PCM }, Ordering::Relaxed);
                    frames1.store(if bad { 0x0010_0000 } else { 64 }, Ordering::Relaxed);
                    block1.store(if bad { 0x100 } else { 4 }, Ordering::Relaxed);
                    inch0.store(if bad { 8 } else { 2 }, Ordering::Relaxed);
                    std::hint::spin_loop();
                }
            });
            for _ in 0..20_000 {
                // SAFETY: the arena answers truthfully; a stray access faults the test.
                if unsafe { run_job32_in(&a, JOB) } == JOB_OK {
                    ok += 1;
                }
            }
            stop.store(true, Ordering::Relaxed);
        });
        // fault-free is the point; how many jobs met a consistent voice array is timing
        eprintln!("{ok} of 20000 jobs ran");
    }
}
