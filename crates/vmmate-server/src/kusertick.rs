// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The wineserver's KUSER_SHARED_DATA tick with XNU leeway.
//!
//! Wine's main loop wakes on a hard 16 ms timeout to write KUSER's clocks while a client thread runs
//! (the idle tick, patches 0115/0116, parks it otherwise): about 64 wakeups a second that XNU cannot
//! fold into other wakeups. By default ([`DEFAULT_MS`]), or with `VMMATE_KUSER_TICK_LEEWAY_MS` set to 1..8,
//! the tick becomes a periodic kqueue timer of [`PERIOD_US`] (Windows' 15.625 ms clock interrupt) with
//! that much `NOTE_LEEWAY`, so the kernel may coalesce it; each step can land up to the leeway late.
//! fd.c (engine patch arm64ec/0080) owns only the kevent calls. `0`, or anything that is not digits: off (Wine's 16 ms timeout).
//!
//! C1 (docs/designs/c1-idle-unpark.md, engine patch arm64ec/0093): while that tick is parked, the first thread
//! that wakes writes the clocks itself and posts the unpark (below).

use crate::shmobj::EnvGet;
use core::sync::atomic::{AtomicU32, Ordering};

/// The tick period, microseconds.
pub const PERIOD_US: u32 = 15_625;
/// The largest leeway accepted, milliseconds (half a tick).
pub const MAX_MS: u32 = 8;
/// The leeway when the switch is unset, milliseconds.
pub const DEFAULT_MS: u32 = 4;

/// The leeway this environment asks for, microseconds; 0 = keep Wine's 16 ms timeout.
pub fn leeway_us(get: EnvGet) -> u32 {
    let Some(v) = get("VMMATE_KUSER_TICK_LEEWAY_MS") else {
        return DEFAULT_MS * 1000;
    };
    if v.is_empty() || v.len() > 6 || !v.iter().all(u8::is_ascii_digit) {
        return 0;
    }
    let ms = v.iter().fold(0u32, |a, &c| a * 10 + (c - b'0') as u32);
    ms.min(MAX_MS) * 1000
}

/// fd.c, once when the kqueue loop starts: the leeway (microseconds) for the tick timer, 0 for none.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kuser_tick_leeway_us() -> u32 {
    leeway_us(&crate::shmobj::env)
}

/// fd.c: the tick timer's period, microseconds.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kuser_tick_period_us() -> u32 {
    PERIOD_US
}

// ---- C1: the first wake after a parked tick, without a round trip (docs/designs/c1-idle-unpark.md) ----
//
// While the idle tick is parked, a woken client thread writes KUSER's clocks itself from the host clock
// and posts the unpark without waiting for a reply. One writer at a time: the writer token
// (`crate::user::RW_KUSER_TOKEN` in vmmate-user-rw) says who may write.

/// The server ticks; only it writes the time.
pub const TOKEN_CLOSED: u32 = 0;
/// Parked; nobody writes.
pub const TOKEN_OPEN: u32 = 1;
/// Parked; the server writes.
pub const TOKEN_SERVER: u32 = 3;
/// Spins on another holder before the client posts a wake and yields.
pub const SPINS: u32 = 64;
/// A holder that keeps the token this long (100 ns units, 100 ms) is stopped, not dead: the client
/// falls back to the synchronous request.
pub const FALLBACK_100NS: i64 = 100 * 10_000;

/// 100 ns ticks from 1601-01-01 to 1970-01-01 (server/fd.c set_current_time).
pub const TICKS_1601_TO_1970: i64 = 86_400 * (369 * 365 + 89) * 10_000_000;

/// KUSER_SHARED_DATA offsets: TickCountLowDeprecated, InterruptTime, SystemTime, TickCount
/// (each KSYSTEM_TIME: LowPart, High1Time, High2Time).
pub const KU_TICK_LOW: usize = 0x0;
pub const KU_INTERRUPT_TIME: usize = 0x8;
pub const KU_SYSTEM_TIME: usize = 0x14;
pub const KU_TICK_COUNT: usize = 0x320;
/// The bytes a writable view must cover.
pub const KU_SIZE: usize = KU_TICK_COUNT + 12;

/// Client thread `tid`'s token value; None for an id that cannot hold it (Wine ids are multiples of 4).
#[inline]
pub fn client_token(tid: u32) -> Option<u32> {
    (tid >= 4 && tid & 3 == 0).then_some(tid | 2)
}

/// The client thread whose token `v` is, if a client holds it.
#[inline]
pub fn holder(v: u32) -> Option<u32> {
    (v >= 4 && v & 3 == 2).then_some(v & !3)
}

/// Whether woken clients write the parked clock themselves: on unless `VMMATE_IDLE_UNPARK` is `0`.
pub fn unpark_enabled(get: EnvGet) -> bool {
    get("VMMATE_IDLE_UNPARK").is_none_or(|v| v != b"0")
}

/// fd.c, once at start: whether the server announces `FEAT_KUSER_UNPARK`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_kuser_unpark_on() -> i32 {
    unpark_enabled(&crate::shmobj::env) as i32
}

/// Server: take the token (open while `parked`, closed while ticking) before reading the clock and
/// writing (false: a client holds it and writes a later time, skip).
#[inline]
pub fn server_take(t: &AtomicU32, parked: bool) -> bool {
    let from = if parked { TOKEN_OPEN } else { TOKEN_CLOSED };
    t.compare_exchange(from, TOKEN_SERVER, Ordering::Acquire, Ordering::Relaxed)
        .is_ok()
}

/// Server: give the token back after a write, open (still parked) or closed (ticking again).
#[inline]
pub fn server_give(t: &AtomicU32, open: bool) {
    t.store(
        if open { TOKEN_OPEN } else { TOKEN_CLOSED },
        Ordering::Release,
    );
}

