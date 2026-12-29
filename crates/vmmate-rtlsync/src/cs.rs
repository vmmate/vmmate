// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! Critical sections: Windows' public `RTL_CRITICAL_SECTION` layout (native pointer width) and the
//! protocol of Wine 11's dlls/ntdll/sync.c, so Wine's own init/delete code, every reader of the public
//! fields and the i386 ndll fast paths stay valid:
//! - `LockCount` is -1 when free; an enter increments it (n >= 0: owned, n waiters); a leave that leaves it
//!   >= 0 wakes one waiter, which owns the section when it wakes (a hand-off).
//! - Waiters wait on the low 32 bits of `LockSemaphore` (0, or 1 when a wake is pending) through the hub,
//!   or on a semaphore handle when `LockSemaphore` holds one (> 1).
//! - `SpinCount`: a non-zero count is spun in full before an enter queues (in iterations, as Wine, with no
//!   time budget), and its queued waiters spin in the hub before they sleep; 0 does neither unless
//!   [`SPIN_DEFAULT`] (`VMMATE_RTLSYNC_CS_SPIN=1`, whose enter spin is bounded by the time budget). A waiter
//!   that spins takes the hand-off at once, so short sections alternate between threads; one that sleeps lets the releasing thread barge (Wine's
//!   throughput at zero hold time, oracle/README.md).

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};

use crate::os::{Log, Os};
use crate::stats::{self, C};
use crate::{STATUS_SUCCESS, STATUS_TIMEOUT, STATUS_WAIT_0, addr, spin};

/// `VMMATE_RTLSYNC_CS_SPIN=1`: sections with `SpinCount` 0 spin too (A/B only).
pub static SPIN_DEFAULT: AtomicBool = AtomicBool::new(false);

#[repr(C)]
pub struct CriticalSection {
    pub debug_info: usize,
    pub lock_count: i32,
    pub recursion_count: i32,
    pub owning_thread: usize,
    pub lock_semaphore: usize,
    pub spin_count: usize,
}

/// `RTL_CRITICAL_SECTION_DEBUG` up to `ContentionCount`.
#[repr(C)]
struct CsDebug {
    ty: u16,
    creator_back_trace_index: u16,
    critical_section: usize,
    process_locks_list: [usize; 2],
    entry_count: u32,
    contention_count: u32,
}

const NO_DEBUG_INFO: usize = usize::MAX;

struct Fields<'a> {
    lock: &'a AtomicI32,
    recursion: &'a AtomicI32,
    owner: &'a AtomicUsize,
    sem: &'a AtomicUsize,
    spin: &'a AtomicUsize,
    debug: &'a AtomicUsize,
}

/// # Safety
/// `cs` points to a live, aligned `RTL_CRITICAL_SECTION`.
unsafe fn fields<'a>(cs: *mut CriticalSection) -> Fields<'a> {
    // SAFETY: caller contract; every field is naturally aligned in the repr(C) layout, and the section is
    // shared memory, so it is only touched through atomics.
    unsafe {
        Fields {
            lock: AtomicI32::from_ptr(&raw mut (*cs).lock_count),
            recursion: AtomicI32::from_ptr(&raw mut (*cs).recursion_count),
            owner: AtomicUsize::from_ptr(&raw mut (*cs).owning_thread),
            sem: AtomicUsize::from_ptr(&raw mut (*cs).lock_semaphore),
            spin: AtomicUsize::from_ptr(&raw mut (*cs).spin_count),
            debug: AtomicUsize::from_ptr(&raw mut (*cs).debug_info),
        }
    }
}

/// The low 32 bits of `LockSemaphore` as Wine's wait word.
///
/// # Safety
/// As [`fields`].
unsafe fn sem_word<'a>(cs: *mut CriticalSection) -> &'a AtomicU32 {
    // SAFETY: caller contract; LockSemaphore is pointer-aligned, so its first 4 bytes are 4-aligned (the
    // little-endian low half Wine casts to LONG).
    unsafe { AtomicU32::from_ptr((&raw mut (*cs).lock_semaphore).cast::<u32>()) }
}

