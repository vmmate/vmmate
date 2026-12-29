// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The host primitives K3 sleeps and wakes with (docs/designs/k3-sync.md §3):
//! - `os_sync_wait_on_address` / `os_sync_wake_by_address_*` (libSystem, public since macOS 14.4;
//!   never the private `__ulock_*`): a thread sleeps on a 32-bit word and is woken by address.
//!   The `SHARED` flag keys the wait on the backing memory object, so it works across processes
//!   and matches waits other code makes on the same shared word.
//! - a per-thread kqueue with an `EVFILT_TIMER` (`NOTE_CRITICAL`, absolute Mach time) and an
//!   `EVFILT_USER` wake: macOS coalesces `os_sync` timeouts by 10-20 % (measured: +180 us at
//!   1 ms, +1.5 ms at 16 ms), which is no worse than Windows' 15.6 ms tick for ordinary waits but
//!   ruins frame pacing; the kqueue timer lands within ~30 us. Used for timer-object deadlines,
//!   for processes that asked for a 1 ms (or finer) timer resolution, and for `Sleep`.
//! - the clocks: Mach absolute time for deadlines (`os_sync` and kqueue take it directly).
//!
//! The Darwin calls live in `os/darwin.rs`. `os/linux.rs` gives the Linux test host the same
//! meaning with `futex` and an `eventfd` (crate::host).

use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};

#[cfg(target_os = "macos")]
mod darwin;
#[cfg(target_os = "macos")]
use darwin as imp;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
use linux as imp;

/// vmmate idle tick (docs/designs/server-idle-tick.md): ntdll's `vmm_idle_enter` / `vmm_idle_leave`,
/// called around every blocking sleep here so that the wineserver can park its clock tick while
/// no thread runs. Registered by ntdll at process start (`vmm_nt_set_idle_hooks`); null: nothing.
static IDLE_ENTER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static IDLE_LEAVE: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

/// Register ntdll's idle hooks (each `extern "C" fn()`, or null).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_set_idle_hooks(
    enter: Option<extern "C" fn()>,
    leave: Option<extern "C" fn()>,
) {
    IDLE_ENTER.store(
        enter.map_or(core::ptr::null_mut(), |f| f as *mut ()),
        Ordering::Release,
    );
    IDLE_LEAVE.store(
        leave.map_or(core::ptr::null_mut(), |f| f as *mut ()),
        Ordering::Release,
    );
}

fn idle_hook(h: &AtomicPtr<()>) {
    let p = h.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: only `vmm_nt_set_idle_hooks` stores here, from an `extern "C" fn()`.
        let f: extern "C" fn() = unsafe { core::mem::transmute(p) };
        f();
    }
}

/// Run `f` (a blocking system call) with the thread's running word cleared around it.
#[inline]
fn blocking<T>(f: impl FnOnce() -> T) -> T {
    // K6f: system APCs a signal deferred run before the thread blocks (a retry after EINTR
    // comes back here), not after the wait
    crate::fault::kapc::poll();
    idle_hook(&IDLE_ENTER);
    // And one deferred after that poll; from here to the trap a SIGUSR1 runs them
    let kapc = crate::fault::kapc::wait_begin();
    let r = f();
    crate::fault::kapc::wait_end(kapc);
    // keep the call's errno (the leave hook may make a request)
    let e = crate::host::errno();
    idle_hook(&IDLE_LEAVE);
    crate::host::set_errno(e);
    r
}

/// Why a sleep returned. Every caller re-checks its condition: wakes can be spurious.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Woke {
    /// Woken, the word changed, or a signal interrupted the sleep.
    Woken,
    /// The deadline passed.
    Timeout,
}

/// Sleeps while `*word == expect`, until `deadline` (Mach absolute time, `None` = forever).
/// A thread's wait: the idle hooks run around it.
pub fn wait(word: &AtomicU32, expect: u32, shared: bool, deadline: Option<u64>) -> Woke {
    wait_with(word, expect, shared, deadline, true, false)
}

