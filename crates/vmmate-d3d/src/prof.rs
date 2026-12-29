//! Opt-in per-call cost counters (`VMMATE_D3D_PROFILE=<seconds>`): how often the app
//! calls the expensive entry points, how many bytes they move and how long they take
//! (wall time on the calling thread), summed over an interval and written as one line
//! to the D3D log every `<seconds>`. Off (one relaxed load per call site) by default.
//!
//! Wall time, not thread CPU: Wine threads' CPU clocks read ~0 under Rosetta.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// What a counter measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Ev {
    Draw,
    Clear,
    Map,
    Unmap,
    UpdateSubresource,
    CopyResource,
    CopyRegion,
    Present,
    /// Time inside the executor (winemagic's synchronous kick), bytes = commands.
    Kick,
    Flush,
    Readback,
    /// Bytes staged into the upload heap (buffer and texture updates).
    Upload,
    /// App Flushes left for the next submission (small batches).
    DeferredFlush,
    /// Draws skipped: a geometry/hull/domain shader was bound (not executed yet).
    SkippedDraw,
    /// Blocking fence waits on an asynchronous executor (frame latency, readbacks, heap).
    FenceWait,
    /// Map(READ) served by a readback issued at the copy: done already (bytes = frames
    /// since the copy) / still waited for / none issued (read back at the Map).
    AheadReady,
    AheadWait,
    AheadMiss,
    /// Desktop (winemac) presents: the StretchDIBits of the read-back frame, bytes = pixels.
    DesktopBlit,
    /// Direct3D 12 ExecuteCommandLists: the whole call, the replay's stage binds, the
    /// pipeline state and input assembly, the submission at its end.
    D12Exec,
    D12Bind,
    D12Pso,
    D12Ia,
    D12Submit,
    /// Stage binds that only uploaded root constants (`StageMemo` hits); the descriptor
    /// reads of full binds; their D3D11 calls.
    D12Memo,
    D12Tables,
    D12Set,
    /// Replayed commands by kind: draws (with their binds), dispatches, state, copies.
    D12CDraw,
    D12CDispatch,
    D12CState,
    D12CCopy,
    D12COther,
    /// Copies by kind: buffer to buffer, texture to texture, upload footprint to texture,
    /// texture to readback footprint.
    D12CopyBuf,
    D12CopyTex,
    D12CopyUp,
    D12CopyBack,
    /// Upload-heap ranges copied to their GPU buffer at replay (buffers the executor does
    /// not read in place), bytes = range lengths. Zero when every upload buffer is in place.
    D12Sync,
    /// Presents that waited for room in the queue thread (frame latency back-pressure on
    /// the app's thread), and the queue thread's jobs (replays, signals, presents).
    D12QueueWait,
    D12Job,
    /// Parallel list replay (`VMMATE_D3D12_PARALLEL`): a list replayed on a worker (bytes =
    /// its chunk's records), a chunk spliced on the queue thread (bytes = the same), and the
    /// queue thread's waits for a list a worker was still replaying.
    D12Par,
    D12Splice,
    D12SpWait,
    /// RB1 (`VMMATE_D3D11_READBACK2=1`): readbacks issued ahead submitted on their own,
    /// before the next draw or dispatch.
    Rb2Flush,
    /// Map(READ) served by a readback issued ahead that was already done while later
    /// submitted work was still on the GPU: the Map overlapped GPU work instead of waiting
    /// for it (either arm, so an A/B compares them).
    RbOverlap,
    /// D3D11 binding calls (Set* and the like, `Context::bind`), bytes = slots they changed;
    /// and those that changed no slot (an early-out before the recorder lock could skip them).
    Bind,
    BindSame,
    /// OMSetRenderTargets' unbinding of shader resources that read the new outputs.
    Hazards,
}

