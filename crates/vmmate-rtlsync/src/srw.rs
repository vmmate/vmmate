// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! SRW locks in Wine 11's 4-byte word (dlls/ntdll/sync.c `struct srw_lock`), so the i386 ndll fast paths
//! keep working on the same word: the low 16 bits are 2 x the exclusive waiters plus 1 while held
//! exclusive, the high 16 bits the owners. Exclusive waiters wait on the owners half, shared waiters on
//! the whole word.
//!
//! Waits and wakes go through the hub, which takes no lock when nobody waits. By default nothing spins,
//! as Wine. With [`SPIN`] (`VMMATE_RTLSYNC_SRW_SPIN=1`, A/B only: 0.39x of Wine at 4 threads on the Linux
//! bench) an acquire first spins on the owners half for the waiter budget, before it announces itself as
//! an exclusive waiter (Wine adds 2 first, which blocks shared acquirers while it spins), stopping when the
//! hub bucket already has sleepers, and its waiters spin on their node before they sleep.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::hub::HUB;
use crate::os::{Log, Os};
use crate::stats::{self, C};
use crate::{addr, spin};

/// `VMMATE_RTLSYNC_SRW_SPIN=1`: SRW acquires and waiters spin (A/B only).
pub static SPIN: AtomicBool = AtomicBool::new(false);

fn ex(v: u32) -> u16 {
    v as u16
}

fn owners(v: u32) -> u16 {
    (v >> 16) as u16
}

fn word(ex: u16, owners: u16) -> u32 {
    ex as u32 | (owners as u32) << 16
}

/// # Safety
/// `lock` points to a live `RTL_SRWLOCK` (pointer-aligned).
unsafe fn w<'a>(lock: *mut usize) -> &'a AtomicU32 {
    // SAFETY: caller contract; the first 4 bytes of the pointer-aligned word are Wine's srw_lock.
    unsafe { AtomicU32::from_ptr(lock.cast::<u32>()) }
}

/// A CAS loop applying `f` (None: leave the word as it is); returns whether it stored. Acquire on
/// success, as every caller takes the lock or a share with it.
fn update(l: &AtomicU32, f: impl Fn(u32) -> Option<u32>) -> bool {
    let mut v = l.load(Ordering::Relaxed);
    loop {
        let Some(n) = f(v) else {
            return false;
        };
        match l.compare_exchange_weak(v, n, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(cur) => v = cur,
        }
    }
}

fn owners_addr(lock: *mut usize) -> *const u8 {
    (lock as *const u8).wrapping_add(2)
}

/// The spin before an exclusive acquire queues: takes the lock when it has no owner.
fn spin_exclusive(l: &AtomicU32, lock: *mut usize) -> bool {
    let b = HUB.bucket(owners_addr(lock) as usize);
    let mut won = false;
    spin::spin_until(l.as_ptr(), || {
        let v = l.load(Ordering::Relaxed);
        if owners(v) == 0 {
            if l.compare_exchange(v, word(ex(v) | 1, 1), Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                won = true;
                return None;
            }
            return Some(v);
        }
        if b.has_waiters() { None } else { Some(v) }
    });
    won
}

