//! GPU clock keep-alive (`VMMATE_GPU_KEEPALIVE`, off by default).
//!
//! Apple GPUs lower their clock when they idle inside a frame. A game that waits for each
//! frame before it records the next (a frame limiter, a GPU sync, an emulated CPU that is
//! slower than the GPU) leaves the GPU idle every frame, so every frame starts on a cold
//! clock and takes longer on the GPU than it would back to back (25 % less GPU time was
//! reported on an M4 with this trick).
//!
//! While the app presents and none of its GPU work is in flight, one thread keeps a short
//! spin kernel (~1 ms of GPU time, one threadgroup) on a queue of its own, so the GPU
//! never looks idle long enough to clock down. The rules (the idea's "avoid" list):
//!
//! - only between the app's command buffers: a spin is issued only when every committed
//!   batch has completed (the executor's shared event reached its last serial); while
//!   the app's work is in flight the thread waits for it (a kernel wait, no polling);
//! - only while frames are presented: no visible Present or no submission for
//!   [`IDLE`] parks the thread (no CPU, no GPU) until the next visible Present;
//! - never while the window is hidden (the sink reports it, [`crate::Sink::visible`]),
//!   nor while the screen is locked, the console belongs to another user or the main
//!   display sleeps (CoreGraphics' session dictionary, checked at most every 500 ms);
//! - one spin at a time on its own queue, so it never queues behind (or ahead of) real
//!   work; its length is recalibrated from its measured GPU time after every spin.
//!
//! Counters (`Stats::keepalive_*`) say whether a measurement exercised it: zero spins
//! mean the run did not cover the change.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_metal::{Buffer, ComputePipeline, Device, Queue, SharedEvent};

/// No visible Present or no commit for this long: the app is idle, the thread parks.
pub const IDLE: Duration = Duration::from_millis(100);
/// Longest wait for one spin (a GPU hang must not hold the thread forever).
const SPIN_WAIT: Duration = Duration::from_millis(250);
/// Spin lengths the switch accepts (microseconds of GPU time).
const SPIN_US: std::ops::RangeInclusive<u32> = 100..=4000;
/// Loop iterations per spin: start and bounds of the calibration.
const START_ITERS: u32 = 1 << 14;
const ITERS: std::ops::RangeInclusive<u32> = 64..=(1 << 26);
/// Threads per threadgroup of the spin (one SIMD group).
const THREADS: u32 = 32;
/// Threadgroups per spin: `VMMATE_GPU_KEEPALIVE_GROUPS` (1..=64, measurement knob).
fn groups() -> u32 {
    static G: OnceLock<u32> = OnceLock::new();
    *G.get_or_init(|| {
        vmmate_brand::var("VMMATE_GPU_KEEPALIVE_GROUPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|g| (1..=64).contains(g))
            .unwrap_or(DEFAULT_GROUPS)
    })
}
const DEFAULT_GROUPS: u32 = 1;

const SPIN_MSL: &str = "#include <metal_stdlib>
using namespace metal;
kernel void vmmate_gpu_keepalive(device uint *out [[buffer(0)]],
                                 constant uint &iters [[buffer(1)]],
                                 uint tid [[thread_position_in_grid]]) {
    uint x = tid * 2654435761u + 1u;
    for (uint i = 0; i < iters; i++) {
        x = x * 1664525u + 1013904223u;
        x ^= x >> 13;
    }
    // never true for these seeds in practice; keeps the loop from being removed
    if (x == 0x9e3779b9u) {
        out[tid] = x;
    }
}
";

/// How the keep-alive runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WarmMode {
    /// GPU time per spin (microseconds).
    pub spin_us: u32,
    /// Spin only while the app's measured CPU gap (GPU done -> next commit, averaged) is
    /// at most [`AUTO_MAX_GAP_US`]: the gaps where it measurably helps.
    pub auto: bool,
}

/// The auto gate's limit: on M2 the keep-alive shortened frames for CPU gaps of 1-3 ms
/// and did nothing (at twice the GPU power) for gaps of 5 ms and more.
pub const AUTO_MAX_GAP_US: u64 = 4000;

