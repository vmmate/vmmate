// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ndll-wine/LICENSE)
//! `vmmate-ndll-wine`: native fast paths for i386 system-DLL exports whose state is shared with
//! Wine's own x86 code, so they must follow Wine's data layout and wake-up protocol exactly
//! (docs/designs/native-dlls.md, increments N0/N1; these live in this
//! LGPL dynamic library, not in our own GPL emulator).
//!
//! VMMate's emulator (`xtajit.so`, GPL-3.0-or-later) loads this library at run time
//! (`vmmate_ndll_wine.so` beside it), reads [`vmm_ndll_exports`], binds those exports of the
//! guest's i386 images by address, and calls [`vmm_ndll_call`] when guest code reaches one. A
//! handler either completes the call (result, stdcall pop), tail-calls another export, or
//! *declines* before changing any state; the guest then runs Wine's x86 code for the call.
//! Declining keeps native and emulated users of one lock compatible: every path that would wait
//! or wake (contention) stays Wine's.
//!
//! The protocol facts used here (observed in the engine's Wine build):
//! - `RTL_CRITICAL_SECTION` (Windows' public i386 layout): `LockCount` +4 (-1 = free, n >= 0 =
//!   owned with n waiters), `RecursionCount` +8, `OwningThread` +0xc (thread id),
//!   `LockSemaphore` +0x10, `SpinCount` +0x14. Leave wakes a waiter when its decrement of
//!   `LockCount` leaves it >= 0; that path is Wine's.
//! - Wine's SRW word (4 bytes): low half = 2 x exclusive waiters | 1 when held exclusive; high
//!   half = owners. Exclusive waiters sleep on the high half's address, shared waiters on the
//!   word; releases wake through `RtlWakeAddressSingle`/`RtlWakeAddressAll`, which stay Wine's
//!   (a tail call), because the word does not record shared sleepers.
//! - Wine's fiber-local storage (N5; Wine's ntdll `thread.c` and kernelbase `thread.c`, read for
//!   this): TEB32 `FlsSlots` (+0xfb4) points at Wine's `TEB_FLS_DATA` (a `LIST_ENTRY`, then 8
//!   chunk pointers); chunk `c` holds the `0x10 << c` indices from `0x10 * ((1 << c) - 1)` on,
//!   index `i` of a chunk at slot `i + 1`; a missing chunk reads NULL; indices 1..0xff0 are
//!   valid. kernelbase's `FlsGetValue` clears the last error (TEB32 +0x34) when it succeeds.
//!
//! Addresses are host addresses: a WoW64 guest's pointers are host pointers on the entitled
//! engine; the emulator zero-extends them.

use std::ffi::c_char;
use std::sync::atomic::{AtomicU32, Ordering};

/// Version of the C ABI below; the emulator refuses another.
pub const ABI_VERSION: u32 = 1;

/// Outcomes of [`vmm_ndll_call`].
pub const NDLL_RETURN: u32 = 0;
pub const NDLL_DECLINE: u32 = 1;
pub const NDLL_TAIL: u32 = 2;

/// One export this library implements.
#[repr(C)]
pub struct NdllExport {
    /// module and export name, NUL-terminated ASCII (module lower case)
    pub module: *const c_char,
    pub name: *const c_char,
    /// handler id passed to [`vmm_ndll_call`]
    pub id: u32,
    /// exports of the same module whose addresses the handler needs (tail calls), or null
    pub aux: [*const c_char; 2],
}

// SAFETY: the table points at static strings only.
unsafe impl Sync for NdllExport {}

/// One call. In: the first four 32-bit stack arguments (zero-extended), the 32-bit TEB, the
/// resolved `aux` addresses. Out: what the emulator does next.
#[repr(C)]
#[derive(Default, Debug)]
pub struct NdllCall {
    pub args: [u64; 4],
    pub teb32: u64,
    pub aux: [u64; 2],
    /// NDLL_RETURN: EAX, and the argument bytes the callee pops after the return address
    pub eax: u32,
    pub pop: u32,
    /// NDLL_TAIL: continue at `target` with argument slot 0 replaced by `arg0`
    pub target: u64,
    pub arg0: u64,
}

const CS_ENTER: u32 = 1;
const CS_LEAVE: u32 = 2;
const CS_TRY: u32 = 3;
const SRW_ACQ_EX: u32 = 4;
const SRW_ACQ_SH: u32 = 5;
const SRW_REL_EX: u32 = 6;
const SRW_REL_SH: u32 = 7;
const SRW_TRY_EX: u32 = 8;
const SRW_TRY_SH: u32 = 9;
const SRW_INIT: u32 = 10;
const FLS_GET: u32 = 11;

