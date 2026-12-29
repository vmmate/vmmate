//! The display's vblank clock on the host side (VS1, docs/designs/display-vsync.md; switch
//! `VMMATE_VSYNC`, real by default, `off` the kill switch: [`vmmate_gpucmd::vsync::Mode`]).
//!
//! One process-wide CoreVideo display link on the main display writes every vblank into a
//! process-wide [`VBlankCell`] in `mach_continuous_time` ns (the clock Wine's QPC counts);
//! executor sessions copy it into their ring for the app side's pacer ([`snapshot`]) and the
//! host pacer snaps to it. The link starts on the first paced Present ([`demand`]); a reaper
//! thread stops it 2 s after the last one (an idle app costs no wakeups) and recreates it when
//! it goes silent for 250 ms while presents arrive (display reconfigured or unplugged, lid
//! closed, Mac asleep) or when the main display changed.
//!
//! The callback never takes a lock: it only stores atomics. Start, stop and recreate happen
//! under one mutex (CVDisplayLinkStop waits for a callback in progress, which never waits on
//! that mutex).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use vmmate_gpucmd::vsync::{Mode, PERIOD_FRAC_BITS, VBlank, VBlankCell};
use vmmate_metal::displaylink::{self, DisplayLink, Tick};

/// The link stops this long after the last paced Present.
const IDLE_NS: u64 = 2_000_000_000;
/// A running link that has not called back for this long is recreated.
const SILENT_NS: u64 = 250_000_000;
/// The reaper's period.
const REAP: Duration = Duration::from_millis(250);
/// The measured period is used when it is within 1 / TRUST_PARTS (2 %) of the nominal one.
const TRUST_PARTS: u64 = 50;

static CELL: VBlankCell = VBlankCell::new();
/// Continuous ns of the last paced Present and of the last callback.
static DEMAND_NS: AtomicU64 = AtomicU64::new(0);
static TICK_NS: AtomicU64 = AtomicU64::new(0);
/// When the current link started: only ticks after it are its own.
static STARTED_NS: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The measured period (2^-16 ns, 0: none trusted yet) and the display's top rate.
static MEASURED_FP: AtomicU64 = AtomicU64::new(0);
static MAX_HZ: AtomicU32 = AtomicU32::new(0);

struct State {
    link: Option<DisplayLink>,
    /// When the current link started (continuous ns).
    started_ns: u64,
    /// When making one last failed (0: never): no retry for [`RETRY_NS`].
    failed_ns: u64,
    /// Silent links recreated in a row (backoff: the Mac asleep or the display gone while
    /// presents go on), and when the last one was.
    silent_runs: u32,
    silent_ns: u64,
    reaper: bool,
}

/// A link that could not be made is not tried again for this long.
const RETRY_NS: u64 = 5_000_000_000;

static STATE: Mutex<State> = Mutex::new(State {
    link: None,
    started_ns: 0,
    failed_ns: 0,
    silent_runs: 0,
    silent_ns: 0,
    reaper: false,
});

/// `VMMATE_VSYNC` (read once, [`Mode::of`]): real (the default) paces on the display's vblanks;
/// `observe` only publishes them (the app side measures its virtual grid against them, nothing
/// paces by them); `off` neither.
fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| Mode::of(vmmate_brand::var("VMMATE_VSYNC").ok().as_deref()))
}

/// The host pacer snaps to the display's vblanks (VMMATE_VSYNC real, the default).
pub fn real() -> bool {
    mode().real()
}

/// The display link runs and its vblanks are published (VMMATE_VSYNC real or `observe`).
pub fn publishes() -> bool {
    mode().publishes()
}

/// `mach_continuous_time` now, ns (the cell's clock).
pub fn continuous_now_ns() -> u64 {
    displaylink::continuous_now_ns()
}

/// The display's latest vblank, None when off, before the link's first callback, or when the
/// link is stopped or silent (the app side keeps its last real grid; the host pacer falls back
/// to its own period).
pub fn snapshot() -> Option<VBlank> {
    if !publishes() || !RUNNING.load(Ordering::Acquire) {
        return None;
    }
    let tick = TICK_NS.load(Ordering::Acquire);
    // a callback of the current link (the cell may still hold the previous link's grid)
    if tick <= STARTED_NS.load(Ordering::Relaxed)
        || continuous_now_ns().saturating_sub(tick) > SILENT_NS
    {
        return None;
    }
    CELL.load()
}

/// A paced Present (or GL swap) is happening: keep the link running, start it if stopped.
pub fn demand() {
    if !publishes() {
        return;
    }
    DEMAND_NS.store(continuous_now_ns(), Ordering::Relaxed);
    if RUNNING.load(Ordering::Acquire) {
        return;
    }
    // never wait on the reaper (it may be stopping or recreating the link): the next paced
    // Present tries again
    let Ok(mut st) = STATE.try_lock() else {
        return;
    };
    if !RUNNING.load(Ordering::Acquire) {
        start(&mut st);
    }
}

