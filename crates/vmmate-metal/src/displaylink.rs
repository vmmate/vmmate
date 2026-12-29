//! CoreVideo's display link and the Mach clocks it is stamped with (VS1,
//! docs/designs/display-vsync.md). The executor runs in winemagic.so or the GPU host process,
//! with no view or layer of its own, so `CVDisplayLink` (every macOS; deprecated since 15 but
//! present) is the vblank source there: `CADisplayLink` needs an NSView or NSScreen and
//! `CAMetalDisplayLink` a CAMetalLayer.
//!
//! The callback is a plain `fn` (no context allocation, no lifetime to outlive the link):
//! CoreVideo calls it on its own thread once per vblank of the link's display while the link
//! runs, with the time of the latest vsync (`inNow`).

use std::ffi::c_void;
use std::sync::OnceLock;

type LinkRef = *mut c_void;
type CvReturn = i32;
const CV_SUCCESS: CvReturn = 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SmpteTime {
    subframes: i16,
    subframe_divisor: i16,
    counter: u32,
    kind: u32,
    flags: u32,
    hours: i16,
    minutes: i16,
    seconds: i16,
    frames: i16,
}

/// `CVTimeStamp` (CoreVideo/CVBase.h).
#[repr(C)]
#[derive(Clone, Copy)]
struct CvTimeStamp {
    version: u32,
    video_time_scale: i32,
    video_time: i64,
    host_time: u64,
    rate_scalar: f64,
    video_refresh_period: i64,
    smpte_time: SmpteTime,
    flags: u64,
    reserved: u64,
}

const _: () = assert!(std::mem::size_of::<CvTimeStamp>() == 80);
/// `kCVTimeStampHostTimeValid` and `kCVTimeStampVideoRefreshPeriodValid`.
const HOST_TIME_VALID: u64 = 1 << 1;
const REFRESH_PERIOD_VALID: u64 = 1 << 3;

/// `CVTime`.
#[repr(C)]
#[derive(Clone, Copy)]
struct CvTime {
    time_value: i64,
    time_scale: i32,
    flags: i32,
}
/// `kCVTimeIsIndefinite`.
const TIME_INDEFINITE: i32 = 1 << 0;

type OutputCallback = unsafe extern "C" fn(
    LinkRef,
    *const CvTimeStamp,
    *const CvTimeStamp,
    u64,
    *mut u64,
    *mut c_void,
) -> CvReturn;

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    fn CVDisplayLinkCreateWithCGDisplay(display: u32, link: *mut LinkRef) -> CvReturn;
    fn CVDisplayLinkSetOutputCallback(
        link: LinkRef,
        callback: Option<OutputCallback>,
        context: *mut c_void,
    ) -> CvReturn;
    fn CVDisplayLinkStart(link: LinkRef) -> CvReturn;
    fn CVDisplayLinkStop(link: LinkRef) -> CvReturn;
    fn CVDisplayLinkIsRunning(link: LinkRef) -> u8;
    fn CVDisplayLinkRelease(link: LinkRef);
    fn CVDisplayLinkGetNominalOutputVideoRefreshPeriod(link: LinkRef) -> CvTime;
    fn CVDisplayLinkGetActualOutputVideoRefreshPeriod(link: LinkRef) -> f64;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGMainDisplayID() -> u32;
}

#[repr(C)]
#[derive(Default)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_continuous_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebase) -> i32;
}

/// The Mach tick -> ns ratio (125/3 on Apple Silicon, 1/1 on Intel).
fn timebase() -> (u64, u64) {
    static T: OnceLock<(u64, u64)> = OnceLock::new();
    *T.get_or_init(|| {
        let mut t = MachTimebase::default();
        // SAFETY: a valid out pointer.
        let ok = unsafe { mach_timebase_info(&mut t) } == 0;
        if ok && t.numer != 0 && t.denom != 0 {
            (u64::from(t.numer), u64::from(t.denom))
        } else {
            (1, 1)
        }
    })
}

/// Mach ticks (`mach_absolute_time` or `mach_continuous_time` units) in ns.
pub fn ticks_to_ns(ticks: u64) -> u64 {
    let (n, d) = timebase();
    (u128::from(ticks) * u128::from(n) / u128::from(d)).min(u128::from(u64::MAX)) as u64
}

/// `mach_absolute_time` in seconds: the host clock of a command buffer's GPUStartTime and
/// GPUEndTime (CACurrentMediaTime's).
pub fn host_now_seconds() -> f64 {
    // SAFETY: no arguments.
    ticks_to_ns(unsafe { mach_absolute_time() }) as f64 * 1e-9
}

/// `mach_continuous_time` in ns: the clock Wine's QueryPerformanceCounter counts on macOS
/// (x 100 ns), which goes on while the Mac sleeps.
pub fn continuous_now_ns() -> u64 {
    // SAFETY: no arguments.
    ticks_to_ns(unsafe { mach_continuous_time() })
}

/// A `mach_absolute_time` instant (CVTimeStamp.hostTime, `std::time::Instant` on macOS) as
/// `mach_continuous_time` ns: the two differ by the time the Mac slept, read now.
pub fn absolute_ticks_to_continuous_ns(host_time: u64) -> u64 {
    // SAFETY: no arguments.
    let (abs, cont) = unsafe { (mach_absolute_time(), mach_continuous_time()) };
    ticks_to_ns(host_time).saturating_add(ticks_to_ns(cont.saturating_sub(abs)))
}

