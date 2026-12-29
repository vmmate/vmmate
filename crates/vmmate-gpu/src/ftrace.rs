//! Opt-in fence round-trip trace (`VMMATE_FENCE_TRACE=1`, a measurement knob): timestamps
//! of the steps a fence takes through the executor (kick, executor wake, commit, GPU event,
//! command buffer completion, publish, waiter wake), kept in a fixed table and written to
//! stderr (the run's engine log) as `ftrace native <event> <ns> <arg>` lines once the table
//! is full. The first [`WARMUP`] after the first event are skipped (startup compiles).
//! The D3D side (vmmate-d3d) writes the same lines with `pe`; a script joins both.
//! Off: one relaxed load per call site.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

/// Events (the line carries the name).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Ev {
    /// `vmm_gpu_kick_async` entered (arg: 1 with a Present window).
    Kick,
    /// The executor thread woke for a kick (arg: kicks seen).
    ExecWake,
    /// The executor finished a drain.
    DrainEnd,
    /// A fence's command buffer was committed (arg: fence value).
    Commit,
    /// A fence completed at once (GPU idle; arg: fence value).
    Immediate,
    /// The completion thread saw the GPU event of a fence (arg: fence value).
    GpuEvent,
    /// ... and the command buffer's completed status (arg: fence value).
    CbDone,
    /// The fence was published (arg: fence value).
    Publish,
    /// `vmm_gpu_wait` returned (arg: completed value).
    WaitRet,
    /// A Present was handed to the presenter / presented (arg: 0 / 1).
    Present,
    /// GPUStartTime / GPUEndTime of a fence's command buffer (arg: fence value).
    GpuStart,
    GpuEnd,
}

const NAMES: [&str; 12] = [
    "kick",
    "exec_wake",
    "drain_end",
    "commit",
    "immediate",
    "gpu_event",
    "cb_done",
    "publish",
    "wait_ret",
    "present",
    "gpu_start",
    "gpu_end",
];

/// Skipped after the first event (startup: compiles, first frames).
const WARMUP: Duration = Duration::from_secs(3);
/// Events kept (then written out once).
const CAP: usize = 24_000;

static STATE: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 off, 2 on, 3 done
static START: OnceLock<u64> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);
static T: [AtomicU64; CAP] = [const { AtomicU64::new(0) }; CAP];
static A: [AtomicU64; CAP] = [const { AtomicU64::new(0) }; CAP];

/// Nanoseconds on the host's monotonic clock (mach absolute time, the same counter in every
/// process, so lines of two processes or of the PE side line up after one offset).
pub fn now_ns() -> u64 {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
        }
        // SAFETY: plain call (CLOCK_UPTIME_RAW: mach absolute time in nanoseconds).
        unsafe { clock_gettime_nsec_np(libc::CLOCK_UPTIME_RAW) }
    }
    #[cfg(not(target_os = "macos"))]
    {
        static B: OnceLock<std::time::Instant> = OnceLock::new();
        B.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }
}

#[inline]
pub fn on() -> bool {
    match STATE.load(Relaxed) {
        0 => {
            let v = vmmate_switches::FENCE_TRACE.on();
            STATE.store(if v { 2 } else { 1 }, Relaxed);
            v
        }
        s => s == 2,
    }
}

/// Records `ev` with `arg` (after the warmup, until the table is full).
#[inline]
pub fn ev(ev: Ev, arg: u64) {
    if !on() {
        return;
    }
    record(ev, arg);
}

/// [`ev`] at time `t` (nanoseconds of [`now_ns`]'s clock).
pub fn ev_at(ev: Ev, t: u64, arg: u64) {
    if on() {
        record_at(ev, t, arg);
    }
}

#[cold]
fn record(ev: Ev, arg: u64) {
    record_at(ev, now_ns(), arg);
}

fn record_at(ev: Ev, t: u64, arg: u64) {
    let start = *START.get_or_init(|| t);
    if t.saturating_sub(start) < WARMUP.as_nanos() as u64 {
        return;
    }
    let i = NEXT.fetch_add(1, Relaxed);
    if i >= CAP {
        return;
    }
    T[i].store(t, Relaxed);
    A[i].store(
        (u64::from(ev as u8) << 56) | (arg & ((1 << 56) - 1)),
        Relaxed,
    );
    if i + 1 == CAP && STATE.swap(3, Relaxed) == 2 {
        // a thread of its own writes the lines (the caller is on the fence path)
        let _ = std::thread::Builder::new()
            .name("vmmate-ftrace".into())
            .spawn(dump);
    }
}

fn dump() {
    use std::io::Write;
    std::thread::sleep(Duration::from_millis(50)); // late writers of the last slots
    let mut out = String::with_capacity(CAP * 40);
    for i in 0..CAP {
        let a = A[i].load(Relaxed);
        let name = NAMES.get((a >> 56) as usize).copied().unwrap_or("?");
        out.push_str(&format!(
            "ftrace native {name} {} {}\n",
            T[i].load(Relaxed),
            a & ((1 << 56) - 1)
        ));
    }
    let _ = std::io::stderr().lock().write_all(out.as_bytes());
}

#[cfg(test)]
mod tests {
    #[test]
    fn clock_moves_forward() {
        let a = super::now_ns();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = super::now_ns();
        assert!(b >= a + 1_000_000, "{a} {b}");
    }
}
