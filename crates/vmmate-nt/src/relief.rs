// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Idle malloc relief (docs/designs/footprint.md
//! "Idle malloc relief").
//!
//! libmalloc keeps the pages of freed blocks dirty in the process (they count in its
//! `phys_footprint`) until something asks for them back. Its space-efficient mode
//! (`MallocSpaceEfficient=1`) returns them on every free and costs 8-12 % CPU, so
//! instead one background thread per process calls `malloc_zone_pressure_relief(NULL, 0)`
//! (every zone, everything it can give) at two moments only:
//! - **after start-up:** the first time the process goes idle, i.e. its other threads used no
//!   more than [`IDLE_CPU_NS_PER_S`] of CPU for [`IDLE_MS`] (waiting for input: a caret timer
//!   and a display driver's redraws stay under it);
//! - **after large frees:** in an idle sample once its footprint grew by [`GROWTH_BYTES`] since
//!   the last relief (freed blocks never shrink the footprint, so growth is where new dirty free
//!   pages can be), or libmalloc's bytes in use fell by as much (frees of blocks that were
//!   already there at the last relief; `malloc_zone_statistics`, read only in idle samples),
//!   at most once per [`RATE_MS`]; reliefs that no work separates back off to one per
//!   [`MAX_RATE_MS`] (an idle app re-growing a cache it keeps). When the statistics cannot be
//!   read right after a relief, the in-use trigger waits for the next relief.
//!
//! Nothing runs on an application thread: no hook in malloc, free or any system call. The
//! thread is not a Wine thread (no TEB, no server connection, every signal blocked), sleeps
//! between samples (1 s while the process works, backing off to [`MAX_SLEEP_MS`] while it stays
//! idle, so an idle process sees one wakeup a minute from it) and reads only its own process's
//! CPU time (`getrusage`), footprint (`proc_pid_rusage` on itself) and, when idle, malloc's
//! statistics. It runs at background QoS; libmalloc's
//! locks are `os_unfair_lock`s, which lend the waiter's priority to the holder.
//!
//! One more idle job (INST1 part 2, default off, [`sleep_sample`]): in a process that defers
//! closes of registry key handles the thread wakes every second and sends the ones still
//! waiting. That is the only request it ever makes, over the registry ring's client (plain
//! pthread state, no TEB), and only with the `reg` piece of `VMMATE_INSTALL_FAST` on.
//!
//! [`Policy`] is the pure decision (host-tested); [`start`] the thread.

use core::sync::atomic::{AtomicBool, Ordering};

/// A sample in which the process's other threads used more CPU than this, per second of the
/// sample, counts as work (5 % of one core). Idle is the app's steady state, not "every thread
/// blocked": Notepad++ in a real Mac window uses about 30 ms/s while it waits for input (caret,
/// display driver), headless 3 ms/s; start-up and real work are far above. A relief in a
/// process that was lightly working costs a few ms at most once per [`RATE_MS`].
pub const IDLE_CPU_NS_PER_S: u64 = 50_000_000;
/// How long the process must stay under that before it counts as idle.
pub const IDLE_MS: u64 = 2_000;
/// The sample period while the process works (and until it has been idle for `IDLE_MS`).
pub const BUSY_SLEEP_MS: u64 = 1_000;
/// The longest sleep while it stays idle (doubling from `IDLE_MS`).
pub const MAX_SLEEP_MS: u64 = 64_000;
/// Footprint growth since the last relief that makes another one worth its cost.
pub const GROWTH_BYTES: u64 = 8 << 20;
/// Minimum time between two reliefs.
pub const RATE_MS: u64 = 30_000;
/// The longest gap between two reliefs that no work separated (the rate limit doubles after each
/// one, so an idle app that keeps re-growing the same cache is not relieved every 30 s).
pub const MAX_RATE_MS: u64 = 480_000;
/// Without a footprint reading (the call failed): the CPU time since the last relief that
/// stands in for growth.
pub const CPU_STAND_IN_NS: u64 = 1_000_000_000;

/// What the thread does after a sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Nothing,
    /// `First`: the start-up relief; `Growth`: a later one.
    Relieve(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    First,
    Growth,
}