/// SPIN-PARK (MISMATCH-OS M2): [`wait`] on a word only a host wake can end (the TID
/// word the wineserver, Wine's msync pump and other processes wake) whose deadline must land
/// within tens of microseconds. `os_sync` timeouts are coalesced by 10-20 % of their length
/// (+180 us at 1 ms, +1.5 ms at 16 ms), so the wait goes in slices: each ends three quarters of the
/// way to the deadline (coalescing then still ends it before the deadline), and the last one,
/// under 100 us, is late by at most ~20 us. A wake ends any slice, so no wake is missed. The idle
/// hooks and the K3 sleep counters see one sleep, as for [`wait`]: about log4(T / 100 us) + 1
/// `os_sync` calls (5 for 16 ms), ~1 us each.
pub fn wait_sliced(word: &AtomicU32, expect: u32, shared: bool, deadline: Option<u64>) -> Woke {
    wait_with(word, expect, shared, deadline, true, true)
}

/// [`wait_sliced`]'s last slice is at most this long (100 ns units: 100 us).
const SLICE_TAIL_100NS: u64 = 1_000;

/// The end of the slice that starts at `now` toward deadline `d`: the deadline itself once it is
/// within `tail`, else three quarters of the way there.
pub(crate) fn slice_until(now: u64, d: u64, tail: u64) -> u64 {
    let rem = d.saturating_sub(now);
    if rem <= tail { d } else { now + rem / 4 * 3 }
}

/// [`wait`] without the idle hooks, for the dispatcher lock (`lock.rs`). Its waits are short
/// (its critical sections make no system call; the longest run a few dozen wakes), and the lock is also taken on the thread-exit path
/// (the pthread key's destructor, `wait::thread_exit`), where the per-thread state the hooks use
/// (ntdll's TEB) may already be gone: a hook there crashed (SIGSEGV at 0x3d8 in vmm_idle_enter,
/// 2026-10-19). A thread waiting here counts as running, which only keeps the server's clock
/// ticking a moment longer.
pub fn wait_internal(word: &AtomicU32, expect: u32, shared: bool, deadline: Option<u64>) -> Woke {
    wait_with(word, expect, shared, deadline, false, false)
}

fn wait_with(
    word: &AtomicU32,
    expect: u32,
    shared: bool,
    deadline: Option<u64>,
    hooks: bool,
    sliced: bool,
) -> Woke {
    if deadline.is_some_and(|d| d <= now()) {
        return Woke::Timeout;
    }
    let sleep = || match deadline {
        Some(d) if sliced => {
            let tail = ticks_from_100ns(SLICE_TAIL_100NS);
            loop {
                let until = slice_until(now(), d, tail);
                let r = imp::wait_on(word, expect, shared, Some(until));
                if until < d && r < 0 && crate::host::errno() == libc::ETIMEDOUT {
                    continue;
                }
                break r;
            }
        }
        _ => imp::wait_on(word, expect, shared, deadline),
    };
    let t0 = (hooks && vmmate_bstats::enabled()).then(vmmate_bstats::unix::mono_ns);
    let r = if hooks { blocking(sleep) } else { sleep() };
    let woke = if r < 0 && crate::host::errno() == libc::ETIMEDOUT {
        Woke::Timeout
    } else {
        Woke::Woken
    };
    if let Some(t0) = t0 {
        // a thread's sleep in a K3 wait (CEN1), after errno was read
        use vmmate_bstats::{col, unix};
        unix::add(col::K3_SLEEPS, 1);
        unix::add(col::K3_SLEEP_NS, unix::mono_ns().saturating_sub(t0));
    }
    woke
}

/// Wakes one thread sleeping on `word`.
pub fn wake_one(word: &AtomicU32, shared: bool) {
    imp::wake(word, shared, false);
}

/// Wakes every thread sleeping on `word`.
pub fn wake_all(word: &AtomicU32, shared: bool) {
    imp::wake(word, shared, true);
}

/// Mach absolute time (stops while the Mac sleeps, as the deadlines of `os_sync` and kqueue do).
#[inline(always)]
pub fn now() -> u64 {
    crate::mach::now()
}