/// Server: open the token at park (false: a ticking client is writing, park at a later scan).
#[inline]
pub fn server_open(t: &AtomicU32) -> bool {
    t.compare_exchange(
        TOKEN_CLOSED,
        TOKEN_OPEN,
        Ordering::AcqRel,
        Ordering::Relaxed,
    )
    .is_ok()
}

/// Server: take back the token of client `tid`, whose thread is gone, leaving it open (`parked`) or
/// closed (true: reaped; the caller rewrites the time).
#[inline]
pub fn reap(t: &AtomicU32, tid: u32, parked: bool) -> bool {
    let to = if parked { TOKEN_OPEN } else { TOKEN_CLOSED };
    client_token(tid).is_some_and(|v| {
        t.compare_exchange(v, to, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    })
}

/// How long a dead holder (thread object gone or TERMINATED) keeps the token before the server takes
/// it back (100 ns units, 100 ms). A TerminateThread'd holder is TERMINATED before its SIGQUIT, which it
/// has blocked while it writes, so it may still be finishing its stores: the wait covers that.
pub const REAP_DEAD_100NS: i64 = 100 * 10_000;
/// How long any holder keeps the same take of the token before the server takes it back and logs
/// (1 s): a dead holder whose thread id was reused, or one stopped mid-write.
pub const REAP_ANY_100NS: i64 = 10_000_000;

/// Server-side age of the token's current take: the holder value, the take's generation (every
/// client take bumps [`crate::user::RW_KUSER_GEN`]) and the server time it was first seen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reaper {
    pub value: u32,
    pub gen_: u32,
    pub since: i64,
}

impl Reaper {
    /// Each scan: `dead` when the holder's thread object is gone or TERMINATED. 0: kept; 1: a dead
    /// holder reaped; 2: a holder reaped after [`REAP_ANY_100NS`]. The token is left open while
    /// `parked`, closed while ticking. On 1 or 2 the caller rewrites the time (a half-written pair is
    /// whole again).
    pub fn check(
        &mut self,
        t: &AtomicU32,
        gen_: &AtomicU32,
        now: i64,
        dead: bool,
        parked: bool,
    ) -> i32 {
        let v = t.load(Ordering::Acquire);
        let g = gen_.load(Ordering::Acquire);
        let Some(tid) = holder(v) else {
            *self = Reaper::default();
            return 0;
        };
        if (v, g) != (self.value, self.gen_) {
            *self = Reaper {
                value: v,
                gen_: g,
                since: now,
            };
            return 0;
        }
        let held = now - self.since;
        if !(held >= REAP_ANY_100NS || (dead && held >= REAP_DEAD_100NS)) {
            return 0;
        }
        *self = Reaper::default();
        if !reap(t, tid, parked) {
            return 0;
        }
        if dead && held < REAP_ANY_100NS { 1 } else { 2 }
    }
}

/// The host clock as the server reads it: (system time, interrupt time), 100 ns units.
pub fn host_times() -> (i64, i64) {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: gettimeofday into a live local, no time zone.
    unsafe { libc::gettimeofday(&mut tv, core::ptr::null_mut()) };
    let sys = tv.tv_sec * 10_000_000 + tv.tv_usec as i64 * 10 + TICKS_1601_TO_1970;
    (sys, monotonic_100ns())
}

/// server/request.c monotonic_counter on macOS, bit for bit (u64 arithmetic, two divisions).
#[cfg(target_os = "macos")]
pub fn monotonic_100ns() -> i64 {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    static TB: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    let mut tb = TB.load(Ordering::Relaxed);
    if tb == 0 {
        let mut i = Timebase { numer: 0, denom: 0 };
        // SAFETY: libSystem call into a live local.
        unsafe { mach_timebase_info(&mut i) };
        tb = ((i.numer as u64) << 32) | i.denom.max(1) as u64;
        TB.store(tb, Ordering::Relaxed);
    }
    // SAFETY: plain libSystem clock read.
    let t = unsafe { mach_continuous_time() };
    (t.wrapping_mul(tb >> 32) / (tb & 0xffff_ffff) / 100) as i64
}

/// server/request.c monotonic_counter elsewhere: CLOCK_BOOTTIME, else CLOCK_MONOTONIC.
#[cfg(not(target_os = "macos"))]
pub fn monotonic_100ns() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime into a live local.
    if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) } != 0 {
        // SAFETY: as above.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    }
    ts.tv_sec * 10_000_000 + ts.tv_nsec / 100
}

/// # Safety
/// `base + off` is a 4-aligned word of a live writable KUSER view.
#[inline(always)]
unsafe fn word<'a>(base: *mut u8, off: usize) -> &'a AtomicU32 {
    // SAFETY: caller contract.
    unsafe { &*(base.add(off) as *const AtomicU32) }
}

/// A KSYSTEM_TIME store in Wine's order (High2Time, LowPart, High1Time; sequentially consistent, as
/// server/fd.c's atomic stores on arm64).
///
/// # Safety
/// As [`word`], for the 12 bytes at `off`.
unsafe fn store_time(base: *mut u8, off: usize, v: i64) {
    // SAFETY: caller contract.
    unsafe {
        word(base, off + 8).store((v >> 32) as u32, Ordering::SeqCst);
        word(base, off).store(v as u32, Ordering::SeqCst);
        word(base, off + 4).store((v >> 32) as u32, Ordering::SeqCst);
    }
}

/// A KSYSTEM_TIME read (None: torn, a writer died mid-store).
///
/// # Safety
/// As [`store_time`].
pub unsafe fn load_time(base: *mut u8, off: usize) -> Option<i64> {
    // SAFETY: caller contract.
    let (h1, lo, h2) = unsafe {
        (
            word(base, off + 4).load(Ordering::SeqCst),
            word(base, off).load(Ordering::SeqCst),
            word(base, off + 8).load(Ordering::SeqCst),
        )
    };
    (h1 == h2).then_some(((h1 as i64) << 32) | lo as i64)
}