/// The decision, fed one sample at a time: pure, so it is tested on the host.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    sleep_ms: u64,
    /// How long the process has stayed under the CPU allowance.
    quiet_ms: u64,
    /// This quiet period has been decided (relieved, or not worth it).
    handled: bool,
    relieved: bool,
    last_relief_ms: u64,
    /// Footprint right after the last relief.
    base_fp: u64,
    /// Other threads' CPU since the last relief (ns).
    cpu_since: u64,
    /// libmalloc's bytes in use right after the last relief (`None`: not known).
    base_in_use: Option<u64>,
    /// The current minimum gap between reliefs: [`RATE_MS`], doubled after each relief with no
    /// busy sample since the previous one, up to [`MAX_RATE_MS`].
    rate_ms: u64,
    /// A busy sample was seen since the last relief.
    worked: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self::new()
    }
}

impl Policy {
    pub const fn new() -> Policy {
        Policy {
            sleep_ms: BUSY_SLEEP_MS,
            quiet_ms: 0,
            handled: false,
            relieved: false,
            last_relief_ms: 0,
            base_fp: 0,
            cpu_since: 0,
            base_in_use: None,
            rate_ms: RATE_MS,
            worked: false,
        }
    }

    /// How long to sleep before the next sample.
    pub fn sleep_ms(&self) -> u64 {
        self.sleep_ms
    }

    /// One sample: `dt_ms` since the previous one, `cpu_ns` used by the process's other threads
    /// in it, its footprint now (`None`: unreadable), `now_ms` a monotonic clock.
    pub fn sample(&mut self, now_ms: u64, dt_ms: u64, cpu_ns: u64, fp: Option<u64>) -> Action {
        self.sample_with(now_ms, dt_ms, cpu_ns, fp, || None)
    }

    /// [`Policy::sample`] with libmalloc's bytes in use: `in_use` is called only in an idle
    /// sample after the first relief whose footprint did not grow (it takes the zones' locks).
    pub fn sample_with(
        &mut self,
        now_ms: u64,
        dt_ms: u64,
        cpu_ns: u64,
        fp: Option<u64>,
        in_use: impl FnOnce() -> Option<u64>,
    ) -> Action {
        let allowance = IDLE_CPU_NS_PER_S.saturating_mul(dt_ms.max(1)) / 1000;
        if cpu_ns > allowance {
            // only work counts for the stand-in: idle-level CPU (a caret, a display driver)
            // would add up to it in any long-lived process (delta review finding 1)
            self.cpu_since = self.cpu_since.saturating_add(cpu_ns);
            self.worked = true;
            self.rate_ms = RATE_MS;
            self.quiet_ms = 0;
            self.handled = false;
            self.sleep_ms = BUSY_SLEEP_MS;
            return Action::Nothing;
        }
        self.quiet_ms = self.quiet_ms.saturating_add(dt_ms);
        if self.quiet_ms < IDLE_MS {
            self.sleep_ms = BUSY_SLEEP_MS;
            return Action::Nothing;
        }
        if !self.relieved {
            return Action::Relieve(Why::First);
        }
        // growth is checked in every idle sample, not only at the busy -> idle edge: a short
        // burst inside a long idle sleep stays under the (dt-scaled) allowance but can still
        // have grown the heap (review finding 1)
        // or the heap gave back what it held at the last relief: frees of blocks allocated
        // before it never move the footprint, but leave dirty free pages
        let grew = match fp {
            Some(fp) => fp >= self.base_fp.saturating_add(GROWTH_BYTES),
            None => self.cpu_since >= CPU_STAND_IN_NS,
        } || self
            .base_in_use
            .is_some_and(|b| in_use().is_some_and(|u| u.saturating_add(GROWTH_BYTES) <= b));
        if grew {
            let next = self.last_relief_ms.saturating_add(self.rate_ms);
            if now_ms >= next {
                return Action::Relieve(Why::Growth);
            }
            // worth it, but too soon: look again when the rate limit allows
            self.sleep_ms = (next - now_ms).clamp(BUSY_SLEEP_MS, MAX_SLEEP_MS);
            return Action::Nothing;
        }
        self.sleep_ms = if self.handled {
            self.sleep_ms.saturating_mul(2).clamp(IDLE_MS, MAX_SLEEP_MS)
        } else {
            IDLE_MS
        };
        self.handled = true;
        Action::Nothing
    }

