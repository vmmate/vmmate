// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! The wait-on-address hub: `RtlWaitOnAddress`, `RtlWakeAddressSingle` and `RtlWakeAddressAll`, and
//! the queue every other family parks in (docs/designs/rtl-sync.md §2).
//!
//! - **Buckets.** An address hashes to one of [`BUCKETS`] buckets, each alone on a 128-byte line (Apple's
//!   cache line): a lock word, a count of queued waiters, and a FIFO list of nodes (fair, as Windows'
//!   and Wine's are).
//! - **Wake with nobody queued** takes no lock: the waker issues a SeqCst fence and reads the count. The
//!   waiter increments the count under the bucket lock, issues a SeqCst fence and only then reads the
//!   watched value. Either the waiter sees the new value or the waker sees the count (Dekker); on aarch64
//!   both fences are `dmb ish`, which also orders the app's earlier plain store.
//! - **Nodes** live on the waiter's stack. State: `QUEUED` → `PARKED` (the waiter's CAS, right before it
//!   sleeps) or → `WOKEN` (the waker's swap, under the bucket lock, after it unlinked the node and copied
//!   its tid). The waker never touches a node after that swap and alerts only when the swap returned
//!   `PARKED`, after dropping the lock. A waiter first spins on its state for a short budget.
//! - **After the sleep** a waiter that sees `WOKEN` returns without the lock; otherwise it takes the bucket
//!   lock. Still queued: it unlinks itself and returns the sleep's status (a timeout, or a success for an
//!   alert someone else sent, as Wine). Woken: success, even when the sleep timed out (the wake is consumed,
//!   not lost). When the sleep timed out, or the swap came after the sleep ended, the waker's alert is
//!   still to come; the waiter does not wait for it (the waker may be suspended or terminated between its
//!   unlock and its alert), so it can stay pending as a stale alert, as in Wine (sync.c's
//!   RtlWaitOnAddress). Every internal wait loops on its condition and RtlWaitOnAddress may return spuriously
//!   (Windows and Wine), so a stale alert costs one spurious pass.

use crate::os::Os;
use crate::stats::{self, C};
#[cfg(not(loom))]
use crate::sync::relax;
use crate::sync::{AtomicU32, AtomicUsize, Ordering, sc_fence};
use crate::{STATUS_ALERTED, STATUS_SUCCESS, STATUS_TIMEOUT, spin};

/// Buckets of the process hub (a power of two).
pub const BUCKETS: usize = 512;

const QUEUED: u32 = 0;
const PARKED: u32 = 1;
const WOKEN: u32 = 2;

/// Wake-all alerts collected per batch before one `alert_many`.
const BATCH: usize = 64;

/// A waiter, on its own stack while it waits.
pub struct Node {
    next: AtomicUsize,
    prev: AtomicUsize,
    addr: usize,
    tid: u32,
    state: AtomicU32,
}

impl Node {
    fn new(addr: usize, tid: u32) -> Node {
        Node {
            next: AtomicUsize::new(0),
            prev: AtomicUsize::new(0),
            addr,
            tid,
            state: AtomicU32::new(QUEUED),
        }
    }
}

#[repr(C, align(128))]
pub struct Bucket {
    #[cfg(not(loom))]
    lock: AtomicU32,
    /// under loom the bucket lock blocks instead of spinning: its own correctness is not what the models
    /// check, and a spin lock exceeds loom's branch limit with three threads
    #[cfg(loom)]
    lock: (loom::sync::Mutex<bool>, loom::sync::Condvar),
    waiters: AtomicU32,
    head: AtomicUsize,
    tail: AtomicUsize,
}