/// The switch: `VMMATE_GPU_KEEPALIVE` unset, empty or `0`: off; `1`: on with a 1 ms spin;
/// a number in 100..=4000: on with that many microseconds per spin; `auto`: a 1 ms spin
/// behind the CPU-gap gate. Anything else: off.
pub fn configured() -> Option<WarmMode> {
    static ON: OnceLock<Option<WarmMode>> = OnceLock::new();
    *ON.get_or_init(|| parse(vmmate_brand::var("VMMATE_GPU_KEEPALIVE").ok().as_deref()))
}

fn parse(v: Option<&str>) -> Option<WarmMode> {
    let fixed = |spin_us| WarmMode {
        spin_us,
        auto: false,
    };
    match v?.trim() {
        "" | "0" => None,
        "1" => Some(fixed(1000)),
        "auto" => Some(WarmMode {
            spin_us: 1000,
            auto: true,
        }),
        n => n
            .parse::<u32>()
            .ok()
            .filter(|n| SPIN_US.contains(n))
            .map(fixed),
    }
}

fn mono_ns(origin: Instant) -> u64 {
    origin.elapsed().as_nanos() as u64
}

/// What the executor and the keep-alive thread share.
struct Shared {
    origin: Instant,
    stop: AtomicBool,
    /// The thread could not start (the kernel did not compile): the executor drops it.
    failed: AtomicBool,
    /// Monotonic ns (from `origin`) of the last visible Present / commit; 0 = never.
    last_present: AtomicU64,
    last_commit: AtomicU64,
    /// When the thread saw the app's GPU work complete (ns; 0: work in flight or not
    /// seen yet), and the average CPU gap from there to the next commit (microseconds).
    idle_since: AtomicU64,
    gap_us: AtomicU64,
    /// The longest CPU gap since the last Present (microseconds): the frame's gap. Gaps
    /// inside a frame (flushes, maps, job hand-offs) are shorter and must not hide it.
    frame_gap: AtomicU64,
    /// The auto gate held the thread back; it waits for the next commit.
    waiting_commit: AtomicBool,
    /// Passes the auto gate held back.
    gated: AtomicU64,
    auto: bool,
    /// The executor's last committed (or handed-out) serial: work is in flight while the
    /// event is below it.
    committed: AtomicU64,
    /// Spins issued and their summed GPU time (microseconds); parks for a locked or
    /// sleeping screen.
    spins: AtomicU64,
    spin_us: AtomicU64,
    locked_pauses: AtomicU64,
    /// Bumped (under `park`) by every wake-up, so a wake between a check and the wait is
    /// not lost.
    park: Mutex<u64>,
    wake: Condvar,
}

/// Counters (cumulative).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WarmStats {
    pub spins: u64,
    pub spin_us: u64,
    pub locked_pauses: u64,
    /// The app's average per-frame CPU gap (the longest GPU-done -> next-commit gap of each
    /// frame, clamped to twice the gate's limit; microseconds; 0: not seen).
    pub gap_us: u64,
    /// Passes the auto gate held back (gap above [`AUTO_MAX_GAP_US`]).
    pub gated: u64,
}