/// Write KUSER's clocks as server/fd.c set_user_shared_data_time does (not the time zone bias). The
/// interrupt time never steps back past what the page holds.
///
/// # Safety
/// `base` is a live writable KUSER view of [`KU_SIZE`] bytes or more, 4-aligned, and the caller holds the
/// writer token.
pub unsafe fn write_times(base: *mut u8, sys: i64, mono: i64) {
    // SAFETY: caller contract.
    unsafe {
        let mono = load_time(base, KU_INTERRUPT_TIME).map_or(mono, |old| old.max(mono));
        let tick = mono / 10_000;
        store_time(base, KU_SYSTEM_TIME, sys);
        store_time(base, KU_INTERRUPT_TIME, mono);
        store_time(base, KU_TICK_COUNT, tick);
        word(base, KU_TICK_LOW).store(tick as u32, Ordering::SeqCst);
    }
}

/// One attempt of a woken client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Try {
    /// It held the token and wrote the host clock: post the unpark.
    Wrote,
    /// The server closed the token (ticking, a fresh time written first): nothing to do.
    Closed,
    /// Another writer holds the token.
    Busy,
    /// It cannot write (bad id, or a nested attempt of the holder itself): the synchronous request.
    Unavailable,
}

/// # Safety
/// As [`write_times`], without the token (this takes it).
pub unsafe fn client_try(
    t: &AtomicU32,
    gen_: &AtomicU32,
    tid: u32,
    kuser: *mut u8,
    clock: &dyn Fn() -> (i64, i64),
) -> Try {
    let Some(me) = client_token(tid) else {
        return Try::Unavailable;
    };
    for _ in 0..SPINS {
        match t.compare_exchange(TOKEN_OPEN, me, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                gen_.fetch_add(1, Ordering::AcqRel);
                let (sys, mono) = clock();
                // SAFETY: caller contract; the token is ours.
                unsafe { write_times(kuser, sys, mono) };
                // a failed release: the server reaped us as dead (it rewrites the time)
                let _ = t.compare_exchange(me, TOKEN_OPEN, Ordering::Release, Ordering::Relaxed);
                return Try::Wrote;
            }
            Err(TOKEN_CLOSED) => return Try::Closed,
            Err(v) if v == me => return Try::Unavailable,
            Err(_) => core::hint::spin_loop(),
        }
    }
    Try::Busy
}

/// What a wake on a ticking clock did ([`client_fresh`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fresh {
    /// The page holds a time no more than [`FRESH_LAG_100NS`] before the wake: written now, by a later
    /// writer, or fresh already.
    Done,
    /// The token is open: the clock parked, take the parked path ([`client_unpark`]).
    Parked,
    /// The page lags and no [`Section`] holds the thread's signals (J1 off): write it on the masked path.
    Masked,
    /// Another writer held the token through every spin (it writes about now), or the id cannot hold it.
    Skipped,
}

/// A wake refreshes KUSER only when the page lags it by more than this (1 ms): the server's tick
/// writes at most every 16 ms, so without it almost every wake wrote the page.
pub const FRESH_LAG_100NS: i64 = 10_000;

/// The signal bracket around a client's hold of the ticking token (C1 rule 8): `enter` before the take,
/// `leave` (with what `enter` returned) after the release. In ntdll it is J1's depth (SIGUSR1, SIGUSR2
/// and SIGINT deferred) and K8c's held count (SIGQUIT), no system call; both async-signal-safe.
pub struct Section<'a> {
    pub enter: &'a dyn Fn() -> u32,
    pub leave: &'a dyn Fn(u32),
}

fn no_enter() -> u32 {
    0
}

fn no_leave(_: u32) {}

/// For a caller that holds the signals blocked itself ([`client_unpark`]'s).
pub const MASKED: Section<'static> = Section {
    enter: &no_enter,
    leave: &no_leave,
};

/// Every wake on a ticking clock (docs/designs/c1-idle-unpark.md rule 8): the server writes KUSER at most
/// once a tick, and a thread's own timeout or wake is not on its cadence (Windows' timer expiry is), so
/// a thread that measures an interval from a wake would see up to a tick less. `now` is the monotonic
/// clock alone (the wake); when the page lags it by more than [`FRESH_LAG_100NS`], take the closed token
/// inside `sec`, write the host clock, give it back. No post, no system call; without `sec`,
/// [`Fresh::Masked`].
///
/// # Safety
/// As [`client_try`].
pub unsafe fn client_fresh(
    t: &AtomicU32,
    gen_: &AtomicU32,
    tid: u32,
    kuser: *mut u8,
    clock: &dyn Fn() -> (i64, i64),
    now: &dyn Fn() -> i64,
    sec: Option<&Section>,
) -> Fresh {
    let Some(me) = client_token(tid) else {
        return Fresh::Skipped;
    };
    let wake = now();
    let fresh = || {
        // SAFETY: caller contract (a read of the live page).
        unsafe { load_time(kuser, KU_INTERRUPT_TIME) }.is_some_and(|v| v + FRESH_LAG_100NS >= wake)
    };
    if t.load(Ordering::Acquire) == TOKEN_OPEN {
        return Fresh::Parked;
    }
    if fresh() {
        return Fresh::Done;
    }
    let Some(sec) = sec else {
        return Fresh::Masked;
    };
    let held = (sec.enter)();
    let mut f = Fresh::Skipped;
    for _ in 0..SPINS {
        match t.compare_exchange(TOKEN_CLOSED, me, Ordering::Acquire, Ordering::Acquire) {
            Ok(_) => {
                gen_.fetch_add(1, Ordering::AcqRel);
                let (sys, mono) = clock();
                // SAFETY: caller contract; the token is ours.
                unsafe { write_times(kuser, sys, mono) };
                let _ = t.compare_exchange(me, TOKEN_CLOSED, Ordering::Release, Ordering::Relaxed);
                f = Fresh::Done;
                break;
            }
            Err(TOKEN_OPEN) => {
                f = Fresh::Parked;
                break;
            }
            Err(v) if v == me => break,
            Err(_) if fresh() => {
                f = Fresh::Done;
                break;
            }
            Err(_) => core::hint::spin_loop(),
        }
    }
    (sec.leave)(held);
    f
}