/// Adds `by` to `RecursionCount` and returns the new count. Only the owner writes it (Wine's plain
/// `++`/`--`), so a load and a store do, without a locked read-modify-write on the fast path.
fn bump_recursion(f: &Fields<'_>, by: i32) -> i32 {
    let r = f.recursion.load(Ordering::Relaxed).wrapping_add(by);
    f.recursion.store(r, Ordering::Relaxed);
    r
}

/// `RtlTryEnterCriticalSection`.
///
/// # Safety
/// As [`fields`].
pub unsafe fn try_enter<O: Os>(os: &O, cs: *mut CriticalSection) -> bool {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let tid = os.thread_id() as usize;
    if f.lock
        .compare_exchange(-1, 0, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
    {
        f.owner.store(tid, Ordering::Relaxed);
        f.recursion.store(1, Ordering::Relaxed);
        return true;
    }
    if f.owner.load(Ordering::Relaxed) == tid {
        f.lock.fetch_add(1, Ordering::Relaxed);
        bump_recursion(&f, 1);
        return true;
    }
    false
}

/// `RtlEnterCriticalSection` (raises the wait's status if it fails, as Wine).
///
/// # Safety
/// As [`fields`].
#[inline]
pub unsafe fn enter<O: Os>(os: &O, cs: *mut CriticalSection) -> u32 {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let tid = os.thread_id() as usize;
    let spins = f.spin.load(Ordering::Relaxed) != 0 || SPIN_DEFAULT.load(Ordering::Relaxed);
    // SAFETY: caller contract.
    if spins && unsafe { spin_enter(os, cs, tid) } {
        return STATUS_SUCCESS;
    }
    if f.lock.fetch_add(1, Ordering::Acquire) != -1 {
        // SAFETY: caller contract.
        return unsafe { enter_held(os, cs, tid) };
    }
    f.owner.store(tid, Ordering::Relaxed);
    f.recursion.store(1, Ordering::Relaxed);
    STATUS_SUCCESS
}

/// The spin of a section that spins: takes it when it is free (or ours), and gives up when more than one
/// thread waits or the count or the time budget runs out. Returns whether the section is now ours.
///
/// # Safety
/// As [`fields`].
#[cold]
#[inline(never)]
unsafe fn spin_enter<O: Os>(os: &O, cs: *mut CriticalSection, tid: usize) -> bool {
    // SAFETY: caller contract.
    if unsafe { try_enter(os, cs) } {
        return true;
    }
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let count = f.spin.load(Ordering::Relaxed);
    let mut won = false;
    let poll = || {
        let v = f.lock.load(Ordering::Relaxed);
        if v > 0 {
            return None; // more than one waiter: don't bother spinning
        }
        if v == -1
            && f.lock
                .compare_exchange(-1, 0, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            won = true;
            return None;
        }
        Some(v as u32)
    };
    let word = f.lock.as_ptr().cast::<u32>();
    if count != 0 {
        spin::spin_count(word, count, poll);
    } else {
        spin::spin_until(word, poll);
    }
    if !won {
        stats::bump(C::LockSpinLost);
        return false;
    }
    stats::bump(C::LockSpinWon);
    f.owner.store(tid, Ordering::Relaxed);
    f.recursion.store(1, Ordering::Relaxed);
    true
}

/// An enter that found the section held (its `LockCount` increment is done): a recursive enter, or a
/// wait for the hand-off.
///
/// # Safety
/// As [`fields`].
#[cold]
#[inline(never)]
unsafe fn enter_held<O: Os>(os: &O, cs: *mut CriticalSection, tid: usize) -> u32 {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    if f.owner.load(Ordering::Relaxed) == tid {
        bump_recursion(&f, 1);
        return STATUS_SUCCESS;
    }
    // SAFETY: caller contract.
    let st = unsafe { wait_for(os, cs) };
    if st != STATUS_SUCCESS {
        os.raise_status(st);
    }
    f.owner.store(tid, Ordering::Relaxed);
    f.recursion.store(1, Ordering::Relaxed);
    STATUS_SUCCESS
}

/// Wine's `wait_semaphore`: waits up to `timeout_s` seconds for the pending wake.
///
/// # Safety
/// As [`fields`].
unsafe fn wait_semaphore<O: Os>(os: &O, cs: *mut CriticalSection, timeout_s: u32) -> u32 {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let sem = f.sem.load(Ordering::Relaxed);
    if sem > 1 {
        return os.sem_wait(sem, timeout_s);
    }
    // SAFETY: caller contract.
    let w = unsafe { sem_word(cs) };
    let rel = -(timeout_s as i64) * 10_000_000;
    let spin = f.spin.load(Ordering::Relaxed) != 0 || SPIN_DEFAULT.load(Ordering::Relaxed);
    while w
        .compare_exchange(1, 0, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        // this may wait longer than specified in case of multiple wake-ups (as Wine)
        // SAFETY: the word is readable (caller contract); `rel` lives for the call.
        if unsafe { addr::wait_u32_with(os, w.as_ptr().cast::<u8>(), 0, &rel, spin) }
            == STATUS_TIMEOUT
        {
            return STATUS_TIMEOUT;
        }
    }
    STATUS_WAIT_0
}

/// `RtlpWaitForCriticalSection`: waits for the hand-off, retrying after each timeout with an ERR line
/// (5 s, then 60 s), and returns at once while the process shuts down.
///
/// # Safety
/// As [`fields`].
pub unsafe fn wait_for<O: Os>(os: &O, cs: *mut CriticalSection) -> u32 {
    if os.shutdown_in_progress() {
        os.log(Log::CsShutdown, cs as usize, 0, 0);
        return STATUS_SUCCESS;
    }
    let mut timeout = 5;
    loop {
        // SAFETY: caller contract.
        let st = unsafe { wait_semaphore(os, cs, timeout) };
        if st == STATUS_WAIT_0 {
            break;
        }
        if st != STATUS_TIMEOUT {
            return st;
        }
        timeout = 60;
        // SAFETY: caller contract.
        let owner = unsafe { fields(cs) }.owner.load(Ordering::Relaxed) as u32;
        os.log(Log::CsTimeout, cs as usize, os.thread_id(), owner);
    }
    // SAFETY: caller contract.
    let d = unsafe { fields(cs) }.debug.load(Ordering::Relaxed);
    if d != 0 && d != NO_DEBUG_INFO {
        // SAFETY: a section with debug info points at its RTL_CRITICAL_SECTION_DEBUG (Wine's contract).
        unsafe { AtomicU32::from_ptr(&raw mut (*(d as *mut CsDebug)).contention_count) }
            .fetch_add(1, Ordering::Relaxed);
    }
    STATUS_SUCCESS
}

/// `RtlpUnWaitCriticalSection`: hands the section to one waiter (raises a failed semaphore release).
///
/// # Safety
/// As [`fields`].
#[cold]
pub unsafe fn unwait<O: Os>(os: &O, cs: *mut CriticalSection) -> u32 {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let sem = f.sem.load(Ordering::Relaxed);
    let st = if sem > 1 {
        os.sem_release(sem)
    } else {
        // SAFETY: caller contract.
        let w = unsafe { sem_word(cs) };
        w.swap(1, Ordering::Release);
        addr::wake_one(os, w.as_ptr().cast::<u8>());
        STATUS_SUCCESS
    };
    if st != STATUS_SUCCESS {
        os.raise_status(st);
    }
    st
}

/// `RtlLeaveCriticalSection`.
///
/// # Safety
/// As [`fields`].
#[inline]
pub unsafe fn leave<O: Os>(os: &O, cs: *mut CriticalSection) -> u32 {
    // SAFETY: caller contract.
    let f = unsafe { fields(cs) };
    let r = bump_recursion(&f, -1);
    if r != 0 {
        if r > 0 {
            f.lock.fetch_sub(1, Ordering::Release);
        } else {
            os.log(Log::CsNotAcquired, cs as usize, 0, 0);
        }
        return STATUS_SUCCESS;
    }
    f.owner.store(0, Ordering::Relaxed);
    if f.lock.fetch_sub(1, Ordering::Release) > 0 {
        // someone is waiting
        // SAFETY: caller contract.
        unsafe { unwait(os, cs) };
    }
    STATUS_SUCCESS
}