macro_rules! c {
    ($s:literal) => {
        concat!($s, "\0").as_ptr() as *const c_char
    };
}

const NONE: [*const c_char; 2] = [std::ptr::null(), std::ptr::null()];
const WAKE: [*const c_char; 2] = [c!("RtlWakeAddressSingle"), c!("RtlWakeAddressAll")];

const fn ntdll(name: *const c_char, id: u32, aux: [*const c_char; 2]) -> NdllExport {
    NdllExport {
        module: c!("ntdll.dll"),
        name,
        id,
        aux,
    }
}

const fn export(module: *const c_char, name: *const c_char, id: u32) -> NdllExport {
    NdllExport {
        module,
        name,
        id,
        aux: NONE,
    }
}

static EXPORTS: [NdllExport; 12] = [
    ntdll(c!("RtlEnterCriticalSection"), CS_ENTER, NONE),
    ntdll(c!("RtlLeaveCriticalSection"), CS_LEAVE, NONE),
    ntdll(c!("RtlTryEnterCriticalSection"), CS_TRY, NONE),
    ntdll(c!("RtlAcquireSRWLockExclusive"), SRW_ACQ_EX, NONE),
    ntdll(c!("RtlAcquireSRWLockShared"), SRW_ACQ_SH, NONE),
    ntdll(c!("RtlReleaseSRWLockExclusive"), SRW_REL_EX, WAKE),
    ntdll(c!("RtlReleaseSRWLockShared"), SRW_REL_SH, WAKE),
    ntdll(c!("RtlTryAcquireSRWLockExclusive"), SRW_TRY_EX, NONE),
    ntdll(c!("RtlTryAcquireSRWLockShared"), SRW_TRY_SH, NONE),
    ntdll(c!("RtlInitializeSRWLock"), SRW_INIT, NONE),
    // kernel32's is Wine's import thunk into kernelbase's
    export(c!("kernelbase.dll"), c!("FlsGetValue"), FLS_GET),
    export(c!("kernel32.dll"), c!("FlsGetValue"), FLS_GET),
];

/// The ABI version ([`ABI_VERSION`]).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ndll_abi() -> u32 {
    ABI_VERSION
}

/// The exports this library implements.
///
/// # Safety
/// `count` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ndll_exports(count: *mut u32) -> *const NdllExport {
    // SAFETY: caller's contract.
    unsafe { *count = EXPORTS.len() as u32 };
    EXPORTS.as_ptr()
}

/// Run handler `id` for the guest call described by `call`.
///
/// # Safety
/// `call` is valid; `call.teb32` points at the guest's 32-bit TEB; the lock the guest passed is
/// mapped (as the x86 code would dereference it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ndll_call(id: u32, call: *mut NdllCall) -> u32 {
    // SAFETY: caller's contract.
    unsafe { dispatch(id, &mut *call) }
}

unsafe fn rd32(a: u64) -> u32 {
    // SAFETY: caller's contract (mapped guest memory).
    unsafe { std::ptr::read_unaligned(a as usize as *const u32) }
}
unsafe fn wr32(a: u64, v: u32) {
    // SAFETY: caller's contract.
    unsafe { std::ptr::write_unaligned(a as usize as *mut u32, v) }
}
unsafe fn atomic<'a>(a: u64) -> &'a AtomicU32 {
    // SAFETY: caller's contract; 4-byte aligned (checked by `dispatch`).
    unsafe { AtomicU32::from_ptr(a as usize as *mut u32) }
}

fn ret(c: &mut NdllCall, eax: u32, pop: u32) -> u32 {
    c.eax = eax;
    c.pop = pop;
    NDLL_RETURN
}

fn tail(c: &mut NdllCall, target: u64, arg0: u64) -> u32 {
    c.target = target;
    c.arg0 = arg0;
    NDLL_TAIL
}