/// The spin before a shared acquire queues: takes a share when no exclusive owner or waiter exists.
fn spin_shared(l: &AtomicU32, lock: *mut usize) -> bool {
    let b = HUB.bucket(lock as usize);
    let mut won = false;
    spin::spin_until(l.as_ptr(), || {
        let v = l.load(Ordering::Relaxed);
        if ex(v) == 0 {
            if l.compare_exchange(
                v,
                word(0, owners(v).wrapping_add(1)),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
            {
                won = true;
                return None;
            }
            return Some(v);
        }
        if b.has_waiters() { None } else { Some(v) }
    });
    won
}

fn spinning() -> bool {
    SPIN.load(Ordering::Relaxed) && spin::SPIN_NS.load(Ordering::Relaxed) != 0
}

/// `RtlAcquireSRWLockExclusive`.
///
/// # Safety
/// As [`w`].
pub unsafe fn acquire_exclusive<O: Os>(os: &O, lock: *mut usize) {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    let spin = spinning();
    if spin {
        if spin_exclusive(l, lock) {
            stats::bump(C::LockSpinWon);
            return;
        }
        stats::bump(C::LockSpinLost);
    }
    // announce an exclusive waiter (InterlockedExchangeAdd16 on the low half)
    update(l, |v| Some(word(ex(v).wrapping_add(2), owners(v))));
    loop {
        let mut v = l.load(Ordering::Relaxed);
        let (wait, new) = loop {
            let (wait, new) = if owners(v) == 0 {
                (false, word(ex(v).wrapping_sub(2) | 1, 1))
            } else {
                (true, v)
            };
            match l.compare_exchange_weak(v, new, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => break (wait, new),
                Err(cur) => v = cur,
            }
        };
        if !wait {
            return;
        }
        let o = owners(new).to_ne_bytes();
        // SAFETY: the owners half is readable (caller contract); `o` lives for the call.
        unsafe {
            addr::wait_with(
                os,
                owners_addr(lock),
                o.as_ptr(),
                2,
                core::ptr::null(),
                spin,
            )
        };
    }
}

/// `RtlAcquireSRWLockShared`.
///
/// # Safety
/// As [`w`].
pub unsafe fn acquire_shared<O: Os>(os: &O, lock: *mut usize) {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    let spin = spinning();
    if spin {
        if spin_shared(l, lock) {
            stats::bump(C::LockSpinWon);
            return;
        }
        stats::bump(C::LockSpinLost);
    }
    loop {
        let mut v = l.load(Ordering::Relaxed);
        let (wait, new) = loop {
            let (wait, new) = if ex(v) == 0 {
                (false, word(0, owners(v).wrapping_add(1)))
            } else {
                (true, v)
            };
            match l.compare_exchange_weak(v, new, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => break (wait, new),
                Err(cur) => v = cur,
            }
        };
        if !wait {
            return;
        }
        // SAFETY: the word is readable (caller contract).
        unsafe { addr::wait_u32_with(os, lock as *const u8, new, core::ptr::null(), spin) };
    }
}

/// `RtlReleaseSRWLockExclusive`.
///
/// # Safety
/// As [`w`].
pub unsafe fn release_exclusive<O: Os>(os: &O, lock: *mut usize) {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    let mut v = l.load(Ordering::Relaxed);
    let new = loop {
        let new = word(ex(v) & !1, 0);
        match l.compare_exchange_weak(v, new, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => break new,
            Err(cur) => v = cur,
        }
    };
    if ex(v) & 1 == 0 {
        os.log(Log::SrwNotExclusive, lock as usize, 0, 0);
    }
    if ex(new) != 0 {
        addr::wake_one(os, owners_addr(lock));
    } else {
        addr::wake_all(os, lock as *const u8);
    }
}

/// `RtlReleaseSRWLockShared`.
///
/// # Safety
/// As [`w`].
pub unsafe fn release_shared<O: Os>(os: &O, lock: *mut usize) {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    let mut v = l.load(Ordering::Relaxed);
    let new = loop {
        let new = word(ex(v), owners(v).wrapping_sub(1));
        match l.compare_exchange_weak(v, new, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => break new,
            Err(cur) => v = cur,
        }
    };
    if ex(v) & 1 != 0 {
        os.log(Log::SrwIsExclusive, lock as usize, 0, 0);
    } else if owners(v) == 0 {
        os.log(Log::SrwNotShared, lock as usize, 0, 0);
    }
    if owners(new) == 0 {
        addr::wake_one(os, owners_addr(lock));
    }
}

/// `RtlTryAcquireSRWLockExclusive`.
///
/// # Safety
/// As [`w`].
pub unsafe fn try_acquire_exclusive(lock: *mut usize) -> bool {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    update(l, |v| {
        if owners(v) == 0 {
            Some(word(ex(v) | 1, 1))
        } else {
            None
        }
    })
}

/// `RtlTryAcquireSRWLockShared`.
///
/// # Safety
/// As [`w`].
pub unsafe fn try_acquire_shared(lock: *mut usize) -> bool {
    // SAFETY: caller contract.
    let l = unsafe { w(lock) };
    update(l, |v| {
        if ex(v) == 0 {
            Some(word(0, owners(v).wrapping_add(1)))
        } else {
            None
        }
    })
}