    /// The relief ran at `now_ms`; `fp_after` is the footprint right after it, `fp_before`
    /// the one the decision saw (the base when the second read fails: never 0, which would
    /// make every later idle sample look like growth).
    pub fn relieved(&mut self, now_ms: u64, fp_before: Option<u64>, fp_after: Option<u64>) {
        self.relieved = true;
        self.handled = true;
        self.last_relief_ms = now_ms;
        if !self.worked {
            self.rate_ms = self.rate_ms.saturating_mul(2).min(MAX_RATE_MS);
        }
        self.worked = false;
        if let Some(fp) = fp_after.or(fp_before) {
            self.base_fp = fp;
        }
        self.cpu_since = 0;
        self.sleep_ms = IDLE_MS;
    }

    /// libmalloc's bytes in use right after a relief (the base for the next drop).
    pub fn note_in_use(&mut self, in_use: Option<u64>) {
        self.base_in_use = in_use;
    }
}

/// libmalloc's bytes in use over every zone.
#[cfg(target_os = "macos")]
fn malloc_in_use() -> Option<u64> {
    // SAFETY: NULL zone = every zone, into a zeroed malloc_statistics_t.
    unsafe {
        let mut st: libc::malloc_statistics_t = core::mem::zeroed();
        libc::malloc_zone_statistics(core::ptr::null_mut(), &mut st);
        (st.size_in_use > 0).then_some(st.size_in_use as u64)
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// libmalloc: give back what `zone` (NULL: every zone) can, up to `goal` bytes (0: all).
    fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
}

/// The Linux test host (crate::host): glibc's bytes in use (`mallinfo2`).
#[cfg(target_os = "linux")]
fn malloc_in_use() -> Option<u64> {
    // SAFETY: plain glibc call.
    let mi = unsafe { libc::mallinfo2() };
    (mi.uordblks > 0).then_some(mi.uordblks as u64)
}

/// The Linux test host: glibc's `malloc_trim(0)` stands in for libmalloc's relief (it reports
/// whether it gave memory back, not how much: 0 bytes reported).
///
/// # Safety
/// None (a plain glibc call), `unsafe` as its Darwin namesake.
#[cfg(target_os = "linux")]
unsafe fn malloc_zone_pressure_relief(_zone: *mut libc::c_void, _goal: usize) -> usize {
    // SAFETY: plain glibc call, thread-safe.
    unsafe { libc::malloc_trim(0) };
    0
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Starts the relief thread once per process (ntdll's table install, patch 0059, on the main
/// thread before any PE code runs). Returns whether it runs. `flush_only`: no relief (it is
/// switched off), the thread only sends deferred registry closes ([`sleep_sample`]).
pub fn start(log: bool, flush_only: bool) -> bool {
    if STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    // SAFETY: a detached thread started with every signal blocked (Wine's handlers expect a
    // Wine thread), then the caller's mask restored; the argument is a plain integer.
    unsafe {
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        let mut attr: libc::pthread_attr_t = core::mem::zeroed();
        libc::pthread_attr_init(&mut attr);
        libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
        libc::pthread_attr_setstacksize(&mut attr, 64 << 10);
        let mut t: libc::pthread_t = core::mem::zeroed();
        let arg = log as usize | (flush_only as usize) << 1;
        let ok = libc::pthread_create(&mut t, &attr, main, arg as *mut libc::c_void) == 0;
        libc::pthread_attr_destroy(&mut attr);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
        ok
    }
}

/// The process's footprint (bytes), or `None` when proc_pid_rusage is refused.
#[cfg(target_os = "macos")]
fn footprint(pid: i32) -> Option<u64> {
    // SAFETY: proc_pid_rusage on our own pid into a zeroed local of the flavour's size.
    unsafe {
        let mut ri: libc::rusage_info_v2 = core::mem::zeroed();
        if libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V2,
            (&mut ri as *mut libc::rusage_info_v2).cast(),
        ) != 0
        {
            return None;
        }
        Some(ri.ri_phys_footprint)
    }
}

/// The Linux test host: the resident set (`/proc/self/statm`, second field, in pages) stands in
/// for Darwin's `phys_footprint`; `pid` is always our own.
#[cfg(target_os = "linux")]
fn footprint(_pid: i32) -> Option<u64> {
    let mut buf = [0u8; 128];
    // SAFETY: open/read/close of a procfs file into a live local buffer.
    let n = unsafe {
        let fd = libc::open(
            c"/proc/self/statm".as_ptr(),
            libc::O_RDONLY | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return None;
        }
        let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
        libc::close(fd);
        n
    };
    let text = buf.get(..usize::try_from(n).ok()?)?;
    let pages = text
        .split(|&c| c == b' ')
        .nth(1)?
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .fold(0u64, |a, &c| a * 10 + u64::from(c - b'0'));
    // SAFETY: sysconf has no preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    (pages > 0).then_some(pages * page)
}

/// The process's CPU time (ns, every thread) from getrusage: microseconds by definition, so no
/// unit guess (rusage_info's times are Mach ticks today).
fn rusage_cpu() -> u64 {
    // SAFETY: getrusage into a zeroed local.
    unsafe {
        let mut ru: libc::rusage = core::mem::zeroed();
        if libc::getrusage(libc::RUSAGE_SELF, &mut ru) != 0 {
            return 0;
        }
        let tv = |t: libc::timeval| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1000;
        tv(ru.ru_utime).saturating_add(tv(ru.ru_stime))
    }
}

/// This thread's own CPU time (ns).
pub(crate) fn own_cpu() -> u64 {
    // SAFETY: clock_gettime into a zeroed local.
    unsafe {
        let mut ts: libc::timespec = core::mem::zeroed();
        if libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) != 0 {
            return 0;
        }
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    }
}

fn now_ms(tb: crate::mach::Timebase) -> u64 {
    (crate::mach::now() as u128 * tb.numer as u128 / tb.denom as u128 / 1_000_000) as u64
}

/// The sleep between two samples. INST1 part 2 (D, default off): in a process whose switch asks
/// for deferred closes of registry key handles (vmmate-server dclose.rs) the sleep is cut into pieces of
/// [`DQ_FLUSH_MS`], and after each piece closes still waiting are sent with one ping, so an idle
/// process's last closes reach the server within about a second. The samples and their timing
/// are unchanged; a process that defers nothing sleeps in one piece, as before.
fn sleep_sample(ms: u64) {
    let mut left = ms;
    while left > 0 {
        if !vmmate_server::client::dq_wanted() {
            return sleep_ms(left);
        }
        let piece = left.min(DQ_FLUSH_MS);
        sleep_ms(piece);
        left -= piece;
        vmmate_server::client::dq_idle_flush();
    }
}

/// How long a deferred close can wait in an idle process (see [`sleep_sample`]).
pub const DQ_FLUSH_MS: u64 = 1_000;

fn sleep_ms(ms: u64) {
    let mut ts = libc::timespec {
        tv_sec: (ms / 1000) as libc::time_t,
        tv_nsec: ((ms % 1000) * 1_000_000) as libc::c_long,
    };
    // SAFETY: nanosleep with owned timespecs; EINTR resumes with the remainder (signals are
    // blocked here anyway).
    unsafe {
        let mut rem: libc::timespec = core::mem::zeroed();
        while libc::nanosleep(&ts, &mut rem) != 0 && crate::host::errno() == libc::EINTR {
            ts = rem;
        }
    }
}

extern "C" fn main(arg: *mut libc::c_void) -> *mut libc::c_void {
    let log = arg as usize & 1 != 0;
    crate::host::background_qos();
    if arg as usize & 2 != 0 {
        loop {
            sleep_sample(BUSY_SLEEP_MS);
        }
    }
    // SAFETY: getpid has no preconditions.
    let pid = unsafe { libc::getpid() };
    let tb = crate::mach::timebase();
    let mut policy = Policy::new();
    let mut cpu0 = rusage_cpu();
    let mut own0 = own_cpu();
    let mut t0 = now_ms(tb);
    loop {
        sleep_sample(policy.sleep_ms());
        let t = now_ms(tb);
        let cpu = rusage_cpu();
        let fp = footprint(pid);
        let own = own_cpu();
        // the other threads' CPU: the process's minus this thread's (its sampling and reliefs)
        let others = cpu
            .saturating_sub(cpu0)
            .saturating_sub(own.saturating_sub(own0));
        let action = policy.sample_with(t, t.saturating_sub(t0), others, fp, malloc_in_use);
        (cpu0, own0, t0) = (cpu, own, t);
        if let Action::Relieve(why) = action {
            let c0 = own_cpu();
            // SAFETY: libmalloc's own entry point, thread-safe (it takes the zones' locks).
            let freed = unsafe { malloc_zone_pressure_relief(core::ptr::null_mut(), 0) };
            let c1 = own_cpu();
            let t1 = now_ms(tb);
            let fp1 = footprint(pid);
            policy.relieved(t1, fp, fp1);
            let c2 = own_cpu();
            policy.note_in_use(malloc_in_use());
            let c3 = own_cpu();
            if log {
                let kib = |v: Option<u64>| v.map_or(-1, |v| (v >> 10) as i64);
                crate::log::line(format_args!(
                    "malloc relief ({}): footprint {} -> {} KiB, {} bytes reported, {} us CPU, statistics read {} us",
                    if why == Why::First {
                        "idle after start-up"
                    } else {
                        "idle after growth"
                    },
                    kib(fp),
                    kib(fp1),
                    freed,
                    c1.saturating_sub(c0) / 1000,
                    c3.saturating_sub(c2) / 1000
                ));
            }
            // the next sample starts after the relief: its CPU is not the other threads'
            (cpu0, own0, t0) = (rusage_cpu(), own_cpu(), now_ms(tb));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    /// Runs samples of `(cpu_ns, fp)` with each sample's dt = the policy's sleep; returns the
    /// actions with their times.
    fn run(p: &mut Policy, t: &mut u64, samples: &[(u64, u64)]) -> [Option<(u64, Action)>; 64] {
        let mut out = [None; 64];
        let mut n = 0;
        for &(cpu, fp) in samples {
            let dt = p.sleep_ms();
            *t += dt;
            let a = p.sample(*t, dt, cpu, Some(fp));
            if let Action::Relieve(_) = a {
                p.relieved(*t, Some(fp), Some(fp / 2));
            }
            if a != Action::Nothing {
                out[n] = Some((*t, a));
                n += 1;
            }
        }
        out
    }

    #[test]
    fn first_relief_after_two_idle_seconds() {
        let mut p = Policy::new();
        let mut t = 0;
        // start-up: 3 busy seconds, then idle
        let busy = (500_000_000, 80 * MIB);
        let idle = (100_000, 80 * MIB);
        let out = run(&mut p, &mut t, &[busy, busy, busy, idle, idle, idle]);
        assert_eq!(out[0], Some((5_000, Action::Relieve(Why::First))));
        assert_eq!(out[1], None);
    }

    #[test]
    fn caret_level_cpu_counts_as_idle_and_work_does_not() {
        let mut p = Policy::new();
        // Notepad++ in a Mac window waiting for input: ~30 ms/s
        assert_eq!(p.sample(1000, 1000, 30_000_000, Some(MIB)), Action::Nothing);
        assert_eq!(
            p.sample(2000, 1000, 30_000_000, Some(MIB)),
            Action::Relieve(Why::First)
        );
        let mut p = Policy::new();
        for i in 1..100 {
            assert_eq!(
                p.sample(i * 1000, 1000, 60_000_000, Some(MIB)),
                Action::Nothing
            );
        }
    }

    #[test]
    fn idle_backs_off_to_a_minute_and_work_resets_it() {
        let mut p = Policy::new();
        let mut t = 0;
        let idle = (0, 10 * MIB);
        run(&mut p, &mut t, &[idle; 12]);
        assert_eq!(p.sleep_ms(), MAX_SLEEP_MS);
        p.sample(t + 1000, 1000, 1_000_000_000, Some(10 * MIB));
        assert_eq!(p.sleep_ms(), BUSY_SLEEP_MS);
    }

    #[test]
    fn no_second_relief_without_growth() {
        let mut p = Policy::new();
        let mut t = 0;
        let busy = (900_000_000, 40 * MIB);
        let idle = (0, 40 * MIB);
        // relief once (base fp = 20 MiB in `run`), then busy/idle cycles at 25 MiB: no growth of 8
        let out = run(&mut p, &mut t, &[busy, idle, idle]);
        assert!(matches!(out[0], Some((_, Action::Relieve(Why::First)))));
        let busy = (900_000_000, 25 * MIB);
        let idle = (0, 25 * MIB);
        let mut s = [idle; 60];
        for i in (0..60).step_by(6) {
            s[i] = busy;
        }
        let out = run(&mut p, &mut t, &s);
        assert_eq!(out[0], None);
    }

    #[test]
    fn growth_then_idle_relieves_rate_limited() {
        let mut p = Policy::new();
        assert_eq!(
            p.sample(2000, 2000, 0, Some(10 * MIB)),
            Action::Relieve(Why::First)
        );
        p.relieved(2000, Some(10 * MIB), Some(10 * MIB));
        // 5 s later: grew by 20 MiB while busy, then idle 2 s: too soon (rate limit 30 s)
        assert_eq!(
            p.sample(7000, 5000, 3_000_000_000, Some(30 * MIB)),
            Action::Nothing
        );
        assert_eq!(p.sample(8000, 1000, 0, Some(30 * MIB)), Action::Nothing);
        assert_eq!(p.sample(9000, 1000, 0, Some(30 * MIB)), Action::Nothing);
        // it sleeps to the rate limit, then relieves
        assert_eq!(p.sleep_ms(), 32_000 - 9000);
        assert_eq!(
            p.sample(32_000, 23_000, 0, Some(30 * MIB)),
            Action::Relieve(Why::Growth)
        );
        p.relieved(32_000, Some(30 * MIB), Some(22 * MIB));
        // another 8 MiB is needed from the new base
        assert_eq!(
            p.sample(70_000, 1000, 2_000_000_000, Some(29 * MIB)),
            Action::Nothing
        );
        assert_eq!(p.sample(71_000, 1000, 0, Some(29 * MIB)), Action::Nothing);
        assert_eq!(p.sample(72_000, 1000, 0, Some(29 * MIB)), Action::Nothing);
        assert_eq!(p.sleep_ms(), IDLE_MS);
        assert_eq!(
            p.sample(80_000, 1000, 2_000_000_000, Some(31 * MIB)),
            Action::Nothing
        );
        assert_eq!(p.sample(81_000, 1000, 0, Some(31 * MIB)), Action::Nothing);
        assert_eq!(
            p.sample(82_000, 1000, 0, Some(31 * MIB)),
            Action::Relieve(Why::Growth)
        );
    }

    #[test]
    fn growth_from_a_burst_inside_a_long_idle_sleep() {
        let mut p = Policy::new();
        let mut t = 0;
        let idle = (0, 10 * MIB);
        run(&mut p, &mut t, &[idle; 12]); // relieved at start-up (base 5 MiB), backed off
        assert_eq!(p.sleep_ms(), MAX_SLEEP_MS);
        // a 300 ms burst within the 64 s sleep (under its 320 ms allowance) grew the heap 20 MiB
        t += MAX_SLEEP_MS;
        assert_eq!(
            p.sample(t, MAX_SLEEP_MS, 300_000_000, Some(30 * MIB)),
            Action::Relieve(Why::Growth)
        );
    }

    #[test]
    fn frees_without_growth_relieve_once_rate_allows() {
        let mut p = Policy::new();
        assert_eq!(
            p.sample(2000, 2000, 0, Some(80 * MIB)),
            Action::Relieve(Why::First)
        );
        p.relieved(2000, Some(80 * MIB), Some(80 * MIB));
        p.note_in_use(Some(40 * MIB));
        // work that frees 20 MiB of older blocks: footprint flat, in use 40 -> 20 MiB
        p.sample(40_000, 1000, 1_000_000_000, Some(80 * MIB));
        p.sample(41_000, 1000, 0, Some(80 * MIB));
        let mut asked = false;
        let a = p.sample_with(42_000, 1000, 0, Some(80 * MIB), || {
            asked = true;
            Some(20 * MIB)
        });
        assert!(asked);
        assert_eq!(a, Action::Relieve(Why::Growth));
        // a smaller drop does not
        p.relieved(42_000, Some(80 * MIB), Some(70 * MIB));
        p.note_in_use(Some(20 * MIB));
        p.sample(80_000, 1000, 1_000_000_000, Some(70 * MIB));
        p.sample(81_000, 1000, 0, Some(70 * MIB));
        assert_eq!(
            p.sample_with(82_000, 1000, 0, Some(70 * MIB), || Some(15 * MIB)),
            Action::Nothing
        );
        // the statistics are not read while the process works, nor before the first relief
        let mut q = Policy::new();
        assert_eq!(
            q.sample_with(1000, 1000, 0, Some(MIB), || panic!("read")),
            Action::Nothing
        );
        p.sample_with(90_000, 1000, 1_000_000_000, Some(70 * MIB), || {
            panic!("read")
        });
    }

    #[test]
    fn idle_regrowth_backs_off() {
        let mut p = Policy::new();
        assert_eq!(
            p.sample(2000, 2000, 0, Some(10 * MIB)),
            Action::Relieve(Why::First)
        );
        p.relieved(2000, Some(10 * MIB), Some(10 * MIB));
        // idle redraws re-grow a 9 MiB cache after every relief: relief gaps 60, 120, 240, 480, 480 s
        let mut t = 2000;
        let mut gaps = [0u64; 5];
        let mut last = 2000;
        for g in gaps.iter_mut() {
            loop {
                t += 1000;
                if p.sample(t, 1000, 1_000_000, Some(19 * MIB)) == Action::Relieve(Why::Growth) {
                    break;
                }
            }
            p.relieved(t, Some(19 * MIB), Some(10 * MIB));
            *g = (t - last) / 1000;
            last = t;
        }
        assert_eq!(gaps, [60, 120, 240, 480, 480]);
        // work resets it
        p.sample(t + 1000, 1000, 1_000_000_000, Some(19 * MIB));
        assert_eq!(p.rate_ms, RATE_MS);
    }

    #[test]
    fn idle_cpu_never_stands_in_for_growth() {
        let mut p = Policy::new();
        assert_eq!(p.sample(2000, 2000, 0, None), Action::Relieve(Why::First));
        p.relieved(2000, None, None);
        for i in 1..1000 {
            // 30 ms/s for 1000 s: a desktop app waiting for input
            assert_eq!(
                p.sample(2000 + i * 1000, 1000, 30_000_000, None),
                Action::Nothing
            );
        }
    }

    #[test]
    fn a_failed_read_after_a_relief_keeps_the_base() {
        let mut p = Policy::new();
        assert_eq!(
            p.sample(2000, 2000, 0, Some(50 * MIB)),
            Action::Relieve(Why::First)
        );
        p.relieved(2000, Some(50 * MIB), None);
        for i in 0..20 {
            let t = 40_000 + i * 10_000;
            p.sample(t, 1000, 1_000_000_000, Some(51 * MIB));
            assert_eq!(p.sample(t + 1000, 1000, 0, Some(51 * MIB)), Action::Nothing);
            assert_eq!(p.sample(t + 2000, 1000, 0, Some(51 * MIB)), Action::Nothing);
        }
    }

    #[test]
    fn without_a_footprint_cpu_stands_in() {
        let mut p = Policy::new();
        assert_eq!(p.sample(2000, 2000, 0, None), Action::Relieve(Why::First));
        p.relieved(2000, None, None);
        assert_eq!(p.sample(40_000, 1000, 500_000_000, None), Action::Nothing);
        assert_eq!(p.sample(41_000, 1000, 0, None), Action::Nothing);
        assert_eq!(p.sample(42_000, 1000, 0, None), Action::Nothing);
        assert_eq!(p.sample(50_000, 1000, 600_000_000, None), Action::Nothing);
        assert_eq!(p.sample(51_000, 1000, 0, None), Action::Nothing);
        assert_eq!(
            p.sample(52_000, 1000, 0, None),
            Action::Relieve(Why::Growth)
        );
    }

    #[test]
    fn relief_runs_in_this_process() {
        // the libmalloc entry point links and runs on the host (nothing to assert on its count)
        // SAFETY: libmalloc's thread-safe entry point.
        let _ = unsafe { malloc_zone_pressure_relief(core::ptr::null_mut(), 0) };
        // SAFETY: getpid has no preconditions.
        let pid = unsafe { libc::getpid() };
        assert!(footprint(pid).is_some_and(|f| f > 0));
        assert!(rusage_cpu() > 0);
        assert!(malloc_in_use().is_some());
    }
}
