//! The fronts' side of GPU timestamps (VMMATE_GPU_TIMESTAMPS, docs/designs/gpu-timestamps.md): a device's
//! mode and calibration through the recorder's non-blocking clock handshake ([Recorder::ts_start],
//! [Recorder::ts_poll]), and the QPC clock they are expressed in. D3D9 (d3d9/com.rs), D3D11 (QueryCore)
//! and D3D12 (com/d3d12) call it. Only D3D12's GetTimestampFrequency waits ([decide]).

use super::{Gpu, rec, virtual_alloc};
use crate::recorder::Mapping;
use crate::recorder::ts::{Cal, Mode, switch_on};
use std::time::{Duration, Instant};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// How long GetTimestampFrequency waits for the decision (the executor's rate takes 100 ms to measure
/// after the first request; that request went out when the first heap was made).
const DECIDE: Duration = Duration::from_millis(500);
/// A calibration older than this asks for a fresh pair (taken by a later call; no wait).
const REFRESH_QPC_SECONDS: u64 = 5;

pub(crate) fn qpc() -> u64 {
    let mut c = 0i64;
    // SAFETY: valid out pointer.
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    c as u64
}

pub(crate) fn qpf() -> u64 {
    static F: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid out pointer.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f as u64
    })
}

/// Memory for the D3D9/D3D11 slot pool (`BufferMemory` needs 16 KiB pages: VirtualAlloc's).
pub(crate) fn pool_memory(len: usize) -> Option<Mapping> {
    virtual_alloc(len)
}

/// Starts the clock handshake (a timestamp query or heap was created): no wait.
pub(crate) fn start(gpu: &Gpu) {
    if switch_on() {
        rec(gpu, |r| r.ts_start(qpc()));
    }
}

/// The device's timestamp mode now (takes an arrived answer; never waits). Undecided means CPU times
/// for this use, reported as disjoint.
pub(crate) fn mode(gpu: &Gpu) -> Mode {
    if !switch_on() {
        return Mode::Cpu;
    }
    rec(gpu, |r| r.ts_poll(qpc(), qpf())).unwrap_or(Mode::Cpu)
}

/// The mode, decided now: waits up to [DECIDE] for the executor (D3D12 GetTimestampFrequency only: the
/// frequency it reports must hold for the device's life, so no answer by then fixes CPU times).
pub(crate) fn decide(gpu: &Gpu) -> Mode {
    let deadline = Instant::now() + DECIDE;
    loop {
        let m = mode(gpu);
        if m != Mode::Undecided {
            return m;
        }
        if Instant::now() >= deadline {
            eprintln!(
                "vmmate-d3d: tsquery: no clock answer in time: D3D12 timestamps stay CPU times"
            );
            return rec(gpu, |r| {
                r.ts_decide(Mode::Cpu);
                r.ts_mode()
            })
            .unwrap_or(Mode::Cpu);
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The device's calibration (GPU mode); when it is older than [REFRESH_QPC_SECONDS] a fresh pair is
/// asked for and this one is extrapolated meanwhile.
pub(crate) fn calibration(gpu: &Gpu) -> Option<Cal> {
    let Mode::Gpu(cal) = mode(gpu) else {
        return None;
    };
    let now = qpc();
    if now.saturating_sub(cal.qpc) >= REFRESH_QPC_SECONDS.saturating_mul(cal.qpf) {
        rec(gpu, |r| r.ts_refresh(now));
    }
    Some(cal)
}
