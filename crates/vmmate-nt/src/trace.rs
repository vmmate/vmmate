// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The system-call A/B tracer (`VMMATE_NT_TRACE=<dir>`): every system call's id, arguments,
//! result and time, per thread, in a compact binary file per process, read and diffed by
//! scripts/nt-trace.py (e.g. the native engine against vmm7 for the same app).
//!
//! Like the counters it writes into a sparse shared mapping: each thread fills its own 64 KiB
//! chunks (claimed with one atomic add), records are plain stores, and the chunk's fill level is
//! published with a release store after each record, so a reader (or a crash) sees only whole
//! records. When the file is full, records are dropped and counted.
//!
//! Layout (little endian; version 1):
//!
//! | offset | contents |
//! |---|---|
//! | 0 | magic `VMMNTTR1`, u32 version, u32 pid, u32 chunk_size, u32 chunks, u32 next_chunk, u32 names_off, u32 names_size, u32 chunks_off, u32 timebase numer, u32 timebase denom, u64 t0 (mach ticks), u64 dropped records |
//! | 256 | image name |
//! | 4096 | names area (shm.rs) |
//! | chunks_off | chunks: header (u32 magic `NTCH`, u32 sequence in thread, u64 thread id, u32 bytes used incl. header, u32 0, u64 0), then records |
//!
//! Records (8-byte words): word 0 = kind (bits 0-7: 1 enter, 2 exit) | argument count (8-15) |
//! id (16-31) | depth (32-63); word 1 = mach ticks; enter: the arguments; exit: the result.
//! Arguments are the dispatcher's 8-byte slots (on arm64, slots past the eighth follow the Apple
//! ABI repack of patches-arm64/0002 for calls that need it). `NtDelayExecution` has one word more,
//! its timeout's value (100 ns units, negative: relative), read from the caller's pointer
//! (YIELD-PARK; scripts/nt-trace.py `yields`).

use crate::shm::{self, Mapping};
use crate::thread;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const MAGIC: &[u8; 8] = b"VMMNTTR1";
pub const CHUNK: usize = 64 * 1024;
const CHUNK_HDR: usize = 32;
const CHUNK_MAGIC: u32 = u32::from_le_bytes(*b"NTCH");
pub const KIND_ENTER: u64 = 1;
pub const KIND_EXIT: u64 = 2;
/// Arguments recorded per call (Wine's widest system call has 17).
pub const MAX_ARGS: usize = 17;

const NAMES_OFF: usize = shm::PAGE;
const CHUNKS_OFF: usize = NAMES_OFF + shm::NAMES_SIZE;
const NEXT_OFF: usize = 24;
const DROPPED_OFF: usize = 56;

static FILE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static SIZE: AtomicUsize = AtomicUsize::new(0);
static CHUNKS: AtomicU32 = AtomicU32::new(0);
/// `NtDelayExecution`'s id, from its name ([`name`]).
static DELAY_ID: AtomicU32 = AtomicU32::new(u32::MAX);

pub fn enabled() -> bool {
    !FILE.load(Ordering::Relaxed).is_null()
}

fn mapping() -> Option<Mapping> {
    let p = FILE.load(Ordering::Acquire);
    (!p.is_null()).then(|| Mapping {
        base: p,
        size: SIZE.load(Ordering::Relaxed),
    })
}

/// Creates the process's trace file of at most `mb` MiB (sparse).
pub fn open(dir: &[u8], mb: u32) -> bool {
    let chunks = ((mb as usize) << 20) / CHUNK;
    let size = CHUNKS_OFF + chunks * CHUNK;
    let Some(m) = shm::create(dir, b"nttrace", size) else {
        return false;
    };
    let tb = crate::mach::timebase();
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() } as u32;
    let t0 = crate::mach::now();
    let mut h = [0u8; 64];
    h[..8].copy_from_slice(MAGIC);
    let words = [
        1u32,
        pid,
        CHUNK as u32,
        chunks as u32,
        0,
        NAMES_OFF as u32,
        shm::NAMES_SIZE as u32,
        CHUNKS_OFF as u32,
        tb.numer,
        tb.denom,
    ];
    for (i, w) in words.iter().enumerate() {
        h[8 + 4 * i..12 + 4 * i].copy_from_slice(&w.to_le_bytes());
    }
    h[48..56].copy_from_slice(&t0.to_le_bytes());
    // SAFETY: fresh mapping.
    unsafe { m.write(0, &h) };
    SIZE.store(size, Ordering::Relaxed);
    CHUNKS.store(chunks as u32, Ordering::Relaxed);
    FILE.store(m.base, Ordering::Release);
    true
}

pub fn name(id: u32, name: &[u8]) {
    if name == b"NtDelayExecution" {
        DELAY_ID.store(id, Ordering::Relaxed);
    }
    if let Some(m) = mapping() {
        // SAFETY: the file has a names area at NAMES_OFF.
        unsafe { shm::add_name(&m, NAMES_OFF, id, name) };
    }
}

pub fn set_image(name: &[u8]) {
    if let Some(m) = mapping() {
        let n = name.len().min(shm::IMAGE_LEN - 1);
        // SAFETY: within the header; written once at start.
        unsafe { m.write(shm::IMAGE_OFF, &name[..n]) };
    }
}

fn dropped(m: &Mapping) {
    // SAFETY: the header's dropped counter, 8-aligned.
    unsafe { (*(m.base.add(DROPPED_OFF) as *const AtomicU64)).fetch_add(1, Ordering::Relaxed) };
}