/// # Safety
/// As [`vmm_ndll_call`].
unsafe fn dispatch(id: u32, c: &mut NdllCall) -> u32 {
    if id == FLS_GET {
        // SAFETY: caller's contract (the TEB and Wine's FLS data are mapped).
        return unsafe { fls_get(c) };
    }
    let a0 = c.args[0];
    if a0 & 3 != 0 || a0 == 0 {
        // misaligned or null lock: Wine's code decides what happens
        return NDLL_DECLINE;
    }
    // SAFETY: in all arms `a0` is non-null and 4-aligned (checked just above); that the guest's lock
    // at `a0` is mapped is vmm_ndll_call's contract (an unmapped one faults as in Wine's own code).
    unsafe {
        match id {
            CS_ENTER | CS_TRY => {
                let lock = atomic(a0 + 4);
                let me = rd32(c.teb32 + 0x24); // TEB32.ClientId.UniqueThread
                let ok = if id == CS_TRY { 1 } else { 0 };
                if lock
                    .compare_exchange(u32::MAX, 0, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    wr32(a0 + 0xc, me);
                    wr32(a0 + 8, 1);
                    ret(c, ok, 4)
                } else if rd32(a0 + 0xc) == me {
                    // recursion: only the owner changes these fields
                    lock.fetch_add(1, Ordering::AcqRel);
                    wr32(a0 + 8, rd32(a0 + 8).wrapping_add(1));
                    ret(c, ok, 4)
                } else if id == CS_TRY {
                    ret(c, 0, 4)
                } else {
                    // contended: Wine's spin and wait
                    NDLL_DECLINE
                }
            }
            CS_LEAVE => {
                let lock = atomic(a0 + 4);
                let rec = rd32(a0 + 8) as i32;
                if rec > 1 {
                    wr32(a0 + 8, (rec - 1) as u32);
                    lock.fetch_sub(1, Ordering::AcqRel);
                    return ret(c, 0, 4);
                }
                if rec != 1 || lock.load(Ordering::Acquire) != 0 {
                    // a waiter to wake, or a misuse Wine reports
                    return NDLL_DECLINE;
                }
                let owner = rd32(a0 + 0xc);
                wr32(a0 + 0xc, 0);
                wr32(a0 + 8, 0);
                if lock
                    .compare_exchange(0, u32::MAX, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    ret(c, 0, 4)
                } else {
                    // a waiter arrived meanwhile: the lock is still ours; Wine's code releases
                    // it and wakes the waiter
                    wr32(a0 + 8, 1);
                    wr32(a0 + 0xc, owner);
                    NDLL_DECLINE
                }
            }
            SRW_INIT => {
                wr32(a0, 0);
                ret(c, 0, 4)
            }
            SRW_ACQ_EX => {
                if atomic(a0)
                    .compare_exchange(0, 0x0001_0001, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    ret(c, 0, 4)
                } else {
                    NDLL_DECLINE
                }
            }
            SRW_ACQ_SH | SRW_TRY_SH => {
                let w = atomic(a0);
                let mut old = w.load(Ordering::Acquire);
                loop {
                    if old & 0xffff != 0 {
                        // held exclusive, or exclusive waiters queued
                        return if id == SRW_TRY_SH {
                            ret(c, 0, 4)
                        } else {
                            NDLL_DECLINE
                        };
                    }
                    if old >> 16 == 0xffff {
                        return NDLL_DECLINE;
                    }
                    match w.compare_exchange_weak(
                        old,
                        old + 0x1_0000,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return ret(c, 1, 4),
                        Err(v) => old = v,
                    }
                }
            }
            SRW_TRY_EX => {
                let w = atomic(a0);
                let mut old = w.load(Ordering::Acquire);
                loop {
                    if old >> 16 != 0 {
                        return ret(c, 0, 4);
                    }
                    match w.compare_exchange_weak(
                        old,
                        (old & 0xffff) | 1 | 0x1_0000,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => return ret(c, 1, 4),
                        Err(v) => old = v,
                    }
                }
            }
            SRW_REL_EX | SRW_REL_SH => {
                let (single, all) = (c.aux[0], c.aux[1]);
                if single == 0 || all == 0 {
                    return NDLL_DECLINE;
                }
                let w = atomic(a0);
                let mut old = w.load(Ordering::Acquire);
                loop {
                    let misuse = if id == SRW_REL_EX {
                        old & 1 == 0
                    } else {
                        old & 1 != 0 || old >> 16 == 0
                    };
                    if misuse {
                        // Wine logs it
                        return NDLL_DECLINE;
                    }
                    let new = if id == SRW_REL_EX {
                        old & 0xfffe
                    } else {
                        old - 0x1_0000
                    };
                    match w.compare_exchange_weak(old, new, Ordering::AcqRel, Ordering::Acquire) {
                        Ok(_) => {
                            // the wake-up stays Wine's (its address-wait queues)
                            return if id == SRW_REL_EX {
                                if new & 0xffff != 0 {
                                    tail(c, single, a0 + 2)
                                } else {
                                    tail(c, all, a0)
                                }
                            } else if new >> 16 == 0 {
                                tail(c, single, a0 + 2)
                            } else {
                                ret(c, 0, 4)
                            };
                        }
                        Err(v) => old = v,
                    }
                }
            }
            _ => NDLL_DECLINE,
        }
    }
}