/// A woken client while the clock is parked: write the time, then `post` the unpark. Another holder:
/// `post` one wake (a dead holder is reaped in a later iteration), then `pause` until it is done. The
/// server closed the token: done if the page holds a time no older than this call's start (the unpark
/// may have read its clock before this thread woke). true: the page holds a time no older than this
/// call's start; false: send the synchronous request.
///
/// # Safety
/// As [`client_try`].
pub unsafe fn client_unpark(
    t: &AtomicU32,
    gen_: &AtomicU32,
    tid: u32,
    kuser: *mut u8,
    clock: &dyn Fn() -> (i64, i64),
    post: &mut dyn FnMut(),
    pause: &dyn Fn(),
) -> bool {
    let mut posted = false;
    let mut since = None;
    loop {
        // SAFETY: caller contract.
        match unsafe { client_try(t, gen_, tid, kuser, clock) } {
            Try::Wrote => {
                post();
                return true;
            }
            // the server unparked: refresh the ticking clock as every wake does (the unpark may have
            // read its clock before this thread woke); parked again meanwhile: once more
            // SAFETY: caller contract.
            Try::Closed => match unsafe {
                client_fresh(t, gen_, tid, kuser, clock, &|| clock().1, Some(&MASKED))
            } {
                Fresh::Done => return true,
                Fresh::Parked => continue,
                Fresh::Masked | Fresh::Skipped => {}
            },
            Try::Unavailable => return false,
            Try::Busy => {}
        }
        let now = clock().1;
        let start = *since.get_or_insert(now);
        if !posted {
            post();
            posted = true;
        } else if now - start >= FALLBACK_100NS {
            return false;
        } else {
            pause();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(k: &'static str, v: &'static [u8]) -> impl Fn(&str) -> Option<&'static [u8]> {
        move |name| (name == k).then_some(v)
    }

    #[test]
    fn parses_and_clamps() {
        assert_eq!(leeway_us(&|_| None), DEFAULT_MS * 1000);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"0")), 0);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"4")), 4000);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"2")), 2000);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"50")), 8000);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"4ms")), 0);
        assert_eq!(leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"")), 0);
        assert_eq!(
            leeway_us(&with("VMMATE_KUSER_TICK_LEEWAY_MS", b"9999999")),
            0
        );
    }
    // ---- C1 ----

    #[test]
    fn tokens_and_switch() {
        assert_eq!(client_token(0), None);
        assert_eq!(client_token(2), None);
        assert_eq!(client_token(5), None);
        assert_eq!(client_token(4), Some(6));
        assert_eq!(client_token(0x124), Some(0x126));
        for v in [TOKEN_CLOSED, TOKEN_OPEN, TOKEN_SERVER, 2, 5, 0x124] {
            assert_eq!(holder(v), None, "{v:#x}");
        }
        assert_eq!(holder(0x126), Some(0x124));
        assert!(unpark_enabled(&|_| None));
        assert!(!unpark_enabled(&with("VMMATE_IDLE_UNPARK", b"0")));
        assert!(unpark_enabled(&with("VMMATE_IDLE_UNPARK", b"1")));
    }

    #[repr(align(16))]
    struct Page([u8; 4096]);

    fn page() -> Box<Page> {
        Box::new(Page([0; 4096]))
    }

    fn read(p: &mut Page, off: usize) -> i64 {
        loop {
            // SAFETY: a live page.
            if let Some(v) = unsafe { load_time(p.0.as_mut_ptr(), off) } {
                return v;
            }
        }
    }

    #[test]
    fn writes_the_servers_layout_and_never_steps_back() {
        let mut p = page();
        let b = p.0.as_mut_ptr();
        let (sys, mono) = (0x0001_d9a2_1234_5678i64, 0x0000_0012_3456_789ai64);
        // SAFETY: a live page; single thread.
        unsafe { write_times(b, sys, mono) };
        let w = |o: usize| u32::from_le_bytes(p.0[o..o + 4].try_into().unwrap());
        assert_eq!(
            (w(0x14), w(0x18), w(0x1c)),
            (sys as u32, (sys >> 32) as u32, (sys >> 32) as u32)
        );
        assert_eq!(
            (w(0x8), w(0xc), w(0x10)),
            (mono as u32, (mono >> 32) as u32, (mono >> 32) as u32)
        );
        let tick = mono / 10_000;
        assert_eq!(
            (w(0x320), w(0x324), w(0x328)),
            (tick as u32, (tick >> 32) as u32, (tick >> 32) as u32)
        );
        assert_eq!(w(0), tick as u32);
        // an earlier clock reading does not move the interrupt time back
        // SAFETY: as above.
        unsafe { write_times(p.0.as_mut_ptr(), sys + 1, mono - 50) };
        assert_eq!(read(&mut p, KU_INTERRUPT_TIME), mono);
        assert_eq!(read(&mut p, KU_SYSTEM_TIME), sys + 1);
        // a torn pair (a writer died mid-store) is not a bound
        p.0[0xc] ^= 1;
        let mut q = page();
        // SAFETY: as above.
        unsafe { assert_eq!(load_time(p.0.as_mut_ptr(), KU_INTERRUPT_TIME), None) };
        // SAFETY: as above.
        unsafe { write_times(q.0.as_mut_ptr(), sys, 7) };
        assert_eq!(read(&mut q, KU_INTERRUPT_TIME), 7);
    }

    #[test]
    fn host_clock_is_the_servers() {
        let (s1, m1) = host_times();
        let (s2, m2) = host_times();
        assert!(m1 > 0 && m2 >= m1 && s2 >= s1);
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
            / 100;
        assert!((s2 - TICKS_1601_TO_1970 - unix).abs() < 10_000_000);
    }

    #[test]
    fn one_attempt_follows_the_token() {
        let mut p = page();
        let b = p.0.as_mut_ptr();
        let t = AtomicU32::new(TOKEN_OPEN);
        let g = AtomicU32::new(0);
        let clock = || (100, 200_000);
        // SAFETY: a live page.
        unsafe {
            assert_eq!(client_try(&t, &g, 0x20, b, &clock), Try::Wrote);
            assert_eq!(
                (t.load(Ordering::Relaxed), g.load(Ordering::Relaxed)),
                (TOKEN_OPEN, 1)
            );
            t.store(TOKEN_CLOSED, Ordering::Relaxed);
            assert_eq!(client_try(&t, &g, 0x20, b, &clock), Try::Closed);
            t.store(TOKEN_SERVER, Ordering::Relaxed);
            assert_eq!(client_try(&t, &g, 0x20, b, &clock), Try::Busy);
            t.store(0x26, Ordering::Relaxed);
            assert_eq!(client_try(&t, &g, 0x20, b, &clock), Try::Busy);
            assert_eq!(client_try(&t, &g, 0x24, b, &clock), Try::Unavailable);
            t.store(TOKEN_OPEN, Ordering::Relaxed);
            assert_eq!(client_try(&t, &g, 3, b, &clock), Try::Unavailable);
        }
        assert_eq!(read(&mut p, KU_INTERRUPT_TIME), 200_000);
        assert_eq!(g.load(Ordering::Relaxed), 1);
        // server side: take, give, reap only the named holder
        assert!(server_take(&t, true));
        assert!(!server_take(&t, true));
        server_give(&t, true);
        t.store(0x26, Ordering::Relaxed);
        assert!(!server_take(&t, true));
        assert!(!server_take(&t, false));
        assert!(!reap(&t, 0x20, true));
        assert!(reap(&t, 0x24, true));
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_OPEN);
        server_give(&t, false);
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_CLOSED);
        // ticking: the server takes the closed token; park opens only a free closed token
        assert!(server_take(&t, false));
        assert!(!server_open(&t));
        server_give(&t, false);
        t.store(0x26, Ordering::Relaxed);
        assert!(!server_open(&t));
        assert!(reap(&t, 0x24, false));
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_CLOSED);
        assert!(server_open(&t));
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_OPEN);
    }

    #[test]
    fn a_terminated_holder_still_writing_is_not_reaped() {
        let t = AtomicU32::new(0x26);
        let g = AtomicU32::new(5);
        let mut r = Reaper::default();
        // first sight, then dead but younger than REAP_DEAD_100NS: kept (it may still be storing)
        assert_eq!(r.check(&t, &g, 1_000, true, true), 0);
        assert_eq!(r.check(&t, &g, 1_000 + REAP_DEAD_100NS - 1, true, true), 0);
        assert_eq!(t.load(Ordering::Relaxed), 0x26);
        // a new take (generation moved) restarts the age
        g.store(6, Ordering::Relaxed);
        assert_eq!(r.check(&t, &g, 1_000 + REAP_DEAD_100NS, true, true), 0);
        assert_eq!(
            r.check(&t, &g, 1_000 + 2 * REAP_DEAD_100NS - 1, true, true),
            0
        );
        // dead and old enough: reaped
        assert_eq!(r.check(&t, &g, 1_000 + 2 * REAP_DEAD_100NS, true, true), 1);
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_OPEN);
        // a live holder (or a dead one whose id was reused) is kept up to REAP_ANY_100NS, then reaped
        t.store(0x26, Ordering::Relaxed);
        assert_eq!(r.check(&t, &g, 0, false, true), 0);
        assert_eq!(r.check(&t, &g, REAP_ANY_100NS - 1, false, true), 0);
        assert_eq!(r.check(&t, &g, REAP_ANY_100NS, false, true), 2);
        assert_eq!(t.load(Ordering::Relaxed), TOKEN_OPEN);
        // no holder: nothing, and the age resets
        assert_eq!(r.check(&t, &g, 5 * REAP_ANY_100NS, true, true), 0);
        assert_eq!(r, Reaper::default());
        t.store(TOKEN_SERVER, Ordering::Relaxed);
        assert_eq!(r.check(&t, &g, 6 * REAP_ANY_100NS, true, true), 0);
    }

    #[test]
    fn a_busy_token_posts_one_wake_then_waits_or_falls_back() {
        let mut p = page();
        let b = p.0.as_mut_ptr();
        let t = AtomicU32::new(0x26);
        let g = AtomicU32::new(0);
        let posts = core::cell::Cell::new(0);
        let pauses = core::cell::Cell::new(0);
        let mut post = || posts.set(posts.get() + 1);
        // the holder releases after three pauses
        let pause = || {
            pauses.set(pauses.get() + 1);
            if pauses.get() == 3 {
                t.store(TOKEN_OPEN, Ordering::Release);
            }
        };
        // SAFETY: a live page.
        assert!(unsafe { client_unpark(&t, &g, 0x20, b, &host_times, &mut post, &pause) });
        assert_eq!((posts.get(), pauses.get()), (2, 3));
        // a holder that never lets go: the synchronous request after FALLBACK_100NS
        t.store(0x26, Ordering::Relaxed);
        let now = core::cell::Cell::new(0i64);
        let clock = || {
            now.set(now.get() + FALLBACK_100NS / 4);
            (0, now.get())
        };
        posts.set(0);
        let mut post = || posts.set(posts.get() + 1);
        // SAFETY: as above.
        assert!(!unsafe { client_unpark(&t, &g, 0x20, b, &clock, &mut post, &|| ()) });
        assert_eq!(posts.get(), 1);
        // the server closed it with a time newer than the wake: nothing to post or write
        t.store(TOKEN_CLOSED, Ordering::Relaxed);
        posts.set(0);
        let mut post = || posts.set(posts.get() + 1);
        let fixed = |v: i64| move || (0, v);
        let mut q = page();
        let b = q.0.as_mut_ptr();
        // SAFETY: as above.
        unsafe { write_times(b, 0, 1_000_000) };
        let g0 = g.load(Ordering::Relaxed);
        // SAFETY: as above.
        assert!(unsafe { client_unpark(&t, &g, 0x20, b, &fixed(999_999), &mut post, &|| ()) });
        assert_eq!(g.load(Ordering::Relaxed), g0);
        // ... closed with a time at most 1 ms older than the wake: nothing to write either
        // SAFETY: as above.
        assert!(unsafe { client_unpark(&t, &g, 0x20, b, &fixed(1_010_000), &mut post, &|| ()) });
        assert_eq!(g.load(Ordering::Relaxed), g0);
        // ... closed with a time more than 1 ms older than the wake (the unpark read its clock first):
        // this thread writes the ticking clock itself, no post, the token stays closed
        // SAFETY: as above.
        assert!(unsafe { client_unpark(&t, &g, 0x20, b, &fixed(1_010_001), &mut post, &|| ()) });
        assert_eq!(read(&mut q, KU_INTERRUPT_TIME), 1_010_001);
        assert_eq!((posts.get(), t.load(Ordering::Relaxed)), (0, TOKEN_CLOSED));
    }

    /// The kernel32:sync regression (sync.c:1742, 27-29 Nov): `now = GetTickCount()` right after a wake
    /// from the parked clock (this thread wrote the time itself), the server unparking 9 ms later (its
    /// post's latency) and ticking from there, then a 100 ms wait on the thread's own timer and `then =
    /// GetTickCount()` on the ticking clock. Without the ticking-wake refresh the interval reads 89 ms
    /// (the observed 83-93); with it, every wake leaves TickCount and InterruptTime at or after the wake.
    #[test]
    fn ticking_wake_refreshes_a_page_a_tick_old() {
        const TICK: i64 = 160_000; // 16 ms, the server's timeout tick
        let g = AtomicU32::new(0);
        let wake0 = 50_000_000i64;
        let unpark = wake0 + 90_000; // + 9 ms
        let wake1 = wake0 + 1_000_000; // + 100 ms
        let server_last = |at: i64| unpark + (at - unpark) / TICK * TICK;
        for refresh in [false, true] {
            let mut p = page();
            let b = p.0.as_mut_ptr();
            let t = AtomicU32::new(TOKEN_OPEN);
            let mut post = || ();
            // the wake from the parked clock: this thread writes wake0 and posts
            // SAFETY: a live page.
            assert!(unsafe {
                client_unpark(&t, &g, 0x20, b, &move || (0, wake0), &mut post, &|| ())
            });
            let now = read(&mut p, KU_TICK_COUNT);
            // the server unparks at `unpark`, then ticks; its last write before wake1
            assert!(server_take(&t, true));
            server_give(&t, false);
            for at in [unpark, wake1] {
                assert!(server_take(&t, false));
                // SAFETY: as above; the server holds the token.
                unsafe { write_times(b, 0, server_last(at)) };
                server_give(&t, false);
            }
            if refresh {
                // SAFETY: as above.
                let f = unsafe {
                    client_fresh(
                        &t,
                        &g,
                        0x20,
                        b,
                        &move || (0, wake1),
                        &|| wake1,
                        Some(&MASKED),
                    )
                };
                assert_eq!(f, Fresh::Done);
                assert!(read(&mut p, KU_INTERRUPT_TIME) >= wake1);
                assert!(read(&mut p, KU_TICK_COUNT) >= wake1 / 10_000);
                // a later wake within 1 ms of the page writes nothing, and its error stays under 5 ms
                let gen0 = g.load(Ordering::Relaxed);
                let wake2 = read(&mut p, KU_INTERRUPT_TIME) + FRESH_LAG_100NS;
                // SAFETY: as above.
                let f = unsafe {
                    client_fresh(
                        &t,
                        &g,
                        0x20,
                        b,
                        &move || (0, wake2),
                        &|| wake2,
                        Some(&MASKED),
                    )
                };
                assert_eq!((f, g.load(Ordering::Relaxed)), (Fresh::Done, gen0));
                let lag = wake2 - read(&mut p, KU_INTERRUPT_TIME);
                assert!(lag <= FRESH_LAG_100NS, "lag {lag}, sync.c allows 50 000");
            }
            let ms = read(&mut p, KU_TICK_COUNT) - now;
            if refresh {
                assert!((ms - 100).abs() < 5, "refreshed: {ms} ms");
            } else {
                assert_eq!(ms, 89, "the regression's shape");
            }
            assert_eq!(t.load(Ordering::Relaxed), TOKEN_CLOSED);
        }
    }

    #[test]
    fn a_ticking_wake_leaves_a_fresh_page_or_takes_the_parked_path() {
        let mut p = page();
        let b = p.0.as_mut_ptr();
        let t = AtomicU32::new(TOKEN_CLOSED);
        let g = AtomicU32::new(0);
        let at = |w: i64| move || (0, w);
        let m = Some(&MASKED);
        // SAFETY: a live page.
        unsafe {
            write_times(b, 0, 2_000_000);
            // at most 1 ms behind the wake: no write, with or without a section
            for w in [2_000_000, 2_000_000 + FRESH_LAG_100NS] {
                assert_eq!(client_fresh(&t, &g, 0x20, b, &at(w), &|| w, m), Fresh::Done);
                assert_eq!(
                    client_fresh(&t, &g, 0x20, b, &at(w), &|| w, None),
                    Fresh::Done
                );
            }
            assert_eq!(g.load(Ordering::Relaxed), 0);
            // further behind and no section (J1 off): the masked path
            let w = 2_000_001 + FRESH_LAG_100NS;
            assert_eq!(
                client_fresh(&t, &g, 0x20, b, &at(w), &|| w, None),
                Fresh::Masked
            );
            // the clock parked meanwhile, even with a fresh page
            t.store(TOKEN_OPEN, Ordering::Relaxed);
            assert_eq!(
                client_fresh(&t, &g, 0x20, b, &at(2_000_000), &|| 2_000_000, m),
                Fresh::Parked
            );
            // another writer through every spin, a bad id, the holder itself
            t.store(TOKEN_SERVER, Ordering::Relaxed);
            assert_eq!(
                client_fresh(&t, &g, 0x20, b, &at(3_000_000), &|| 3_000_000, m),
                Fresh::Skipped
            );
            assert_eq!(
                client_fresh(&t, &g, 3, b, &at(3_000_000), &|| 3_000_000, m),
                Fresh::Skipped
            );
            t.store(0x22, Ordering::Relaxed);
            assert_eq!(
                client_fresh(&t, &g, 0x20, b, &at(3_000_000), &|| 3_000_000, m),
                Fresh::Skipped
            );
            // the wake comes from the monotonic clock alone, the write from the host clock
            t.store(TOKEN_CLOSED, Ordering::Relaxed);
            assert_eq!(
                client_fresh(&t, &g, 0x20, b, &at(4_000_000), &|| 3_000_000, m),
                Fresh::Done
            );
        }
        assert_eq!(read(&mut p, KU_INTERRUPT_TIME), 4_000_000);
        assert_eq!(
            (g.load(Ordering::Relaxed), t.load(Ordering::Relaxed)),
            (1, TOKEN_CLOSED)
        );
    }

    /// Rule 8: a SIGUSR2 or SIGUSR1 that lands while a ticking wake holds the token
    /// waits for its release (the section: J1's depth in ntdll, modelled here as its handlers' check), so
    /// no handler suspends the thread or moves it out of its system call with the token held, and the
    /// page is whole after. Without the section both handlers run inside the hold.
    #[test]
    fn signals_in_the_token_section_wait_for_its_release() {
        use core::sync::atomic::{AtomicBool, AtomicPtr};
        static DEPTH: AtomicU32 = AtomicU32::new(0);
        static PENDING: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
        static TOKEN: AtomicPtr<AtomicU32> = AtomicPtr::new(core::ptr::null_mut());
        static RAN: AtomicU32 = AtomicU32::new(0);
        static HELD: AtomicU32 = AtomicU32::new(0);
        const SIGS: [i32; 2] = [libc::SIGUSR2, libc::SIGUSR1];
        const ME: u32 = 0x22;
        extern "C" fn handler(sig: i32) {
            let i = (sig == SIGS[1]) as usize;
            if DEPTH.load(Ordering::SeqCst) > 0 {
                PENDING[i].store(true, Ordering::SeqCst);
                return;
            }
            RAN.fetch_add(1, Ordering::SeqCst);
            // SAFETY: the test's token, alive while its signals are raised.
            if unsafe { &*TOKEN.load(Ordering::SeqCst) }.load(Ordering::SeqCst) == ME {
                HELD.fetch_add(1, Ordering::SeqCst);
            }
        }
        let raise = |sig| {
            // SAFETY: a signal to the calling thread, whose handler is installed.
            unsafe { libc::pthread_kill(libc::pthread_self(), sig) };
        };
        // SAFETY: sigaction is plain data; zero is a valid value.
        let mut old: [libc::sigaction; 2] = unsafe { core::mem::zeroed() };
        for (i, &sig) in SIGS.iter().enumerate() {
            // SAFETY: a plain handler; the old one is put back below.
            unsafe {
                let mut sa: libc::sigaction = core::mem::zeroed();
                sa.sa_sigaction = handler as extern "C" fn(i32) as usize;
                libc::sigemptyset(&mut sa.sa_mask);
                assert_eq!(libc::sigaction(sig, &sa, &mut old[i]), 0);
            }
        }
        let enter = || {
            DEPTH.fetch_add(1, Ordering::SeqCst);
            0
        };
        let leave = |_| {
            DEPTH.fetch_sub(1, Ordering::SeqCst);
            for (i, &sig) in SIGS.iter().enumerate() {
                if PENDING[i].swap(false, Ordering::SeqCst) {
                    raise(sig);
                }
            }
        };
        let j1 = Section {
            enter: &enter,
            leave: &leave,
        };
        for (sec, held) in [(&j1, 0), (&MASKED, 2)] {
            let mut p = page();
            let b = p.0.as_mut_ptr();
            let t = AtomicU32::new(TOKEN_CLOSED);
            let g = AtomicU32::new(0);
            TOKEN.store(&t as *const AtomicU32 as *mut AtomicU32, Ordering::SeqCst);
            RAN.store(0, Ordering::SeqCst);
            HELD.store(0, Ordering::SeqCst);
            // the host clock is read with the token held: both signals land there
            let clock = || {
                assert_eq!(t.load(Ordering::SeqCst), ME);
                SIGS.iter().for_each(|&s| raise(s));
                (0, 5_000_000)
            };
            // SAFETY: a live page.
            let f = unsafe { client_fresh(&t, &g, 0x20, b, &clock, &|| 5_000_000, Some(sec)) };
            TOKEN.store(core::ptr::null_mut(), Ordering::SeqCst);
            assert_eq!(f, Fresh::Done);
            assert_eq!(RAN.load(Ordering::SeqCst), 2, "both handlers ran");
            assert_eq!(
                HELD.load(Ordering::SeqCst),
                held,
                "handlers inside the hold"
            );
            assert_eq!(t.load(Ordering::SeqCst), TOKEN_CLOSED, "released");
            assert_eq!(
                // SAFETY: as above.
                unsafe { load_time(b, KU_INTERRUPT_TIME) },
                Some(5_000_000),
                "whole"
            );
        }
        for (i, &sig) in SIGS.iter().enumerate() {
            // SAFETY: the handlers this test replaced.
            unsafe { libc::sigaction(sig, &old[i], core::ptr::null_mut()) };
        }
    }

    /// The protocol under contention: a server that parks, writes while parked and unparks, clients that
    /// wake at random, a reader. One writer at a time, the interrupt time never steps back, and a client
    /// that returns true sees a time no older than its own wake.
    #[test]
    fn contention_one_writer_monotonic_fresh() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize};
        use std::time::{Duration, Instant};

        struct Shared {
            page: std::cell::UnsafeCell<Page>,
            token: AtomicU32,
            gen_: AtomicU32,
            writers: AtomicUsize,
            client_writes: AtomicUsize,
            stop: AtomicBool,
        }
        // SAFETY: the page is accessed only through atomics.
        unsafe impl Sync for Shared {}
        let s = Arc::new(Shared {
            page: std::cell::UnsafeCell::new(Page([0; 4096])),
            token: AtomicU32::new(TOKEN_CLOSED),
            gen_: AtomicU32::new(0),
            writers: AtomicUsize::new(0),
            client_writes: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let base = |s: &Shared| s.page.get() as *mut u8;
        let write = move |s: &Shared| {
            assert_eq!(s.writers.fetch_add(1, Ordering::SeqCst), 0, "two writers");
            let (sys, mono) = host_times();
            // SAFETY: the shared page; the caller holds the token.
            unsafe { write_times(base(s), sys, mono) };
            s.writers.fetch_sub(1, Ordering::SeqCst);
        };
        let server = {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut parked = false;
                let mut i = 0u32;
                while !s.stop.load(Ordering::Relaxed) {
                    i = i.wrapping_add(1);
                    if !parked {
                        if server_take(&s.token, false) {
                            write(&s);
                            server_give(&s.token, false);
                        }
                        if i.is_multiple_of(7) && server_open(&s.token) {
                            parked = true;
                        }
                    } else if server_take(&s.token, true) {
                        write(&s);
                        if i.is_multiple_of(3) {
                            server_give(&s.token, false);
                            parked = false;
                        } else {
                            server_give(&s.token, true);
                        }
                    }
                    std::thread::yield_now();
                }
            })
        };
        let reader = {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut last = 0i64;
                while !s.stop.load(Ordering::Relaxed) {
                    // SAFETY: the shared page, through atomics.
                    if let Some(v) = unsafe { load_time(base(&s), KU_INTERRUPT_TIME) } {
                        assert!(v >= last, "interrupt time stepped back: {v} after {last}");
                        last = v;
                    }
                }
            })
        };
        let clients: Vec<_> = (1..=4u32)
            .map(|n| {
                let s = s.clone();
                std::thread::spawn(move || {
                    let (mut wrote, mut fresh, mut sync) = (0u32, 0u32, 0u32);
                    let deadline = Instant::now() + Duration::from_secs(30);
                    let mut round = 0u32;
                    // at least 20 000 rounds, then on until some client took the write path (a loaded
                    // host can let the server win every race for a while)
                    while round < 20_000
                        || (s.client_writes.load(Ordering::Relaxed) == 0
                            && Instant::now() < deadline)
                    {
                        round += 1;
                        let wake = host_times().1;
                        let posted = core::cell::Cell::new(0u32);
                        let mut post = || posted.set(posted.get() + 1);
                        // a clock read while we hold the token runs inside the critical section: no server
                        // write may overlap it
                        let clock = || {
                            if s.token.load(Ordering::SeqCst) != (n * 4) | 2 {
                                return host_times();
                            }
                            assert_eq!(s.writers.fetch_add(1, Ordering::SeqCst), 0, "two writers");
                            let v = host_times();
                            s.writers.fetch_sub(1, Ordering::SeqCst);
                            v
                        };
                        // the C glue's order: a ticking wake refreshes; one that finds the clock parked
                        // takes the parked path
                        // SAFETY: the shared page.
                        let f = unsafe {
                            client_fresh(
                                &s.token,
                                &s.gen_,
                                n * 4,
                                base(&s),
                                &clock,
                                &|| clock().1,
                                Some(&MASKED),
                            )
                        };
                        if f == Fresh::Skipped {
                            sync += 1;
                            continue;
                        }
                        // SAFETY: the shared page.
                        let ok = f == Fresh::Done
                            || unsafe {
                                client_unpark(
                                    &s.token,
                                    &s.gen_,
                                    n * 4,
                                    base(&s),
                                    &clock,
                                    &mut post,
                                    &|| std::thread::yield_now(),
                                )
                            };
                        if !ok {
                            sync += 1;
                            continue;
                        }
                        let now = loop {
                            // SAFETY: the shared page, through atomics.
                            if let Some(v) = unsafe { load_time(base(&s), KU_INTERRUPT_TIME) } {
                                break v;
                            }
                        };
                        // the error a wake can leave: at most 1 ms, under sync.c's 5 ms
                        assert!(
                            now + FRESH_LAG_100NS >= wake,
                            "returned with {now} more than 1 ms before wake {wake}"
                        );
                        if posted.get() > 0 {
                            wrote += 1;
                            s.client_writes.fetch_add(1, Ordering::Relaxed);
                        } else {
                            fresh += 1;
                        }
                    }
                    (wrote, fresh, sync)
                })
            })
            .collect();
        let mut total = (0, 0, 0);
        for c in clients {
            let (w, f, y) = c.join().unwrap();
            total = (total.0 + w, total.1 + f, total.2 + y);
        }
        s.stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
        reader.join().unwrap();
        assert!(total.0 > 0, "the write path ran: {total:?}");
    }
}