const N: usize = Ev::Hazards as usize + 1;
const NAMES: [&str; N] = [
    "draw",
    "clear",
    "map",
    "unmap",
    "update",
    "copy",
    "copyreg",
    "present",
    "kick",
    "flush",
    "readback",
    "upload",
    "deferred",
    "skipped",
    "fencewait",
    "ahead_ready",
    "ahead_wait",
    "ahead_miss",
    "desktop_blit",
    "d12exec",
    "d12bind",
    "d12pso",
    "d12ia",
    "d12submit",
    "d12memo",
    "d12tables",
    "d12set",
    "c_draw",
    "c_dispatch",
    "c_state",
    "c_copy",
    "c_other",
    "copy_buf",
    "copy_tex",
    "copy_up",
    "copy_back",
    "d12sync",
    "d12qwait",
    "d12job",
    "d12par",
    "d12splice",
    "d12spwait",
    "rb2_flush",
    "rb_overlap",
    "bind",
    "bind_same",
    "hazards",
];

struct Counters {
    calls: [AtomicU64; N],
    bytes: [AtomicU64; N],
    ns: [AtomicU64; N],
}

static ON: AtomicBool = AtomicBool::new(false);
static PERIOD: OnceLock<Option<Duration>> = OnceLock::new();
static C: Counters = Counters {
    calls: [const { AtomicU64::new(0) }; N],
    bytes: [const { AtomicU64::new(0) }; N],
    ns: [const { AtomicU64::new(0) }; N],
};
static START: OnceLock<std::sync::Mutex<Instant>> = OnceLock::new();

/// Reads `VMMATE_D3D_PROFILE` once (device creation calls this).
pub fn init() {
    let p = *PERIOD.get_or_init(|| {
        vmmate_brand::var("VMMATE_D3D_PROFILE")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&s| s > 0)
            .map(Duration::from_secs)
    });
    if p.is_some() {
        START.get_or_init(|| std::sync::Mutex::new(Instant::now()));
        ON.store(true, Relaxed);
    }
}

#[inline]
pub fn on() -> bool {
    ON.load(Relaxed)
}

/// A started measurement (None while profiling is off).
#[inline]
pub fn start() -> Option<Instant> {
    on().then(Instant::now)
}

/// Counts one call of `ev` that moved `bytes`, timed from `t`.
#[inline]
pub fn done(ev: Ev, t: Option<Instant>, bytes: usize) {
    let Some(t) = t else { return };
    let i = ev as usize;
    C.calls[i].fetch_add(1, Relaxed);
    C.bytes[i].fetch_add(bytes as u64, Relaxed);
    C.ns[i].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
}

/// Counts `calls` calls of `ev` that moved `bytes` and took `ns` (measured by the caller).
#[inline]
pub fn add(ev: Ev, calls: u64, bytes: u64, ns: u64) {
    if !on() || calls == 0 {
        return;
    }
    let i = ev as usize;
    C.calls[i].fetch_add(calls, Relaxed);
    C.bytes[i].fetch_add(bytes, Relaxed);
    C.ns[i].fetch_add(ns, Relaxed);
}

/// Times its scope as one call of an event (see [`done`]); `bytes` may be set inside.
pub struct Scope {
    ev: Ev,
    t: Option<Instant>,
    pub bytes: usize,
}

impl Scope {
    #[inline]
    pub fn new(ev: Ev) -> Scope {
        Scope {
            ev,
            t: start(),
            bytes: 0,
        }
    }
}

impl Drop for Scope {
    #[inline]
    fn drop(&mut self) {
        done(self.ev, self.t, self.bytes);
    }
}

/// The interval's summary when it is due (and resets the counters), else None.
pub fn due() -> Option<String> {
    let period = (*PERIOD.get()?)?;
    let start = START.get()?;
    let mut s = start.lock().ok()?;
    let el = s.elapsed();
    if el < period {
        return None;
    }
    *s = Instant::now();
    drop(s);
    Some(summary(el))
}

fn summary(el: Duration) -> String {
    let secs = el.as_secs_f64();
    let mut out = format!("profile {secs:.1}s:");
    for (i, name) in NAMES.iter().enumerate() {
        let calls = C.calls[i].swap(0, Relaxed);
        let bytes = C.bytes[i].swap(0, Relaxed);
        let ns = C.ns[i].swap(0, Relaxed);
        if calls == 0 {
            continue;
        }
        out.push_str(&format!(
            " {name} {:.1}/s {:.1}KB/s {:.2}ms/s;",
            calls as f64 / secs,
            bytes as f64 / secs / 1024.0,
            ns as f64 / secs / 1e6
        ));
    }
    out
}