/// Wine's FLS chunk of index `i` (1..0xff0) and the slot within the chunk's array.
fn fls_slot(i: u32) -> (u32, u32) {
    let chunk = 31 - (i / 0x10 + 1).leading_zeros();
    (chunk, i - 0x10 * ((1 << chunk) - 1) + 1)
}

/// `PVOID FlsGetValue(DWORD index)` (stdcall, kernelbase): the value, the last error cleared;
/// an invalid index or a thread without FLS data declines (Wine's code sets the error).
///
/// # Safety
/// `c.teb32` is the thread's 32-bit TEB.
unsafe fn fls_get(c: &mut NdllCall) -> u32 {
    let i = c.args[0];
    if i == 0 || i >= 0xff0 {
        return NDLL_DECLINE;
    }
    // SAFETY: all reads are of the TEB and Wine's FLS data, mapped while the thread runs.
    unsafe {
        let fls = rd32(c.teb32 + 0xfb4) as u64;
        if fls == 0 {
            return NDLL_DECLINE;
        }
        let (chunk, slot) = fls_slot(i as u32);
        let data = rd32(fls + 8 + 4 * chunk as u64) as u64;
        let v = if data == 0 {
            0
        } else {
            rd32(data + 4 * slot as u64)
        };
        wr32(c.teb32 + 0x34, 0);
        ret(c, v, 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One call as the emulator makes it, on a fake TEB holding thread id `tid`.
    fn call(tid: u32, id: u32, lock: u64, aux: [u64; 2]) -> (u32, NdllCall) {
        let mut teb = [0u32; 16];
        teb[0x24 / 4] = tid;
        let mut c = NdllCall {
            args: [lock, 0, 0, 0],
            teb32: teb.as_ptr() as u64,
            aux,
            ..Default::default()
        };
        // SAFETY: `lock` points at a live test object, `teb` at our array.
        let r = unsafe { vmm_ndll_call(id, &mut c) };
        (r, c)
    }

    #[repr(C, align(8))]
    struct Cs {
        debug: u32,
        lock: i32,
        rec: u32,
        owner: u32,
        sem: u32,
        spin: u32,
    }

    #[test]
    fn critical_section_protocol() {
        let cs = Box::into_raw(Box::new(Cs {
            debug: 0,
            lock: -1,
            rec: 0,
            owner: 0,
            sem: 0,
            spin: 0,
        }));
        let p = cs as u64;
        // SAFETY: plain reads of the leaked box `cs`, alive for the whole single-threaded test.
        let state = move || unsafe { ((*cs).lock, (*cs).rec, (*cs).owner) };
        assert_eq!(call(7, CS_ENTER, p, [0; 2]).0, NDLL_RETURN);
        assert_eq!(state(), (0, 1, 7));
        let (r, c) = call(7, CS_TRY, p, [0; 2]);
        assert_eq!((r, c.eax, c.pop), (NDLL_RETURN, 1, 4));
        assert_eq!(state(), (1, 2, 7));
        assert_eq!(call(7, CS_LEAVE, p, [0; 2]).0, NDLL_RETURN);
        assert_eq!(state(), (0, 1, 7));
        assert_eq!(call(7, CS_LEAVE, p, [0; 2]).0, NDLL_RETURN);
        assert_eq!(state(), (-1, 0, 0));
        // another thread owns it: enter declines, try fails, nothing changes
        assert_eq!(call(9, CS_ENTER, p, [0; 2]).0, NDLL_RETURN);
        assert_eq!(call(7, CS_ENTER, p, [0; 2]).0, NDLL_DECLINE);
        let (r, c) = call(7, CS_TRY, p, [0; 2]);
        assert_eq!((r, c.eax), (NDLL_RETURN, 0));
        assert_eq!(state(), (0, 1, 9));
        // a waiter counted in LockCount: leave declines without touching anything
        // SAFETY: as above.
        unsafe { (*cs).lock = 1 };
        assert_eq!(call(9, CS_LEAVE, p, [0; 2]).0, NDLL_DECLINE);
        assert_eq!(state(), (1, 1, 9));
        // misaligned: declined
        assert_eq!(call(9, CS_ENTER, p + 2, [0; 2]).0, NDLL_DECLINE);
        // SAFETY: allocated above.
        drop(unsafe { Box::from_raw(cs) });
    }

    #[test]
    fn srw_protocol() {
        let w = Box::new(AtomicU32::new(0));
        let p = &*w as *const AtomicU32 as u64;
        let aux = [0x1000, 0x2000];
        assert_eq!(call(1, SRW_ACQ_EX, p, aux).0, NDLL_RETURN);
        assert_eq!(w.load(Ordering::Relaxed), 0x0001_0001);
        assert_eq!(call(1, SRW_TRY_EX, p, aux).1.eax, 0);
        assert_eq!(call(1, SRW_TRY_SH, p, aux).1.eax, 0);
        assert_eq!(call(1, SRW_ACQ_SH, p, aux).0, NDLL_DECLINE);
        // release with no exclusive waiter: wake all on the word
        let (r, c) = call(1, SRW_REL_EX, p, aux);
        assert_eq!((r, c.target, c.arg0), (NDLL_TAIL, 0x2000, p));
        assert_eq!(w.load(Ordering::Relaxed), 0);
        // two shared owners; the last release wakes one exclusive waiter on the owners half
        assert_eq!(call(1, SRW_ACQ_SH, p, aux).1.eax, 1);
        assert_eq!(call(1, SRW_TRY_SH, p, aux).1.eax, 1);
        assert_eq!(w.load(Ordering::Relaxed), 0x0002_0000);
        assert_eq!(call(1, SRW_REL_SH, p, aux).0, NDLL_RETURN);
        let (r, c) = call(1, SRW_REL_SH, p, aux);
        assert_eq!((r, c.target, c.arg0), (NDLL_TAIL, 0x1000, p + 2));
        // exclusive release with one queued exclusive waiter (2 in the low half)
        w.store(0x0001_0003, Ordering::Relaxed);
        let (r, c) = call(1, SRW_REL_EX, p, aux);
        assert_eq!(
            (r, c.target, w.load(Ordering::Relaxed)),
            (NDLL_TAIL, 0x1000, 0x0002)
        );
        // misuse: releasing an unowned lock is Wine's to report
        w.store(0, Ordering::Relaxed);
        assert_eq!(call(1, SRW_REL_EX, p, aux).0, NDLL_DECLINE);
        // no wake addresses resolved: the release is Wine's
        w.store(0x0001_0001, Ordering::Relaxed);
        assert_eq!(call(1, SRW_REL_EX, p, [0; 2]).0, NDLL_DECLINE);
        assert_eq!(w.load(Ordering::Relaxed), 0x0001_0001);
    }

    #[test]
    fn abi() {
        let mut n = 0;
        // SAFETY: `n` is writable.
        let t = unsafe { vmm_ndll_exports(&mut n) };
        assert_eq!(n, 12);
        assert!(!t.is_null());
        assert_eq!(vmm_ndll_abi(), ABI_VERSION);
        // the emulator mirrors this layout (crates/vmmate-xtajit/src/ndll.rs)
        assert_eq!(std::mem::size_of::<NdllCall>(), 80);
        assert_eq!(std::mem::size_of::<NdllExport>(), 40);
    }

    /// Wine's chunk walk (`fls_chunk_index_from_index`) against the closed form, and the
    /// declines (end to end on the engine: ndll_bench's FLS checks, kernel32:fiber).
    #[test]
    fn fls_chunks_and_declines() {
        for i in 1..0xff0u32 {
            let (mut chunk, mut idx) = (0, i);
            while idx >= 0x10 << chunk {
                idx -= 0x10 << chunk;
                chunk += 1;
            }
            assert_eq!(fls_slot(i), (chunk, idx + 1), "index {i}");
        }
        assert_eq!(fls_slot(0xfef).0, 7);
        let teb = vec![0u32; 0x1000];
        for i in [0u64, 0xff0, 5] {
            let mut c = NdllCall {
                args: [i, 0, 0, 0],
                teb32: teb.as_ptr() as u64,
                ..Default::default()
            };
            // SAFETY: a zeroed fake TEB (no FLS data: every index declines).
            assert_eq!(unsafe { vmm_ndll_call(FLS_GET, &mut c) }, NDLL_DECLINE);
        }
    }
}