/// The timebase as `numer << 32 | denom` (0 until read).
static TIMEBASE: AtomicU64 = AtomicU64::new(0);

fn timebase() -> (u64, u64) {
    let mut tb = TIMEBASE.load(Ordering::Relaxed);
    if tb == 0 {
        let t = crate::mach::timebase();
        tb = (t.numer as u64) << 32 | t.denom as u64;
        TIMEBASE.store(tb, Ordering::Relaxed);
    }
    (tb >> 32, tb & 0xffff_ffff)
}

/// 100 ns units to Mach ticks (saturating).
pub fn ticks_from_100ns(t: u64) -> u64 {
    let (n, d) = timebase();
    (t as u128 * 100 * d as u128 / n as u128).min(u64::MAX as u128 / 2) as u64
}

/// Mach ticks to 100 ns units.
pub fn ticks_to_100ns(t: u64) -> u64 {
    let (n, d) = timebase();
    (t as u128 * n as u128 / (d as u128 * 100)) as u64
}

/// UTC now in 100 ns units since 1601 (`NtQuerySystemTime`'s clock).
pub fn system_time_100ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call.
    unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) };
    ((ts.tv_sec as u64 + crate::abi::SECS_1601_TO_1970) * crate::abi::TICKS_PER_SEC
        + (ts.tv_nsec as u64 + 50) / 100) as i64
}

/// An NT timeout (`LARGE_INTEGER*`: NULL = infinite; < 0 relative 100 ns; > 0 absolute system
/// time; 0 = poll) as a Mach-time deadline: `None` = forever, `Some(0)` = already passed.
pub fn deadline(timeout: Option<i64>) -> Option<u64> {
    let t = timeout?;
    if t == i64::MAX {
        // TIMEOUT_INFINITE as a value
        return None;
    }
    if t == 0 {
        return Some(0);
    }
    let rel = if t < 0 {
        t.unsigned_abs()
    } else {
        let now_sys = system_time_100ns();
        if t <= now_sys {
            return Some(0);
        }
        (t - now_sys) as u64
    };
    Some(now().saturating_add(ticks_from_100ns(rel)).max(1))
}

/// A thread's precise timer: a kqueue with an `EVFILT_USER` wake (ident 1, `EV_CLEAR`) and a
/// one-shot critical timer (ident 2) set per sleep. A trigger sent before the sleep stays
/// pending, so no wake is lost. `open`, `sleep` and `trigger` are per OS (`os/darwin.rs`;
/// an eventfd on Linux).
pub struct Kq(pub i32);

