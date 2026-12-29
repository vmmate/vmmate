//! Opt-in fence round-trip trace, the D3D side (`VMMATE_FENCE_TRACE=1`; the executor side
//! is vmmate-gpu's `ftrace`): timestamps of Signal, SetEventOnCompletion, the signal
//! waiter, ExecuteCommandLists and Present, written to stderr (the run's engine log) as
//! `ftrace pe <event> <ns> <arg>` lines once the table is full. Times are
//! QueryPerformanceCounter nanoseconds ([`super::now_ns`]); a script lines them up with the
//! native lines by the kick both sides record. Off: one relaxed load per call site.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Ev {
    /// About to call winemagic's asynchronous kick (arg: 1 with a Present window).
    Kick,
    /// ID3D12CommandQueue::Signal entered / returned (arg: value).
    Signal,
    SignalEnd,
    /// ID3D12Fence::SetEventOnCompletion entered / returned (arg: value).
    Soc,
    SocEnd,
    /// The signal waiter's executor wait returned (arg: completed executor fence).
    Woken,
    /// The waiter completed D3D12 fences and set their events (arg: D3D12 fence value).
    Set,
    /// ExecuteCommandLists entered / returned.
    Exec,
    ExecEnd,
    /// IDXGISwapChain::Present (our D3D12 swap chain) entered / returned.
    Present,
    PresentEnd,
    /// GetCompletedValue (arg: value returned).
    GetCompleted,
    /// ID3D12CommandAllocator::Reset (the app's frame start).
    AllocReset,
}

const NAMES: [&str; 13] = [
    "kick",
    "signal",
    "signal_end",
    "soc",
    "soc_end",
    "woken",
    "set",
    "exec",
    "exec_end",
    "present",
    "present_end",
    "get_completed",
    "alloc_reset",
];

/// Skipped after the first event (startup).
const WARMUP_NS: u64 = 3_000_000_000;
const CAP: usize = 24_000;

static STATE: AtomicU8 = AtomicU8::new(0); // 0 unknown, 1 off, 2 on, 3 done
static START: OnceLock<u64> = OnceLock::new();
static NEXT: AtomicUsize = AtomicUsize::new(0);
static T: [AtomicU64; CAP] = [const { AtomicU64::new(0) }; CAP];
static A: [AtomicU64; CAP] = [const { AtomicU64::new(0) }; CAP];

#[inline]
fn on() -> bool {
    match STATE.load(Relaxed) {
        0 => {
            let v = vmmate_switches::FENCE_TRACE.on();
            STATE.store(if v { 2 } else { 1 }, Relaxed);
            v
        }
        s => s == 2,
    }
}

#[inline]
pub(crate) fn ev(ev: Ev, arg: u64) {
    if on() {
        record(ev, arg);
    }
}

#[cold]
fn record(ev: Ev, arg: u64) {
    let t = super::now_ns();
    let start = *START.get_or_init(|| t);
    if t.saturating_sub(start) < WARMUP_NS {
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
        let _ = std::thread::Builder::new()
            .name("vmmate-ftrace".into())
            .spawn(dump);
    }
}

fn dump() {
    use std::io::Write;
    std::thread::sleep(std::time::Duration::from_millis(50));
    let mut out = String::with_capacity(CAP * 40);
    for i in 0..CAP {
        let a = A[i].load(Relaxed);
        let name = NAMES.get((a >> 56) as usize).copied().unwrap_or("?");
        out.push_str(&format!(
            "ftrace pe {name} {} {}\n",
            T[i].load(Relaxed),
            a & ((1 << 56) - 1)
        ));
    }
    let _ = std::io::stderr().lock().write_all(out.as_bytes());
}