/// A `mach_continuous_time` instant in ns as host seconds (`mach_absolute_time`, the clock of
/// `presentDrawable:atTime:`): the two differ by the time the Mac slept, read now.
pub fn continuous_ns_to_host_seconds(ns: u64) -> f64 {
    // SAFETY: no arguments.
    let (abs, cont) = unsafe { (mach_absolute_time(), mach_continuous_time()) };
    let ahead = ns as i128 - ticks_to_ns(cont) as i128;
    (ticks_to_ns(abs) as i128 + ahead) as f64 * 1e-9
}

/// The main display (where vmmate's Windows screen is).
pub fn main_display() -> u32 {
    // SAFETY: no arguments.
    unsafe { CGMainDisplayID() }
}

/// One vblank as the link reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tick {
    /// The latest vsync, `mach_absolute_time` ticks.
    pub host_time: u64,
    /// The refresh period `num / den` seconds from the timestamp (0 / 0: not given).
    pub period_num: i64,
    pub period_den: i32,
}

/// A running or stopped display link on one display. Dropping it stops and releases it.
pub struct DisplayLink {
    link: LinkRef,
    display: u32,
}

// SAFETY: CVDisplayLink is a thread-safe CoreFoundation object; this wrapper only calls its
// documented functions, from whichever thread owns the wrapper.
unsafe impl Send for DisplayLink {}

unsafe extern "C" fn trampoline(
    _link: LinkRef,
    now: *const CvTimeStamp,
    _output: *const CvTimeStamp,
    _flags_in: u64,
    _flags_out: *mut u64,
    context: *mut c_void,
) -> CvReturn {
    if now.is_null() || context.is_null() {
        return CV_SUCCESS;
    }
    // SAFETY: CoreVideo passes a valid timestamp for the call; `context` is the `fn(&Tick)`
    // DisplayLink::new stored (a plain function pointer, valid for the process).
    let (ts, f) = unsafe { (*now, std::mem::transmute::<*mut c_void, fn(&Tick)>(context)) };
    if ts.flags & HOST_TIME_VALID == 0 {
        return CV_SUCCESS;
    }
    let (num, den) = if ts.flags & REFRESH_PERIOD_VALID != 0
        && ts.video_refresh_period > 0
        && ts.video_time_scale > 0
    {
        (ts.video_refresh_period, ts.video_time_scale)
    } else {
        (0, 0)
    };
    // never unwind into CoreVideo
    let _ = std::panic::catch_unwind(|| {
        f(&Tick {
            host_time: ts.host_time,
            period_num: num,
            period_den: den,
        })
    });
    CV_SUCCESS
}

impl DisplayLink {
    /// A stopped link on `display` that calls `on_vblank` per vblank once started; None if
    /// CoreVideo cannot make one (no such display, a headless session).
    pub fn new(display: u32, on_vblank: fn(&Tick)) -> Option<Self> {
        let mut link: LinkRef = std::ptr::null_mut();
        // SAFETY: valid out pointer.
        if unsafe { CVDisplayLinkCreateWithCGDisplay(display, &mut link) } != CV_SUCCESS
            || link.is_null()
        {
            return None;
        }
        let me = Self { link, display };
        // SAFETY: a live link; the context is a function pointer, valid for the process.
        let rc = unsafe {
            CVDisplayLinkSetOutputCallback(link, Some(trampoline), on_vblank as *mut c_void)
        };
        (rc == CV_SUCCESS).then_some(me)
    }
    pub fn display(&self) -> u32 {
        self.display
    }
    pub fn start(&self) -> bool {
        // SAFETY: a live link.
        unsafe { CVDisplayLinkStart(self.link) == CV_SUCCESS }
    }
    /// Stops the link (CoreVideo waits for a callback in progress).
    pub fn stop(&self) {
        // SAFETY: a live link.
        unsafe { CVDisplayLinkStop(self.link) };
    }
    pub fn is_running(&self) -> bool {
        // SAFETY: a live link.
        unsafe { CVDisplayLinkIsRunning(self.link) != 0 }
    }
    /// The display's nominal refresh period as `num / den` seconds, None when indefinite.
    pub fn nominal_period(&self) -> Option<(i64, i32)> {
        // SAFETY: a live link.
        let t = unsafe { CVDisplayLinkGetNominalOutputVideoRefreshPeriod(self.link) };
        (t.flags & TIME_INDEFINITE == 0 && t.time_value > 0 && t.time_scale > 0)
            .then_some((t.time_value, t.time_scale))
    }
    /// The measured refresh period in seconds (0 while the link is stopped or has not measured
    /// one yet).
    pub fn actual_period_secs(&self) -> f64 {
        // SAFETY: a live link.
        unsafe { CVDisplayLinkGetActualOutputVideoRefreshPeriod(self.link) }
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        // SAFETY: a live link, released exactly once.
        unsafe {
            CVDisplayLinkStop(self.link);
            CVDisplayLinkRelease(self.link);
        }
    }
}