/// The top refresh rate the controller found for the screen (`VMMATE_SCREEN=WxH@hz`), 0 if
/// none: NSScreen.maximumFramesPerSecond, which this process cannot ask (no AppKit).
pub(crate) fn screen_hz() -> u32 {
    static HZ: OnceLock<u32> = OnceLock::new();
    *HZ.get_or_init(|| {
        vmmate_brand::var("VMMATE_SCREEN")
            .ok()
            .and_then(|s| {
                s.split_once('@')
                    .and_then(|(_, hz)| hz.trim().parse::<u32>().ok())
            })
            .map_or(0, |hz| hz.clamp(24, 240))
    })
}

fn start(st: &mut State) {
    st.link = None;
    let now = continuous_now_ns();
    if st.failed_ns != 0 && now.saturating_sub(st.failed_ns) < RETRY_NS {
        return;
    }
    let Some(link) = DisplayLink::new(displaylink::main_display(), on_vblank) else {
        st.failed_ns = now;
        log_once("no display link for the main display: pacing stays on the virtual clock");
        return;
    };
    let nominal_hz = link
        .nominal_period()
        .and_then(|(n, d)| VBlank::period_fp_from_secs(n, d))
        .map_or(0, |p| {
            VBlank {
                period_fp: p,
                ..VBlank::default()
            }
            .hz()
        });
    MAX_HZ.store(nominal_hz.max(screen_hz()), Ordering::Relaxed);
    MEASURED_FP.store(0, Ordering::Relaxed);
    if !link.start() {
        st.failed_ns = now;
        log_once("the display link did not start: pacing stays on the virtual clock");
        return;
    }
    st.started_ns = now;
    STARTED_NS.store(now, Ordering::Relaxed);
    TICK_NS.store(now, Ordering::Release);
    st.link = Some(link);
    RUNNING.store(true, Ordering::Release);
    if !st.reaper {
        st.reaper = std::thread::Builder::new()
            .name("vmmate-vsync".into())
            .spawn(reaper)
            .is_ok();
    }
}

fn stop(st: &mut State) {
    RUNNING.store(false, Ordering::Release);
    if let Some(l) = st.link.take() {
        l.stop();
    }
}

/// Stops an idle link, recreates a silent one or one on a display that is no longer the
/// main one, and refreshes the measured period. Ends when the link is stopped for idleness.
fn reaper() {
    loop {
        std::thread::sleep(REAP);
        let Ok(mut st) = STATE.lock() else {
            return;
        };
        let now = continuous_now_ns();
        let Some((display, secs, nominal)) = st.link.as_ref().map(|l| {
            (
                l.display(),
                l.actual_period_secs(),
                l.nominal_period()
                    .and_then(|(n, d)| VBlank::period_fp_from_secs(n, d)),
            )
        }) else {
            st.reaper = false;
            RUNNING.store(false, Ordering::Release);
            return;
        };
        if now.saturating_sub(DEMAND_NS.load(Ordering::Relaxed)) > IDLE_NS {
            stop(&mut st);
            st.reaper = false;
            return;
        }
        let silent = now.saturating_sub(TICK_NS.load(Ordering::Relaxed)) > SILENT_NS
            && now.saturating_sub(st.started_ns) > SILENT_NS;
        if silent {
            // 250 ms, 500 ms, 1 s ... 8 s between recreates while the link stays silent
            let wait = SILENT_NS << st.silent_runs.min(5);
            if now.saturating_sub(st.silent_ns) >= wait {
                st.silent_runs = st.silent_runs.saturating_add(1);
                st.silent_ns = now;
                stop(&mut st);
                start(&mut st);
            }
            continue;
        }
        st.silent_runs = 0;
        if display != displaylink::main_display() {
            stop(&mut st);
            start(&mut st);
            continue;
        }
        if let Some(nominal) = nominal
            && secs > 0.0
            && secs < 1.0
        {
            let measured = (secs * 1e9 * f64::from(1u32 << PERIOD_FRAC_BITS)) as u64;
            let ok = measured.abs_diff(nominal) <= nominal / TRUST_PARTS;
            MEASURED_FP.store(if ok { measured } else { 0 }, Ordering::Relaxed);
        }
    }
}

/// CoreVideo's thread, once per vblank: stores the vblank (no lock, no allocation).
fn on_vblank(t: &Tick) {
    let last_ns = displaylink::absolute_ticks_to_continuous_ns(t.host_time);
    let measured = MEASURED_FP.load(Ordering::Relaxed);
    let period_fp = if measured != 0 {
        measured
    } else {
        match VBlank::period_fp_from_secs(t.period_num, t.period_den) {
            Some(p) => p,
            None => return,
        }
    };
    CELL.store(&VBlank {
        period_fp,
        last_ns,
        max_hz: MAX_HZ.load(Ordering::Relaxed),
    });
    TICK_NS.store(continuous_now_ns(), Ordering::Release);
}

fn log_once(what: &str) {
    static DONE: AtomicBool = AtomicBool::new(false);
    if !DONE.swap(true, Ordering::Relaxed) {
        eprintln!("vmmate vsync: {what}");
    }
}
