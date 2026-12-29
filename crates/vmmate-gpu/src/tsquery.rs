//! GPU timestamps for D3D timestamp queries (VMMATE_GPU_TIMESTAMPS, docs/designs/gpu-timestamps.md): the
//! pure part, included by path in tests/tsquery.rs (Linux x86_64, aarch64 under qemu, and the Mac).
//!
//! Apple GPUs sample their clock only at stage boundaries, so a timestamp takes the nearest boundary of the
//! command buffer's encoders ([attribute]); an encoder without GPU work writes no sample and is never chosen.
//! The GPU clock's rate is measured once per process ([Rate]).

/// Encoder kinds (as vmmate-metal's counters::Kind).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Render,
    Compute,
    Blit,
}

/// A sampled encoder of a command buffer, in encoding order: its first sample slot and whether it had GPU
/// work (render: a pipeline was set; compute and blit: always).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Enc {
    pub kind: Kind,
    pub first: u32,
    pub worked: bool,
}

impl Enc {
    /// The slot of its first sample (render: vertex start; compute and blit: encoder start).
    pub fn start(&self) -> u32 {
        self.first
    }

    /// The slot of its last sample (render: fragment end; compute and blit: encoder end).
    pub fn end(&self) -> u32 {
        match self.kind {
            Kind::Render => self.first + 3,
            Kind::Compute | Kind::Blit => self.first + 1,
        }
    }
}

/// Where in the command buffer a timestamp arrived: the number of sampled encoders made before it (the open
/// one included), and whether the newest of them was still open then, with GPU work by then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct At {
    pub entries: u32,
    pub open: bool,
    pub open_worked: bool,
}

/// The sample a timestamp takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// This slot of the command buffer's sample buffer.
    Slot(u32),
    /// No encoder of the command buffer has work around it: a marker encoder's end.
    Marker,
}

/// The sample for a timestamp that arrived at `at`, given the command buffer's sampled encoders `encs` as
/// they are when it is resolved (before its signal):
/// 1. the open encoder, if it had GPU work when the timestamp arrived: its end;
/// 2. else the latest earlier encoder with work: its end (the work before the timestamp);
/// 3. else the first encoder from the open one (or the next one) on that got work: its start;
/// 4. else a marker.
pub fn attribute(encs: &[Enc], at: At) -> Source {
    let n = (at.entries as usize).min(encs.len());
    let open = at.open && n > 0;
    if open && at.open_worked {
        return Source::Slot(encs[n - 1].end());
    }
    let before = if open { n - 1 } else { n };
    if let Some(e) = encs[..before].iter().rev().find(|e| e.worked) {
        return Source::Slot(e.end());
    }
    match encs[before..].iter().find(|e| e.worked) {
        Some(e) => Source::Slot(e.start()),
        None => Source::Marker,
    }
}

/// How long the GPU clock is watched before its rate is fixed (two clock pairs at least this far apart).
pub const RATE_SPAN_NS: u64 = 100_000_000;

/// GPU clock rates a measurement within [SNAP_PPM] of is taken as exactly (Apple GPUs: nanosecond ticks;
/// the 24 MHz system timebase).
pub const NOMINAL: [u64; 2] = [1_000_000_000, 24_000_000];
/// 0.1 % (a real non-nominal rate is kept: 1 % would drift 50 ms per 5 s calibration refresh).
pub const SNAP_PPM: u64 = 1_000;

/// The GPU clock's rate in ticks per second from `ticks` counted over `ns` host nanoseconds, snapped to a
/// [NOMINAL] rate when within [SNAP_PPM] of it; None when the span is shorter than [RATE_SPAN_NS] or the
/// clock did not advance.
pub fn rate(ticks: u64, ns: u64) -> Option<u64> {
    if ns < RATE_SPAN_NS || ticks == 0 {
        return None;
    }
    let hz = u64::try_from(u128::from(ticks) * 1_000_000_000 / u128::from(ns)).ok()?;
    if hz == 0 {
        return None;
    }
    let near = |nominal: u64| {
        u128::from(hz.abs_diff(nominal)) * 1_000_000 <= u128::from(nominal) * u128::from(SNAP_PPM)
    };
    Some(NOMINAL.into_iter().find(|&f| near(f)).unwrap_or(hz))
}

/// The process's GPU clock rate: the first (host ns, GPU ticks) pair, then fixed by the first pair at least
/// [RATE_SPAN_NS] later (a D3D frequency never changes while an app runs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rate {
    first: Option<(u64, u64)>,
    fixed: Option<u64>,
}

impl Rate {
    pub const fn new() -> Rate {
        Rate {
            first: None,
            fixed: None,
        }
    }

    /// Feeds a clock pair; returns the rate once fixed.
    pub fn feed(&mut self, host_ns: u64, gpu: u64) -> Option<u64> {
        if self.fixed.is_some() {
            return self.fixed;
        }
        let Some((h0, g0)) = self.first else {
            self.first = Some((host_ns, gpu));
            return None;
        };
        if host_ns < h0 || gpu < g0 {
            // a clock went back (sleep and wake reset the GPU clock): start over
            self.first = Some((host_ns, gpu));
            return None;
        }
        self.fixed = rate(gpu - g0, host_ns - h0);
        self.fixed
    }

    /// How much longer (ns) until a pair at `host_ns` can fix the rate (0: now; None: no first pair yet).
    pub fn wait_ns(&self, host_ns: u64) -> Option<u64> {
        if self.fixed.is_some() {
            return Some(0);
        }
        let (h0, _) = self.first?;
        Some((h0 + RATE_SPAN_NS).saturating_sub(host_ns))
    }
}