/// A record of a thread without per-thread state (more live threads than `thread::SLOTS`): counted
/// as dropped.
#[cold]
pub fn drop_record() {
    if let Some(m) = mapping() {
        dropped(&m);
    }
}

/// Room for `bytes` in the thread's chunk: returns the offset to write at.
fn reserve(m: &Mapping, t: &mut thread::Inner, bytes: usize) -> Option<usize> {
    if t.chunk != 0 && t.chunk_used as usize + bytes <= CHUNK {
        return Some(CHUNKS_OFF + (t.chunk as usize - 1) * CHUNK + t.chunk_used as usize);
    }
    // SAFETY: the header's next-chunk counter.
    let next = unsafe { m.u32_at(NEXT_OFF) };
    let c = next.fetch_add(1, Ordering::Relaxed);
    if c >= CHUNKS.load(Ordering::Relaxed) {
        next.fetch_sub(1, Ordering::Relaxed);
        t.chunk = 0;
        return None;
    }
    t.chunk = c + 1;
    t.chunk_seq += 1;
    let base = CHUNKS_OFF + c as usize * CHUNK;
    let mut h = [0u8; CHUNK_HDR];
    h[..4].copy_from_slice(&CHUNK_MAGIC.to_le_bytes());
    h[4..8].copy_from_slice(&t.chunk_seq.to_le_bytes());
    h[8..16].copy_from_slice(&t.tid.to_le_bytes());
    h[16..20].copy_from_slice(&(CHUNK_HDR as u32).to_le_bytes());
    // SAFETY: this chunk was claimed by the fetch_add above.
    unsafe { m.write(base, &h) };
    t.chunk_used = CHUNK_HDR as u32;
    Some(base + CHUNK_HDR)
}

fn commit(m: &Mapping, t: &mut thread::Inner, bytes: usize) {
    t.chunk_used += bytes as u32;
    let base = CHUNKS_OFF + (t.chunk as usize - 1) * CHUNK;
    // SAFETY: the chunk header's fill level.
    unsafe { m.u32_at(base + 16) }.store(t.chunk_used, Ordering::Release);
}

fn record(t: &mut thread::Inner, w0: u64, rest: &[u64]) {
    let Some(m) = mapping() else { return };
    let bytes = 16 + rest.len() * 8;
    let Some(off) = reserve(&m, t, bytes) else {
        dropped(&m);
        return;
    };
    let now = crate::mach::now();
    let mut buf = [0u64; 3 + MAX_ARGS];
    buf[0] = w0;
    buf[1] = now;
    buf[2..2 + rest.len()].copy_from_slice(rest);
    // SAFETY: `reserve` returned room for `bytes` in this thread's chunk.
    unsafe {
        m.write(
            off,
            core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), bytes),
        )
    };
    commit(&m, t, bytes);
}

/// Entry of system call `id` with `args` (the dispatcher's argument slots).
pub fn enter(t: &mut thread::Inner, id: u32, depth: u32, args: &[u64]) {
    let mut a = [0u64; MAX_ARGS + 1];
    let n = words(id, DELAY_ID.load(Ordering::Relaxed), args, &mut a);
    record(
        t,
        KIND_ENTER | (n as u64) << 8 | ((id as u64) & 0xffff) << 16 | (depth as u64) << 32,
        &a[..n],
    );
}

/// An enter record's words: the argument slots, and for `NtDelayExecution` (`delay_id`) with a
/// timeout pointer its value after them (the call reads the same pointer next).
fn words(id: u32, delay_id: u32, args: &[u64], out: &mut [u64; MAX_ARGS + 1]) -> usize {
    let n = args.len().min(MAX_ARGS);
    out[..n].copy_from_slice(&args[..n]);
    if id != delay_id || n != 2 || args[1] == 0 {
        return n;
    }
    // (through the kernel: an unmapped pointer fails the read here and faults in the call, not
    // in this hook; row 128 T1)
    let mut b = [0u8; 8];
    if !crate::appname::kernel_read(args[1] as usize, &mut b) {
        return n;
    }
    out[2] = u64::from_le_bytes(b);
    3
}

/// Return of system call `id` with its result.
pub fn exit(t: &mut thread::Inner, id: u32, depth: u32, ret: u64) {
    record(
        t,
        KIND_EXIT | ((id as u64) & 0xffff) << 16 | (depth as u64) << 32,
        &[ret],
    );
}

/// The thread's current chunk is left as is (its fill level is already published).
pub fn release(t: &mut thread::Inner) {
    t.chunk = 0;
    t.chunk_used = 0;
}

#[cfg(test)]
mod tests {
    use super::{MAX_ARGS, words};

    /// NtDelayExecution's record carries its timeout's value; other calls and a null timeout keep
    /// their slots only.
    #[test]
    fn delay_records_carry_the_timeout() {
        let t: i64 = -10_000;
        let mut out = [0u64; MAX_ARGS + 1];
        let args = [0, &t as *const i64 as u64];
        assert_eq!(words(7, 7, &args, &mut out), 3);
        assert_eq!(out[2] as i64, -10_000);
        assert_eq!(words(8, 7, &args, &mut out), 2);
        assert_eq!(words(7, 7, &[1, 0], &mut out), 2);
        assert_eq!(
            words(7, 7, &[0, 0x10], &mut out),
            2,
            "an unmapped timeout: no word"
        );
        let many = [5u64; MAX_ARGS + 3];
        assert_eq!(words(9, 7, &many, &mut out), MAX_ARGS);
    }
}
