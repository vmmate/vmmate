//! G21 (`VMMATE_D3D_WAIT_WORD`, default on, `0` off): a thread that waits for a ring word the
//! other side advances (the consumer's read cursor, the completed-fence word) sleeps on that word
//! instead of polling it with `sched_yield` and `nanosleep` (yield depresses the caller's priority
//! on macOS, and a 100 us sleep is coalesced by about 10 %).
//!
//! The protocol is the futex one with a waiter count beside the word, so the side that advances
//! the word makes a wake call only while someone sleeps (no system call per advance otherwise):
//!
//! - waiter: `count += 1`, full fence, load the word; still short of the target: sleep while the
//!   word still holds the value it loaded (the kernel compares before it sleeps, so an advance
//!   between the load and the sleep returns at once); `count -= 1`.
//! - waker: store the word, full fence, load the count; non-zero: wake every sleeper.
//!
//! Both sides fence between their store and their load (store buffering), so at least one of
//! them sees the other's store: the waiter sees the new word and does not sleep, or the waker
//! sees the count and wakes it. Nothing here blocks by itself: the caller passes the sleep and
//! the wake (on macOS [`os`], `os_sync_wait_on_address` and `os_sync_wake_by_address_all`, with
//! the shared variants when the two sides are different processes mapping the same memory),
//! and loops on its own deadline, since a sleep may return early.
//!
//! The count lives in producer-writable memory: a producer that lies about it only causes
//! wakes nobody needed, or sleeps that end at their own timeout. The waker skips the
//! wake only on a count of exactly 0 (it fails open): a garbage, wrapped or leaked count (a
//! thread killed mid-sleep) costs at most one wake per advance, as before G21, and never a lost
//! wake.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// One registered wait for `word >= target`: returns the word's value afterwards. When the word
/// is short of `target`, calls `sleep(seen)` once, where `seen` is the value it loaded after
/// registering in `waiters`; `sleep` must return when the word no longer holds `seen` (or on
/// its own timeout, or spuriously). The caller loops until the value is enough or its deadline
/// passed.
pub fn wait_once(
    word: &AtomicU64,
    waiters: &AtomicU32,
    target: u64,
    sleep: impl FnOnce(u64),
) -> u64 {
    let v = word.load(Ordering::Acquire);
    if v >= target {
        return v;
    }
    waiters.fetch_add(1, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    let seen = word.load(Ordering::Acquire);
    if seen < target {
        sleep(seen);
    }
    waiters.fetch_sub(1, Ordering::Relaxed);
    word.load(Ordering::Acquire)
}

/// The waker's half, run after the word was stored: calls `wake` unless `waiters` is exactly 0
/// (any other value, garbage or wrapped included, wakes). Returns whether it did.
pub fn wake_waiters(waiters: &AtomicU32, wake: impl FnOnce()) -> bool {
    fence(Ordering::SeqCst);
    if waiters.load(Ordering::Relaxed) == 0 {
        return false;
    }
    wake();
    true
}

/// The Darwin sleep and wake on a 64-bit word (`os_sync_*`, macOS 14.4+; the product's floor
/// is macOS 27, engine/macos-floor.sh, so no run-time fallback is needed). `shared`: the
/// other side maps the word from another process (`VMMATE_GPU_PROCESS=1`); both sides of
/// one word must use the same variant.
#[cfg(target_os = "macos")]
pub mod os {
    use core::sync::atomic::AtomicU64;
    use core::time::Duration;

    /// One sleep while `word` holds `seen`, at most `timeout` (0 returns at once).
    pub fn sleep(word: &AtomicU64, seen: u64, timeout: Duration, shared: bool) {
        let ns = u64::try_from(timeout.as_nanos()).unwrap_or(u64::MAX);
        if ns == 0 {
            return;
        }
        let flags = if shared {
            libc::OS_SYNC_WAIT_ON_ADDRESS_SHARED
        } else {
            libc::OS_SYNC_WAIT_ON_ADDRESS_NONE
        };
        // SAFETY: a live, 8-aligned 64-bit word; the call only reads it.
        unsafe {
            libc::os_sync_wait_on_address_with_timeout(
                word.as_ptr().cast(),
                seen,
                8,
                flags,
                libc::OS_CLOCK_MACH_ABSOLUTE_TIME,
                ns,
            );
        }
    }

    /// Wakes every thread sleeping on `word` (ENOENT, nobody asleep, is fine).
    pub fn wake_all(word: &AtomicU64, shared: bool) {
        let flags = if shared {
            libc::OS_SYNC_WAKE_BY_ADDRESS_SHARED
        } else {
            libc::OS_SYNC_WAKE_BY_ADDRESS_NONE
        };
        // SAFETY: a live, 8-aligned 64-bit word.
        unsafe {
            libc::os_sync_wake_by_address_all(word.as_ptr().cast(), 8, flags);
        }
    }
}
