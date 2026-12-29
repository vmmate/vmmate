// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Per-thread state of the counters and the tracer, without malloc and without Rust TLS
//! (no_std; on the Rosetta engine `%gs` belongs to Wine's TEB scheme, patch 0006): a static
//! pool of slots, one per live thread, found through a pthread key whose destructor returns the
//! slot (and its counter row and trace chunk) when the thread exits.
//!
//! Only the owning thread touches a claimed slot's fields; the pool's `used` flags are the only
//! shared words. A process with more live threads than slots counts into the shared overflow
//! row (atomic adds) and drops trace records (counted in the trace header).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Live threads with their own slot. Wine apps rarely exceed a few hundred threads.
pub const SLOTS: usize = 512;
/// Nesting depth of system calls the tracer remembers (user-mode callbacks nest).
pub const STACK: usize = 32;

pub struct Slot {
    used: AtomicBool,
    inner: UnsafeCell<Inner>,
}

pub struct Inner {
    /// Counter row in the stats file + 1 (0 = none / overflow row).
    pub row: u32,
    /// Trace chunk index + 1 (0 = none yet).
    pub chunk: u32,
    /// Bytes used in the current chunk.
    pub chunk_used: u32,
    /// Chunks this thread has filled.
    pub chunk_seq: u32,
    /// Ids of the system calls in progress (innermost last).
    pub stack: [u16; STACK],
    pub depth: u32,
    /// Mach thread id.
    pub tid: u64,
    /// IO1 part a: this thread's recent overlapped reads ([`crate::io::Window`]).
    pub io: crate::io::Window,
}

// SAFETY: a slot's inner state is only touched by the thread that claimed it (see module docs).
unsafe impl Sync for Slot {}

#[allow(
    clippy::declare_interior_mutable_const,
    reason = "initialiser of a static array of atomics: each use is a fresh copy"
)]
const FREE: Slot = Slot {
    used: AtomicBool::new(false),
    inner: UnsafeCell::new(Inner {
        row: 0,
        chunk: 0,
        chunk_used: 0,
        chunk_seq: 0,
        stack: [0; STACK],
        depth: 0,
        tid: 0,
        io: crate::io::Window::new(),
    }),
};
static POOL: [Slot; SLOTS] = [FREE; SLOTS];
/// pthread key + 1 (0 = not created: nothing per-thread is kept).
static KEY: AtomicUsize = AtomicUsize::new(0);
/// Called with a slot that is being released (the counters and tracer return their row/chunk).
static RELEASE: AtomicUsize = AtomicUsize::new(0);

/// Creates the key; `release` runs on a thread's slot when the thread exits.
pub fn init(release: fn(&mut Inner)) {
    if KEY.load(Ordering::Acquire) != 0 {
        return;
    }
    RELEASE.store(release as usize, Ordering::Relaxed);
    let mut key: libc::pthread_key_t = 0;
    // SAFETY: plain libc call; the destructor is an extern "C" fn of the right type.
    if unsafe { libc::pthread_key_create(&mut key, Some(destructor)) } == 0 {
        KEY.store(key as usize + 1, Ordering::Release);
    }
}

extern "C" fn destructor(p: *mut libc::c_void) {
    let i = p as usize;
    if i == 0 || i > SLOTS {
        return;
    }
    let slot = &POOL[i - 1];
    // SAFETY: the exiting thread owns this slot.
    let inner = unsafe { &mut *slot.inner.get() };
    let r = RELEASE.load(Ordering::Relaxed);
    if r != 0 {
        // SAFETY: stored from a `fn(&mut Inner)` in init.
        let f: fn(&mut Inner) = unsafe { core::mem::transmute::<usize, fn(&mut Inner)>(r) };
        f(inner);
    }
    *inner = Inner {
        row: 0,
        chunk: 0,
        chunk_used: 0,
        chunk_seq: 0,
        stack: [0; STACK],
        depth: 0,
        tid: 0,
        io: crate::io::Window::new(),
    };
    slot.used.store(false, Ordering::Release);
}

/// The calling thread's state, claimed on first use; None without a key or a free slot.
#[inline]
pub fn current() -> Option<&'static mut Inner> {
    let k = KEY.load(Ordering::Relaxed);
    if k == 0 {
        return None;
    }
    let key = (k - 1) as libc::pthread_key_t;
    // SAFETY: valid key.
    let v = unsafe { libc::pthread_getspecific(key) } as usize;
    if v != 0 {
        // SAFETY: this thread claimed slot v - 1 and is the only one touching it.
        return Some(unsafe { &mut *POOL[v - 1].inner.get() });
    }
    claim(key)
}

#[cold]
fn claim(key: libc::pthread_key_t) -> Option<&'static mut Inner> {
    for (i, slot) in POOL.iter().enumerate() {
        if !slot.used.load(Ordering::Relaxed)
            && slot
                .used
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            // SAFETY: valid key; the value is the slot number + 1 (never NULL, so the destructor runs).
            unsafe { libc::pthread_setspecific(key, (i + 1) as *const libc::c_void) };
            // SAFETY: just claimed.
            let inner = unsafe { &mut *slot.inner.get() };
            inner.tid = crate::host::thread_id();
            return Some(inner);
        }
    }
    None
}

impl Inner {
    /// Records entry of system call `id`; returns the depth before it.
    pub fn push(&mut self, id: u32) -> u32 {
        let d = self.depth;
        if (d as usize) < STACK {
            self.stack[d as usize] = id as u16;
        }
        self.depth = d + 1;
        d
    }

    /// Records the return of `id`: pops through calls that never returned (NtCallbackReturn,
    /// NtContinue). Returns the depth of the returning call.
    pub fn pop(&mut self, id: u32) -> u32 {
        let mut d = self.depth.min(STACK as u32);
        while d > 0 {
            d -= 1;
            if self.stack[d as usize] == id as u16 {
                self.depth = d;
                return d;
            }
        }
        // not found (deeper than STACK, or the hooks were switched on mid-call)
        self.depth = self.depth.saturating_sub(1);
        self.depth
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blank() -> Inner {
        Inner {
            row: 0,
            chunk: 0,
            chunk_used: 0,
            chunk_seq: 0,
            stack: [0; STACK],
            depth: 0,
            tid: 0,
            io: crate::io::Window::new(),
        }
    }

    #[test]
    fn nesting_with_calls_that_never_return() {
        let mut t = blank();
        assert_eq!(t.push(0x1005), 0); // NtUserCallHwnd
        assert_eq!(t.push(0x31), 1); // nested in a callback
        assert_eq!(t.pop(0x31), 1);
        assert_eq!(t.push(0x5), 1); // NtCallbackReturn: never returns
        assert_eq!(t.pop(0x1005), 0); // the outer call returns
        assert_eq!(t.depth, 0);
        assert_eq!(t.pop(0x99), 0); // unmatched: no underflow
    }

    #[test]
    fn slots_per_thread() {
        static RELEASED: AtomicUsize = AtomicUsize::new(0);
        init(|_| {
            RELEASED.fetch_add(1, Ordering::Relaxed);
        });
        let a = current().map(|s| s as *mut Inner as usize);
        assert!(a.is_some());
        assert_eq!(current().map(|s| s as *mut Inner as usize), a);
        let b = std::thread::spawn(|| current().map(|s| s as *mut Inner as usize))
            .join()
            .unwrap();
        assert!(b.is_some() && b != a);
        assert!(RELEASED.load(Ordering::Relaxed) >= 1);
    }
}