impl Bucket {
    #[cfg(not(loom))]
    const fn new() -> Bucket {
        Bucket {
            lock: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    #[cfg(loom)]
    fn new() -> Bucket {
        Bucket {
            lock: (loom::sync::Mutex::new(false), loom::sync::Condvar::new()),
            waiters: AtomicU32::new(0),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
        }
    }

    /// The bucket lock: held for a few list operations only, so it spins, then yields.
    #[cfg(not(loom))]
    fn lock<O: Os>(&self, os: &O) {
        let mut spins = 0u32;
        loop {
            if self
                .lock
                .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
            while self.lock.load(Ordering::Relaxed) != 0 {
                if spins < 100 {
                    spins += 1;
                    relax();
                } else {
                    os.yield_now();
                }
            }
        }
    }

    #[cfg(not(loom))]
    fn unlock(&self) {
        self.lock.store(0, Ordering::Release);
    }

    #[cfg(loom)]
    fn lock<O: Os>(&self, _os: &O) {
        let mut held = self.lock.0.lock().unwrap();
        while *held {
            held = self.lock.1.wait(held).unwrap();
        }
        *held = true;
    }

    #[cfg(loom)]
    fn unlock(&self) {
        *self.lock.0.lock().unwrap() = false;
        self.lock.1.notify_one();
    }

    /// Appends `n` (lock held).
    fn push_back(&self, n: &Node) {
        let p = n as *const Node as usize;
        let tail = self.tail.load(Ordering::Relaxed);
        n.prev.store(tail, Ordering::Relaxed);
        n.next.store(0, Ordering::Relaxed);
        if tail == 0 {
            self.head.store(p, Ordering::Relaxed);
        } else {
            // SAFETY: nodes in the list are live (a waiter unlinks its node before it returns), lock held.
            unsafe { (*(tail as *const Node)).next.store(p, Ordering::Relaxed) };
        }
        self.tail.store(p, Ordering::Relaxed);
    }

    /// Removes `n`, which is in this bucket's list (lock held).
    fn unlink(&self, n: &Node) {
        let next = n.next.load(Ordering::Relaxed);
        let prev = n.prev.load(Ordering::Relaxed);
        if prev == 0 {
            self.head.store(next, Ordering::Relaxed);
        } else {
            // SAFETY: as in push_back.
            unsafe { (*(prev as *const Node)).next.store(next, Ordering::Relaxed) };
        }
        if next == 0 {
            self.tail.store(prev, Ordering::Relaxed);
        } else {
            // SAFETY: as in push_back.
            unsafe { (*(next as *const Node)).prev.store(prev, Ordering::Relaxed) };
        }
        self.waiters.fetch_sub(1, Ordering::Relaxed);
    }

    /// The first node waiting on `addr` after `from` (0: the head), lock held.
    fn find(&self, addr: usize, from: usize) -> Option<&Node> {
        let mut p = if from == 0 {
            self.head.load(Ordering::Relaxed)
        } else {
            from
        };
        while p != 0 {
            // SAFETY: as in push_back; the reference does not outlive the lock (callers copy what they
            // need before the swap that may let the waiter return).
            let n = unsafe { &*(p as *const Node) };
            if n.addr == addr {
                return Some(n);
            }
            p = n.next.load(Ordering::Relaxed);
        }
        None
    }

    /// Whether anyone waits in this bucket (any address): a hint for spinners.
    pub fn has_waiters(&self) -> bool {
        self.waiters.load(Ordering::Relaxed) != 0
    }
}

pub struct Hub<const N: usize> {
    buckets: [Bucket; N],
}

/// The process hub of this ntdll image.
#[cfg(not(loom))]
pub static HUB: Hub<BUCKETS> = Hub::new();

/// Whether a waiter with this timeout may spin before it sleeps: forever, or a relative timeout of at
/// least 1 ms (a short or absolute timeout sleeps at once, so its timing stays the caller's).
///
/// # Safety
/// `timeout` is null or readable.
unsafe fn may_spin(timeout: *const i64) -> bool {
    // SAFETY: caller contract.
    timeout.is_null() || unsafe { *timeout } <= -10_000
}

impl<const N: usize> Default for Hub<N> {
    fn default() -> Hub<N> {
        Hub::new()
    }
}

impl<const N: usize> Hub<N> {
    #[cfg(not(loom))]
    pub const fn new() -> Hub<N> {
        Hub {
            buckets: [const { Bucket::new() }; N],
        }
    }

    #[cfg(loom)]
    pub fn new() -> Hub<N> {
        Hub {
            buckets: core::array::from_fn(|_| Bucket::new()),
        }
    }

    pub fn bucket(&self, addr: usize) -> &Bucket {
        let h = (addr as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32;
        &self.buckets[(h as usize) & (N - 1)]
    }

    /// Waits on `addr` while `validate()` holds (it reads the watched value; called once without and once
    /// with the bucket lock held, so a bad address faults before anything is locked or linked). Returns
    /// `STATUS_SUCCESS` (the value differed, a wake, or an alert sent by someone else), `STATUS_TIMEOUT`,
    /// or another status of the sleep.
    ///
    /// # Safety
    /// `timeout` is null or readable for the whole call.
    pub unsafe fn park<O: Os>(
        &self,
        os: &O,
        addr: usize,
        validate: impl Fn() -> bool,
        timeout: *const i64,
    ) -> u32 {
        // SAFETY: caller contract.
        unsafe { self.park_with(os, addr, validate, timeout, true) }
    }

    /// [`Hub::park`], spinning on the node before the sleep only when `spin` (a critical section that does
    /// not spin waits as Wine's: queued and asleep at once, so the releasing thread keeps barging).
    ///
    /// # Safety
    /// As [`Hub::park`].
    pub unsafe fn park_with<O: Os>(
        &self,
        os: &O,
        addr: usize,
        validate: impl Fn() -> bool,
        timeout: *const i64,
        spin: bool,
    ) -> u32 {
        if !validate() {
            return STATUS_SUCCESS;
        }
        let b = self.bucket(addr);
        let node = Node::new(addr, os.thread_id());
        b.lock(os);
        b.waiters.fetch_add(1, Ordering::SeqCst);
        sc_fence();
        if !validate() {
            b.waiters.fetch_sub(1, Ordering::Relaxed);
            b.unlock();
            return STATUS_SUCCESS;
        }
        b.push_back(&node);
        b.unlock();
        stats::bump(C::Queued);

        // SAFETY: caller contract (the timeout is null or readable).
        let spin = spin && unsafe { may_spin(timeout) };
        if spin
            && spin::spin_until(node.state.as_ptr_for_wfe(), || {
                match node.state.load(Ordering::Acquire) {
                    QUEUED => Some(QUEUED),
                    _ => None,
                }
            })
        {
            stats::bump(C::SpinWoken);
            return STATUS_SUCCESS;
        }
        if node
            .state
            .compare_exchange(QUEUED, PARKED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            stats::bump(C::SpinWoken);
            return STATUS_SUCCESS;
        }
        stats::bump(C::Parked);
        // SAFETY: caller contract.
        let st = unsafe { os.wait_alert(timeout) };
        // A waker unlinks the node before it stores WOKEN and never touches it after, so WOKEN needs no lock
        // (Wine's entry.addr check); anything else is settled under the lock. A WOKEN waiter returns at once,
        // even when the waker's alert is still to come (module docs: a stale alert, as Wine).
        if node.state.load(Ordering::Acquire) == WOKEN {
            return STATUS_SUCCESS;
        }
        b.lock(os);
        if node.state.load(Ordering::Acquire) == WOKEN {
            b.unlock();
            return STATUS_SUCCESS;
        }
        b.unlink(&node);
        b.unlock();
        match st {
            STATUS_ALERTED => STATUS_SUCCESS,
            STATUS_TIMEOUT => {
                stats::bump(C::TimedOut);
                STATUS_TIMEOUT
            }
            other => other,
        }
    }

    /// Wakes the oldest waiter on `addr`, if any.
    pub fn unpark_one<O: Os>(&self, os: &O, addr: usize) {
        let b = self.bucket(addr);
        sc_fence();
        if b.waiters.load(Ordering::Relaxed) == 0 {
            stats::bump(C::WakeEmpty);
            return;
        }
        b.lock(os);
        let mut alert = None;
        let mut found = false;
        if let Some(n) = b.find(addr, 0) {
            b.unlink(n);
            found = true;
            let tid = n.tid;
            if n.state.swap(WOKEN, Ordering::AcqRel) == PARKED {
                alert = Some(tid);
            }
        }
        b.unlock();
        match alert {
            Some(tid) => {
                stats::bump(C::AlertSent);
                os.alert(tid);
            }
            None if found => stats::bump(C::AlertSaved),
            None => {}
        }
    }

    /// Wakes every waiter on `addr`; returns how many were queued.
    pub fn unpark_all<O: Os>(&self, os: &O, addr: usize) -> usize {
        let b = self.bucket(addr);
        sc_fence();
        if b.waiters.load(Ordering::Relaxed) == 0 {
            stats::bump(C::WakeEmpty);
            return 0;
        }
        let mut tids = [0u32; BATCH];
        let mut k = 0;
        let mut woken = 0;
        b.lock(os);
        let mut from = 0;
        while let Some(n) = b.find(addr, from) {
            from = n.next.load(Ordering::Relaxed);
            b.unlink(n);
            let tid = n.tid;
            woken += 1;
            if n.state.swap(WOKEN, Ordering::AcqRel) == PARKED {
                if k == BATCH {
                    // a long queue: alert under the lock, as Wine does
                    os.alert_many(&tids);
                    k = 0;
                }
                tids[k] = tid;
                k += 1;
                stats::bump(C::AlertSent);
            }
            if from == 0 {
                break;
            }
        }
        b.unlock();
        if k != 0 {
            os.alert_many(&tids[..k]);
        }
        woken
    }
}

/// The word WFE watches for a node's state: its address, or null under loom.
trait WfeWord {
    fn as_ptr_for_wfe(&self) -> *const u32;
}

impl WfeWord for AtomicU32 {
    fn as_ptr_for_wfe(&self) -> *const u32 {
        #[cfg(loom)]
        return core::ptr::null();
        #[cfg(not(loom))]
        return self.as_ptr();
    }
}