/// The keep-alive thread of one executor (stopped and joined on drop).
pub struct Warmer {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Warmer {
    /// Starts the thread: spins of `spin_us` microseconds on a new queue of `device`,
    /// gated on `event` (the executor's completion event) reaching the last serial passed
    /// to [`Warmer::note_commit`].
    /// The kernel is compiled on the new thread (not on the caller's, the executor's).
    pub fn start(device: &Device, event: SharedEvent, mode: WarmMode) -> Result<Warmer, String> {
        let spin_us = mode.spin_us;
        let device = device.clone();
        let shared = Arc::new(Shared {
            origin: Instant::now(),
            stop: AtomicBool::new(false),
            failed: AtomicBool::new(false),
            last_present: AtomicU64::new(0),
            last_commit: AtomicU64::new(0),
            idle_since: AtomicU64::new(0),
            gap_us: AtomicU64::new(0),
            frame_gap: AtomicU64::new(0),
            waiting_commit: AtomicBool::new(false),
            gated: AtomicU64::new(0),
            auto: mode.auto,
            committed: AtomicU64::new(0),
            spins: AtomicU64::new(0),
            spin_us: AtomicU64::new(0),
            locked_pauses: AtomicU64::new(0),
            park: Mutex::new(0),
            wake: Condvar::new(),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("vmmate-gpu-keepalive".into())
            .spawn(move || {
                let spin = (|| -> Result<Spin, String> {
                    let _pool = vmmate_metal::Pool::new();
                    let lib = device.compile(SPIN_MSL)?;
                    let f = lib.function("vmmate_gpu_keepalive")?;
                    Ok(Spin {
                        queue: device.new_queue()?,
                        pipeline: device.new_compute_pipeline(&f)?,
                        out: device.new_buffer((THREADS * 64 * 4) as usize)?,
                        iters: START_ITERS,
                        target_us: spin_us,
                    })
                })();
                match spin {
                    Ok(spin) => run(&s, &event, spin),
                    Err(e) => {
                        s.failed.store(true, Ordering::Release);
                        eprintln!("vmmate-gpu: keep-alive off: {e}");
                    }
                }
            })
            .map_err(|e| format!("keep-alive thread: {e}"))?;
        Ok(Warmer {
            shared,
            thread: Some(thread),
        })
    }

    /// A Present reached something visible: frames are being shown.
    pub fn note_present(&self) {
        let s = &self.shared;
        // One gap sample per frame: the frame's longest, clamped (a pause, a loading screen
        // or a hidden window must not hold the gate shut for many frames afterwards).
        let g = s.frame_gap.swap(0, Ordering::AcqRel);
        if g != 0 {
            let g = g.min(2 * AUTO_MAX_GAP_US);
            let old = s.gap_us.load(Ordering::Relaxed);
            let avg = if old == 0 { g } else { (old * 7 + g) / 8 };
            s.gap_us.store(avg.max(1), Ordering::Relaxed);
        }
        let was = s
            .last_present
            .swap(mono_ns(s.origin).max(1), Ordering::AcqRel);
        if was == 0 || mono_ns(s.origin).saturating_sub(was) > IDLE.as_nanos() as u64 {
            s.wake_up();
        }
    }

    /// Work up to `serial` was committed (or handed to an encoder thread that commits it).
    pub fn note_commit(&self, serial: u64) {
        let s = &self.shared;
        s.committed.fetch_max(serial, Ordering::SeqCst);
        let now = mono_ns(s.origin).max(1);
        // The CPU gap: from the GPU finishing the app's work to this commit.
        let idle = s.idle_since.swap(0, Ordering::AcqRel);
        if idle != 0 {
            let gap = (now.saturating_sub(idle) / 1000).max(1);
            s.frame_gap.fetch_max(gap, Ordering::AcqRel);
        }
        if s.waiting_commit.swap(false, Ordering::SeqCst) {
            s.wake_up();
        }
        let was = s.last_commit.swap(now, Ordering::AcqRel);
        if was == 0 || mono_ns(s.origin).saturating_sub(was) > IDLE.as_nanos() as u64 {
            s.wake_up();
        }
    }

    /// The keep-alive thread gave up at start (its kernel did not compile).
    pub fn failed(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }

    pub fn stats(&self) -> WarmStats {
        let s = &self.shared;
        WarmStats {
            spins: s.spins.load(Ordering::Relaxed),
            spin_us: s.spin_us.load(Ordering::Relaxed),
            locked_pauses: s.locked_pauses.load(Ordering::Relaxed),
            gap_us: s.gap_us.load(Ordering::Relaxed),
            gated: s.gated.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Warmer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake_up();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Shared {
    fn wake_up(&self) {
        let mut g = self.park.lock().unwrap_or_else(|e| e.into_inner());
        *g = g.wrapping_add(1);
        self.wake.notify_all();
    }

    /// The wake-up generation, read before checking the conditions.
    fn generation(&self) -> u64 {
        *self.park.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `t` unless a wake-up came after `seen` was read.
    fn park(&self, seen: u64, t: Duration) {
        let g = self.park.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .wake
            .wait_timeout_while(g, t, |g| *g == seen && !self.stop.load(Ordering::Acquire));
    }
}

struct Spin {
    queue: Queue,
    pipeline: ComputePipeline,
    out: Buffer,
    iters: u32,
    target_us: u32,
}

impl Spin {
    /// One spin; returns its GPU time in microseconds (None: it failed or timed out).
    fn once(&mut self) -> Option<u64> {
        let _pool = vmmate_metal::Pool::new();
        let mut cb = self.queue.command_buffer();
        {
            let enc = cb.compute();
            enc.set_pipeline(&self.pipeline);
            enc.set_buffer(0, &self.out, 0).ok()?;
            enc.set_bytes(1, &self.iters.to_le_bytes()).ok()?;
            enc.dispatch((groups(), 1, 1), (THREADS, 1, 1));
        }
        cb.commit();
        match cb.wait_for(SPIN_WAIT) {
            Some(Ok(())) => {}
            // still running (a hang) or failed: report nothing, the caller backs off
            _ => return None,
        }
        let us = (cb.gpu_seconds() * 1e6) as u64;
        // Next length: scaled to the target from this one, damped (the clock this spin
        // ran at is what the next one will mostly see).
        if let Some(want) = (u64::from(self.iters) * u64::from(self.target_us)).checked_div(us) {
            let next = (u64::from(self.iters) + want) / 2;
            self.iters = (next.min(u64::from(*ITERS.end())) as u32).max(*ITERS.start());
        }
        Some(us)
    }
}

fn run(s: &Shared, event: &SharedEvent, mut spin: Spin) {
    let mut screen = ScreenCheck::default();
    let idle_ns = IDLE.as_nanos() as u64;
    let mut locked = false;
    while !s.stop.load(Ordering::Acquire) {
        let seen = s.generation();
        let now = mono_ns(s.origin);
        let present = s.last_present.load(Ordering::Acquire);
        let commit = s.last_commit.load(Ordering::Acquire);
        let presenting = present != 0 && now.saturating_sub(present) <= idle_ns;
        let submitting = commit != 0 && now.saturating_sub(commit) <= idle_ns;
        if !presenting || !submitting {
            // Idle (or hidden: invisible Presents are not noted): park until a Present. The
            // pause is not a CPU gap of the app's frames.
            s.idle_since.store(0, Ordering::Release);
            s.park(seen, Duration::from_millis(250));
            continue;
        }
        if screen.unavailable() {
            if !locked {
                locked = true;
                s.locked_pauses.fetch_add(1, Ordering::Relaxed);
            }
            // checked again in 100 ms (the answer is cached for 500 ms)
            s.idle_since.store(0, Ordering::Release);
            s.park(seen, Duration::from_millis(100));
            continue;
        }
        locked = false;
        let committed = s.committed.load(Ordering::Acquire);
        if event.signaled_value() < committed {
            // The app's work is in flight: it keeps the clock up itself.
            event.wait(committed, Duration::from_millis(4));
            continue;
        }
        // The app's GPU work is done: its CPU gap starts (if this is the first look). A
        // commit that slipped in between the check and the store undoes it.
        let t = mono_ns(s.origin).max(1);
        if s.idle_since
            .compare_exchange(0, t, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
            && event.signaled_value() < s.committed.load(Ordering::Acquire)
        {
            let _ = s
                .idle_since
                .compare_exchange(t, 0, Ordering::AcqRel, Ordering::Relaxed);
            continue;
        }
        if s.auto && s.gap_us.load(Ordering::Relaxed) > AUTO_MAX_GAP_US {
            // Long gaps: spinning would only cost power. Wait for the next commit (the flag
            // first, then a re-check, so a commit in between is not slept through).
            // SeqCst on both sides (here and in `note_commit`): a store-then-load handshake.
            s.waiting_commit.store(true, Ordering::SeqCst);
            if s.committed.load(Ordering::SeqCst) != committed {
                s.waiting_commit.store(false, Ordering::Release);
                continue;
            }
            s.gated.fetch_add(1, Ordering::Relaxed);
            s.park(seen, IDLE);
            continue;
        }
        match spin.once() {
            Some(us) => {
                s.spins.fetch_add(1, Ordering::Relaxed);
                s.spin_us.fetch_add(us, Ordering::Relaxed);
            }
            None => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Whether the user can see the screen: not locked, this session on the console, the
/// main display awake (CoreGraphics; unknown answers count as available, logged once).
#[derive(Default)]
struct ScreenCheck {
    at: Option<Instant>,
    unavailable: bool,
}

impl ScreenCheck {
    fn unavailable(&mut self) -> bool {
        if self
            .at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(500))
        {
            self.at = Some(Instant::now());
            self.unavailable = screen::locked().unwrap_or(false) || screen::display_asleep();
        }
        self.unavailable
    }
}

mod screen {
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGSessionCopyCurrentDictionary() -> CFTypeRef;
        fn CGMainDisplayID() -> u32;
        fn CGDisplayIsAsleep(display: u32) -> u32;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            s: *const std::ffi::c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFGetTypeID(cf: CFTypeRef) -> usize;
        fn CFBooleanGetTypeID() -> usize;
        fn CFBooleanGetValue(b: CFTypeRef) -> u8;
        fn CFRelease(cf: CFTypeRef);
    }

    const UTF8: u32 = 0x0800_0100;

    /// A boolean entry of the session dictionary (None: absent or not a boolean).
    fn flag(dict: CFTypeRef, key: &std::ffi::CStr) -> Option<bool> {
        // SAFETY: a static C string; the created CFString is released below.
        let k = unsafe { CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), UTF8) };
        if k.is_null() {
            return None;
        }
        // SAFETY: `dict` is a live CFDictionary, `k` a live CFString; the value is borrowed
        // (Get rule) and only inspected while `dict` lives.
        let v = unsafe { CFDictionaryGetValue(dict, k) };
        // SAFETY: created above.
        unsafe { CFRelease(k) };
        // SAFETY: type checked before reading it as a CFBoolean.
        (!v.is_null() && unsafe { CFGetTypeID(v) == CFBooleanGetTypeID() })
            .then(|| unsafe { CFBooleanGetValue(v) != 0 })
    }

    /// Some(true): the screen is locked or this session is not on the console; None: the
    /// session dictionary is not available (e.g. no window server connection).
    pub fn locked() -> Option<bool> {
        // SAFETY: returns a +1 CFDictionary or NULL (Copy rule), released below.
        let d = unsafe { CGSessionCopyCurrentDictionary() };
        if d.is_null() {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                eprintln!("vmmate-gpu: keep-alive cannot read the session state; assuming unlocked")
            });
            return None;
        }
        let locked = flag(d, c"CGSSessionScreenIsLocked").unwrap_or(false);
        let on_console = flag(d, c"kCGSSessionOnConsoleKey").unwrap_or(true);
        // SAFETY: the dictionary copied above.
        unsafe { CFRelease(d) };
        Some(locked || !on_console)
    }

    pub fn display_asleep() -> bool {
        // SAFETY: plain CoreGraphics queries on the main display id.
        unsafe { CGDisplayIsAsleep(CGMainDisplayID()) != 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_accepts_on_off_and_bounded_lengths() {
        let f = |spin_us| {
            Some(WarmMode {
                spin_us,
                auto: false,
            })
        };
        assert_eq!(parse(None), None);
        assert_eq!(parse(Some("")), None);
        assert_eq!(parse(Some("0")), None);
        assert_eq!(parse(Some("1")), f(1000));
        assert_eq!(parse(Some("500")), f(500));
        assert_eq!(parse(Some("4000")), f(4000));
        assert_eq!(
            parse(Some("auto")),
            Some(WarmMode {
                spin_us: 1000,
                auto: true
            })
        );
        assert_eq!(parse(Some("4001")), None);
        assert_eq!(parse(Some("99")), None);
        assert_eq!(parse(Some("yes")), None);
    }
}