impl Kq {
    pub fn close(self) {
        // SAFETY: our descriptor.
        unsafe { libc::close(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    #[test]
    fn slices_end_short_of_the_deadline_until_the_tail() {
        assert_eq!(slice_until(0, 1_000, 100), 750);
        assert_eq!(slice_until(900, 1_000, 100), 1_000);
        assert_eq!(slice_until(1_000, 1_000, 100), 1_000);
        assert_eq!(slice_until(1_200, 1_000, 100), 1_000);
    }

    #[test]
    fn a_sliced_wait_times_out_on_time_and_wakes_early() {
        let w = AtomicU32::new(0);
        let t = Instant::now();
        let d = now() + ticks_from_100ns(30_000); // 3 ms
        assert_eq!(wait_sliced(&w, 0, false, Some(d)), Woke::Timeout);
        assert!(t.elapsed() >= Duration::from_millis(3));
        assert!(now() >= d);
        let w = Arc::new(AtomicU32::new(0));
        let w2 = w.clone();
        let waker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            w2.store(1, Ordering::Release);
            wake_one(&w2, false);
        });
        let t = Instant::now();
        let d = now() + ticks_from_100ns(10_000_000); // 1 s
        assert_eq!(wait_sliced(&w, 0, false, Some(d)), Woke::Woken);
        assert!(t.elapsed() < Duration::from_millis(900));
        waker.join().unwrap();
        // the word already changed: no sleep at all
        let t = Instant::now();
        assert_eq!(wait_sliced(&w, 0, false, Some(d)), Woke::Woken);
        assert!(t.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn wait_times_out_and_wakes() {
        let w = AtomicU32::new(0);
        // the stopwatch starts before the deadline is taken, so an on-time wake measures >= 2 ms
        let t = Instant::now();
        let d = now() + ticks_from_100ns(20_000); // 2 ms
        assert_eq!(wait(&w, 0, false, Some(d)), Woke::Timeout);
        assert!(t.elapsed() >= Duration::from_millis(2));
        // value differs: returns at once
        assert_eq!(wait(&w, 1, false, None), Woke::Woken);
        let w = Arc::new(AtomicU32::new(0));
        let w2 = w.clone();
        let h = std::thread::spawn(move || {
            while w2.load(Ordering::Acquire) == 0 {
                wait(&w2, 0, false, None);
            }
        });
        std::thread::sleep(Duration::from_millis(5));
        w.store(1, Ordering::Release);
        wake_all(&w, false);
        h.join().unwrap();
    }

    #[test]
    fn kqueue_timer_is_precise_and_trigger_is_kept() {
        let kq = Kq::open().unwrap();
        let mut late = Vec::new();
        for _ in 0..5 {
            let t = Instant::now();
            let d = now() + ticks_from_100ns(50_000); // 5 ms
            assert_eq!(kq.sleep(Some(d)), Woke::Timeout);
            let e = t.elapsed();
            assert!(e >= Duration::from_millis(5), "{e:?}");
            late.push(e - Duration::from_millis(5));
        }
        late.sort();
        assert!(late[0] < Duration::from_millis(2), "{late:?}");
        Kq::trigger(kq.0);
        assert_eq!(
            kq.sleep(None),
            Woke::Woken,
            "a trigger before the sleep is kept"
        );
        kq.close();
    }

    #[test]
    fn deadlines() {
        assert_eq!(deadline(None), None);
        assert_eq!(deadline(Some(0)), Some(0));
        assert_eq!(deadline(Some(1)), Some(0), "absolute time in the past");
        let d = deadline(Some(-10_000_000)).unwrap();
        let rel = ticks_to_100ns(d - now());
        assert!(rel > 9_900_000 && rel <= 10_000_000, "{rel}");
        let abs = system_time_100ns() + 10_000_000;
        let d = deadline(Some(abs)).unwrap();
        let rel = ticks_to_100ns(d - now());
        assert!(rel > 9_000_000 && rel <= 10_000_000, "{rel}");
    }
}

/// The idle hooks are process-wide: tests that register them hold this, so they never run at
/// once (cargo runs tests in parallel).
#[cfg(test)]
pub(crate) static IDLE_HOOK_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod idle_hook_tests {
    use super::*;
    use core::cell::Cell;

    // The hooks are process-wide and other tests wait in parallel, so count this thread only.
    thread_local! {
        static ENTERS: Cell<usize> = const { Cell::new(0) };
        static LEAVES: Cell<usize> = const { Cell::new(0) };
    }
    extern "C" fn enter() {
        ENTERS.with(|c| c.set(c.get() + 1));
    }
    extern "C" fn leave() {
        LEAVES.with(|c| c.set(c.get() + 1));
    }

    /// vmmate idle tick: the registered hooks run around a blocking sleep (os_sync and kqueue)
    #[test]
    fn idle_hooks_run_around_blocking_sleeps() {
        let _one = IDLE_HOOK_TEST.lock().unwrap_or_else(|e| e.into_inner());
        vmm_nt_set_idle_hooks(Some(enter), Some(leave));
        let w = AtomicU32::new(0);
        let r = wait(&w, 0, false, Some(now() + 2_000_000)); // ~ms of Mach time
        assert_eq!(r, Woke::Timeout);
        let (e, l) = (ENTERS.with(Cell::get), LEAVES.with(Cell::get));
        assert!(e >= 1);
        assert_eq!(e, l);
        vmm_nt_set_idle_hooks(None, None);
    }
}
