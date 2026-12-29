//! The engine in a Wine process: render streams (mix.rs) on one CoreAudio HAL output unit per
//! output device, Rust doing the mixing, conversion and resampling in the unit's render callback;
//! the unit's setup and teardown bounded like Wine's driver (patch 0153: a hung CoreAudio never
//! hangs the program); the timer threads mmdevapi runs per stream woken by the mixer, not by a
//! free-running sleep loop.
//!
//! `VMMATE_AUDIO_SINK=null` mixes on a clock thread without CoreAudio (benches, headless tests).
//!
//! `VMMATE_AUDIO_LOWLAT=1` (docs/designs/audio-latency.md, default off): application calls stay off
//! the mixer's lock, the render callback makes no syscall (the timer thread reads what it
//! publishes instead of being signalled), the device's I/O buffer goes to 5 ms or to what a stream's
//! period asks, and device rate changes and the loss of the default device are followed.

use crate::abi::*;
use crate::format;
use crate::lifecycle::{RefusalFloor, Refused, Tracker};
use crate::mix::{Core, Got, GuestMem, RatePrep, State, fill_silence};
use crate::sys::*;
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::Duration;

const MAGIC: u64 = 0x766d_6d61_7465_6175; // "vmmateau"
/// how long a Windows thread waits for CoreAudio to make or start a unit (Wine's CA_UNIT_TIMEOUT_MS)
const UNIT_TIMEOUT: Duration = Duration::from_millis(2000);

/// mmdevapi's default period, in 100 ns (its `min_def_period`)
const DEF_PERIOD: i64 = 100_000;
/// the shortest device period reported with the switch on, in 100 ns; VMMATE_AUDIO_MIN_PERIOD
const MIN_PERIOD: i64 = 30_000;
/// the smallest device buffer ever asked for, in frames (as VMMATE_AUDIO_FRAMES' clamp)
const MIN_FRAMES: u32 = 32;
/// how long after the expected end of a pass the timer thread looks at it
const TICK_SLACK_NS: u64 = 250_000;
/// the timer thread's longest sleep (bounds release_stream's wait for it)
const TICK_MAX_SLEEP_NS: u64 = 20_000_000;
/// waiting for macOS to name a new default output after the old one died
const FOLLOW_TRIES: u32 = 10;
const FOLLOW_WAIT: Duration = Duration::from_millis(100);
/// how long PROCESS_DETACH waits for the threads that can run this library's code: one bounded job
/// each, and a second that started just before the flags were set
const TEARDOWN_WAIT: Duration = Duration::from_millis(2 * UNIT_TIMEOUT.as_millis() as u64);

/// VMMATE_AUDIO_LOWLAT, read once: on unless `0` since the all-on build
pub fn lowlat() -> bool {
    static L: OnceLock<bool> = OnceLock::new();
    *L.get_or_init(|| lowlat_switch(std::env::var("VMMATE_AUDIO_LOWLAT").ok().as_deref()))
}

fn lowlat_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// VMMATE_AUDIO_LOWLAT_AUTO=1, read once: under LOWLAT the device keeps its own
/// buffer unless a stream asks for a period under 10 ms; off by default until measured.
pub fn lowlat_auto() -> bool {
    static A: OnceLock<bool> = OnceLock::new();
    *A.get_or_init(|| std::env::var("VMMATE_AUDIO_LOWLAT_AUTO").ok().as_deref() == Some("1"))
}

/// The device buffer for a device at `rate` that had `native` frames: at most 5 ms (always, or with
/// `auto` only once a stream asks for a period under 10 ms), lower when a stream's period asks for it
/// (`periods`: frames at the device's rate, 0 ignored), never more than it had, inside the device's
/// `range`.
pub fn plan_frames(
    rate: u32,
    native: u32,
    range: (u32, u32),
    periods: impl IntoIterator<Item = u32>,
    auto: bool,
) -> u32 {
    let mut want = native;
    let mut short = !auto;
    for p in periods {
        if p > 0 {
            want = want.min(p);
            short |= p < rate / 100;
        }
    }
    if short {
        want = want.min(rate / 200);
    }
    want.max(MIN_FRAMES).clamp(range.0, range.1.max(range.0))
}

/// The minimum period to report: `floor` (100 ns), or what the device's smallest buffer lasts if
/// longer, never above the default period.
pub fn min_period_hns(floor: i64, rate: u32, range_min: u32) -> i64 {
    let rate = rate.max(1) as i64;
    // rounded up: a period shorter than the device's smallest buffer cannot be served
    let device = (range_min as i64 * 10_000_000 + rate - 1) / rate;
    floor.max(device).min(DEF_PERIOD)
}

/// The ring for a shared stream on a device pulling `device` (100 ns) per pass. A pass takes one
/// device buffer at once and the application refills once a period, so the ring holds a period and
/// two device buffers, the second against a late wake (3 periods when the device runs at the period
/// or faster, as mmdevapi asks). mmdevapi bumps a short request to 3 default periods; Windows gives
/// such a stream about 22 ms, which this keeps while the device allows it and never goes above what
/// was asked. Any other stream grows if its ring is too small for the device.
pub fn ring_duration(lowlat: bool, share: u32, duration: i64, period: i64, device: i64) -> i64 {
    if !lowlat || share != AUDCLNT_SHAREMODE_SHARED {
        return duration;
    }
    let need = period.saturating_add(device.saturating_mul(2));
    if period == DEF_PERIOD && duration == 3 * DEF_PERIOD {
        (2 * DEF_PERIOD + 20_000).max(need).min(duration)
    } else {
        duration.max(need)
    }
}

static TRACKED: Tracker = Tracker::new();

/// Runs `f` on a thread PROCESS_DETACH waits for; false (and logged unless detaching) when it was
/// not started. If the thread list stayed locked (a thread died holding it), `f` still gets a
/// thread of its own, untracked as without the switch: run inline instead, a job of `bounded`
/// would lose its bound (shutdown would dispose of units under the loader lock and skip giving
/// the device its buffer back).
fn track(name: &str, f: impl FnOnce() + Send + 'static) -> bool {
    match TRACKED.spawn(name, f) {
        Ok(()) => true,
        Err(Refused::Closed) => false,
        Err(Refused::Busy(f)) => {
            log!("{name} thread untracked (the thread list stayed locked)");
            match std::thread::Builder::new().name(name.into()).spawn(f) {
                Ok(_) => true,
                Err(e) => {
                    log!("{name} thread not started ({e})");
                    false
                }
            }
        }
        Err(Refused::Os(e)) => {
            log!("{name} thread not started ({e})");
            false
        }
    }
}

/// The host clock in ns (the refusal floor's time base).
fn now_ns() -> u64 {
    host_to_ns(host_now())
}

/// The device's I/O buffer before this process lowered it, by device: read once per device, so
/// neither a rebuilt nor a new output takes our own lowered size for the device's.
static NATIVE: Mutex<Vec<(AudioObjectId, u32)>> = Mutex::new(Vec::new());

fn first_native(dev: AudioObjectId, read: impl FnOnce() -> Option<u32>) -> Option<u32> {
    let mut g = NATIVE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, n)) = g.iter().find(|(d, _)| *d == dev) {
        return Some(n);
    }
    let n = read()?;
    g.push((dev, n));
    Some(n)
}

/// Serialises setting a device's I/O buffer with giving it back: an output's ask and a released
/// output's restore never land in the wrong order.
static BUFFER_SET: Mutex<()> = Mutex::new(());

/// What the timer thread sees of its output (all in host ticks and device frames).
#[derive(Clone, Copy, Debug)]
pub struct TickIn {
    pub now: u64,
    pub total_frames: u64,
    /// `total_frames` at the last event
    pub seen_frames: u64,
    pub last_pass: u64,
    pub last_frames: u32,
    /// the last pass's length
    pub pass_ticks: u64,
    pub last_fire: u64,
    pub period_frames: u32,
    pub period_ticks: u64,
    pub slack_ticks: u64,
    pub max_sleep_ticks: u64,
    /// the stream is started: a stopped one gets its event every period with no pass (Windows
    /// keeps signalling a stopped stream; Wine's mmdevapi:render render.c:934 waits 20 ms)
    pub playing: bool,
}

/// Whether to set the stream's event now, and when to look again. The event comes once per stream
/// period of device frames (rounded to the nearest pass), or after 2 periods with no pass, as on
/// Windows while a device is stalled. The next look is just after the next pass should have ended;
/// a late pass is looked for every `slack_ticks` for one more pass, a device not running at the
/// period's pace.
pub fn tick(i: &TickIn) -> (bool, u64) {
    let due = i.period_frames.saturating_sub(i.last_frames / 2).max(1) as u64;
    let fire = i.total_frames.wrapping_sub(i.seen_frames) >= due
        || i.now.wrapping_sub(i.last_fire) >= if i.playing { 2 } else { 1 } * i.period_ticks;
    let cap = i.now + i.period_ticks.max(i.slack_ticks).min(i.max_sleep_ticks);
    let expected = i.last_pass + i.pass_ticks + i.slack_ticks;
    let next = if i.last_pass == 0 || i.now >= i.last_pass + 2 * i.pass_ticks + i.slack_ticks {
        cap
    } else if expected > i.now {
        expected.min(cap)
    } else {
        (i.now + i.slack_ticks).min(cap)
    };
    (fire, next)
}

pub fn log_enabled() -> bool {
    static L: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *L.get_or_init(|| std::env::var_os("VMMATE_AUDIO_LOG").is_some())
}
macro_rules! log {
    ($($t:tt)*) => { if $crate::host::log_enabled() { eprintln!("vmmate-audio: {}", format!($($t)*)); } };
}
pub(crate) use log;

/// Guest memory: NtAllocateVirtualMemory, below 2 GiB for a 32-bit (WoW64) caller.
pub struct NtMem {
    zero_bits: usize,
}
impl GuestMem for NtMem {
    fn alloc(&self, bytes: usize) -> *mut u8 {
        let Some(nt) = ntdll() else {
            #[cfg(test)]
            return crate::mix::tests::HeapMem.alloc(bytes);
            #[cfg(not(test))]
            return std::ptr::null_mut();
        };
        let mut p: *mut c_void = std::ptr::null_mut();
        let mut size = bytes;
        // SAFETY: ntdll's allocator, on the calling Wine thread
        let st = unsafe {
            (nt.alloc)(
                CURRENT_PROCESS,
                &mut p,
                self.zero_bits,
                &mut size,
                MEM_COMMIT,
                PAGE_READWRITE,
            )
        };
        if st != 0 {
            std::ptr::null_mut()
        } else {
            p as *mut u8
        }
    }
    unsafe fn free(&self, p: *mut u8) {
        if let Some(nt) = ntdll() {
            let mut p = p as *mut c_void;
            let mut size = 0usize;
            // SAFETY: an allocation of ours (the caller's contract)
            unsafe { (nt.free)(CURRENT_PROCESS, &mut p, &mut size, MEM_RELEASE) };
        } else {
            #[cfg(test)]
            // SAFETY: from HeapMem.alloc above (no ntdll in host tests)
            unsafe {
                crate::mix::tests::HeapMem.free(p)
            };
        }
    }
}

/// The streams an output mixes, read by its mixing thread without a lock or an allocation
/// (read-copy-update): writers build a new list off that thread, swap it in, wait for a pass in
/// progress to end, and free the old list. One mixing thread per output reads it.
pub struct StreamList {
    snap: AtomicPtr<Vec<Arc<Stream>>>,
    /// mixing passes reading `snap` now
    readers: AtomicUsize,
    /// serialises writers
    w: Mutex<()>,
}

impl StreamList {
    fn new() -> StreamList {
        StreamList {
            snap: AtomicPtr::new(Box::into_raw(Box::new(Vec::new()))),
            readers: AtomicUsize::new(0),
            w: Mutex::new(()),
        }
    }

    /// The mixer's view: wait-free, no allocation.
    fn read<R>(&self, f: impl FnOnce(&[Arc<Stream>]) -> R) -> R {
        // SeqCst on both sides (Dekker): a writer that saw readers == 0 after its swap knows any
        // later reader loads the new list.
        self.readers.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the list stays alive while `readers` counts this pass (update waits for it)
        let r = f(unsafe { &*self.snap.load(Ordering::SeqCst) });
        self.readers.fetch_sub(1, Ordering::Release);
        r
    }

    /// Replaces the list with `f(current)`. When this returns no mixing pass sees the old list.
    fn update(&self, f: impl FnOnce(&[Arc<Stream>]) -> Vec<Arc<Stream>>) {
        let _w = self.w.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: only writers swap `snap`, under `w`
        let new = Box::into_raw(Box::new(f(unsafe { &*self.snap.load(Ordering::Acquire) })));
        let old = self.snap.swap(new, Ordering::SeqCst);
        while self.readers.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        // SAFETY: from Box::into_raw; no reader holds it any more
        drop(unsafe { Box::from_raw(old) });
    }

    fn len(&self) -> usize {
        let _w = self.w.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: as in update
        unsafe { (*self.snap.load(Ordering::Acquire)).len() }
    }

    fn add(&self, s: Arc<Stream>) {
        self.update(|v| {
            let mut n = Vec::with_capacity(v.len() + 1);
            n.extend_from_slice(v);
            n.push(s);
            n
        });
    }

    fn remove(&self, s: *const Stream) {
        self.update(|v| {
            v.iter()
                .filter(|x| !std::ptr::eq(Arc::as_ptr(x), s))
                .cloned()
                .collect()
        });
    }
}

impl Drop for StreamList {
    fn drop(&mut self) {
        // SAFETY: from Box::into_raw; the last owner
        drop(unsafe { Box::from_raw(*self.snap.get_mut()) });
    }
}

pub struct Stream {
    magic: u64,
    /// what application threads and the mixer share
    pub core: Arc<Core>,
    /// the mixer's side; the render callback only ever tries it
    pub st: UnfairLock<State>,
    lowlat: bool,
    ticks: Semaphore,
    /// the mixer wakes the timer thread (an event handle is set)
    wants_ticks: AtomicBool,
    quit: AtomicBool,
    /// host time of the last mixing pass that played this stream
    last_mix: AtomicU64,
    /// odd while a mixing pass is working on this stream: position and `last_mix` are then mid-way
    pass_seq: AtomicU32,
    mem: NtMem,
    out: Arc<Output>,
}

/// One output device of this process: its unit (or the null sink) and the streams it mixes.
pub struct Output {
    dev: AtomicU32,
    rate: AtomicU32,
    pub channels: usize,
    pub mask: u32,
    latency_frames: AtomicU32,
    buffer_frames: AtomicU32,
    /// what the device had when this output was made
    native_frames: AtomicU32,
    range_min: AtomicU32,
    range_max: AtomicU32,
    /// a refused I/O buffer size holds the plan at what the device kept, for a while
    refusal: RefusalFloor,
    /// VMMATE_AUDIO_FRAMES asked: the buffer is set once and never planned
    fixed_frames: bool,
    lowlat: bool,
    /// the device was the default output when this output was made
    was_default: bool,
    /// the device died and this output should move to the new default (the reconfigure thread's)
    gone: AtomicBool,
    reconf_pending: AtomicBool,
    reconf_running: AtomicBool,
    /// published by every mixing pass for the timer threads, without a syscall
    total_frames: AtomicU64,
    last_frames: AtomicU32,
    last_pass: AtomicU64,
    /// the listeners' data. Leaked like `dead` (a CoreAudio listener's data outlives any owner) but
    /// emptied at release, so only this small cell stays. NO_ME with the switch off.
    me: &'static Mutex<Weak<Output>>,
    /// the first unit is being made: the reconfigure thread leaves the slot to start_unit, which
    /// kicks it once the unit is in
    starting: AtomicBool,
    streams: StreamList,
    unit: Mutex<Option<Unit>>,
    sink_stop: Arc<AtomicBool>,
    /// the device is gone (its IsAlive listener) or the process detached: stream calls answer
    /// AUDCLNT_E_DEVICE_INVALIDATED (Windows' answer; the application reopens an endpoint) and no
    /// new stream joins this output. Leaked: the CoreAudio listener's data outlives any owner.
    dead: &'static AtomicBool,
}

impl Output {
    fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }
    fn dev(&self) -> AudioObjectId {
        self.dev.load(Ordering::Acquire)
    }
    pub fn rate(&self) -> u32 {
        self.rate.load(Ordering::Acquire)
    }
    fn planned_frames(&self) -> u32 {
        self.planned_with(0)
    }
    /// The plan with one more stream's period (device frames, 0 for none).
    fn planned_with(&self, extra: u32) -> u32 {
        let rate = self.rate() as i64;
        // a pass may run while `streams` changes; this reads a snapshot on a non-real-time thread
        let periods: Vec<u32> = self.streams.read(|v| {
            v.iter()
                .map(|s| muldiv(s.core.period, rate, 10_000_000).clamp(0, u32::MAX as i64) as u32)
                .collect()
        });
        plan_frames(
            self.rate(),
            self.native_frames.load(Ordering::Acquire),
            (
                self.range_min
                    .load(Ordering::Acquire)
                    .max(self.refusal.floor(now_ns())),
                self.range_max.load(Ordering::Acquire),
            ),
            periods.into_iter().chain([extra]),
            lowlat_auto(),
        )
    }
    /// What the device pulls per pass, in frames: the last pass's size, or what was asked until
    /// the first pass.
    fn device_frames(&self) -> u32 {
        match self.last_frames.load(Ordering::Relaxed) {
            0 => self.buffer_frames.load(Ordering::Acquire),
            last => last,
        }
    }
    /// What the device will pull per pass once a new stream of `period` frames has joined: the plan
    /// with that stream in it, unless the passes show it does not do what it was asked.
    fn frames_for_new_stream(&self, period: u32) -> u32 {
        let device = self.device_frames();
        if self.fixed_frames || device > self.buffer_frames.load(Ordering::Acquire) {
            device
        } else {
            self.planned_with(period)
        }
    }
    /// The device refused a size inside its range: the plan goes no lower than what it
    /// kept for a while (RefusalFloor), then asks again; the reconfigure thread wakes for that.
    fn buffer_refused(&self, dev: AudioObjectId) {
        // unread, nothing is known to hold: the refused size is not made the floor (each probe
        // would ask for it again and the hold would turn permanent)
        if let Some(kept) = buffer_frame_size(dev) {
            self.buffer_frames.store(kept, Ordering::Release);
            self.refusal.refused(kept, now_ns());
        }
    }
}

impl Stream {
    /// Taken around application calls with the switch off: today's mutual exclusion with the mixer
    /// (a pass meeting it plays silence for this stream). With the switch on those calls only touch
    /// [`Core`], which needs no such thing.
    fn gate(&self) -> Option<Guard<'_, State>> {
        (!self.lowlat).then(|| self.st.lock())
    }
    /// The mixer's side, for the calls that need it. With the switch on nothing parks on this lock,
    /// so the render callback's unlock never makes a syscall.
    fn mixer(&self) -> Guard<'_, State> {
        if self.lowlat {
            self.st.lock_spin()
        } else {
            self.st.lock()
        }
    }
}

static OUTPUTS: Mutex<Vec<Arc<Output>>> = Mutex::new(Vec::new());
/// `Output::me` with the switch off: no listener uses it
static NO_ME: Mutex<Weak<Output>> = Mutex::new(Weak::new());
/// PROCESS_DETACH came: no new outputs
static DETACHED: AtomicBool = AtomicBool::new(false);
/// bounded CoreAudio jobs that missed their deadline and have not returned
static LATE: AtomicUsize = AtomicUsize::new(0);

/// Runs `f` on a thread of its own and waits at most UNIT_TIMEOUT. A late job keeps what it made
/// and drops it when CoreAudio returns.
fn bounded<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    // (result, late): the waiter and the job decide under one lock who owns the result
    type Slot<T> = (Mutex<(Option<T>, bool)>, Condvar);
    let slot: Arc<Slot<T>> = Arc::new((Mutex::new((None, false)), Condvar::new()));
    let job = slot.clone();
    let run = move || {
        let v = f();
        let mut g = job.0.lock().unwrap_or_else(|e| e.into_inner());
        if g.1 {
            // late: nobody waits; drop what was made here (Unit's Drop disposes of the unit)
            LATE.fetch_sub(1, Ordering::AcqRel);
            drop(g);
            drop(v);
        } else {
            g.0 = Some(v);
            job.1.notify_all();
        }
    };
    // with the switch on, a job (a late one above all) is a thread PROCESS_DETACH waits for
    let spawned = spawn_low(lowlat(), "vmmate-audio-job", run);
    if !spawned {
        return None;
    }
    let mut g = slot.0.lock().unwrap_or_else(|e| e.into_inner());
    let deadline = std::time::Instant::now() + UNIT_TIMEOUT;
    while g.0.is_none() {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            g.1 = true;
            LATE.fetch_add(1, Ordering::AcqRel);
            log!(
                "a CoreAudio job missed its {} ms deadline",
                UNIT_TIMEOUT.as_millis()
            );
            return None;
        }
        g = slot
            .1
            .wait_timeout(g, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    g.0.take()
}

/// A started HAL output unit. Dropping it stops and disposes of the unit; it keeps the output
/// (the callback's data) alive until then.
struct Unit {
    unit: AudioUnit,
    /// the device the listeners are on (the output may move on)
    dev: AudioObjectId,
    /// the device's IsAlive listener is registered (its data: the output's `dead` flag)
    listening: bool,
    /// with the switch on: the IsAlive listener that kicks the reconfigure thread
    listening_alive: bool,
    /// with the switch on: the rate listener that kicks the reconfigure thread
    listening_rate: bool,
    _out: Arc<Output>,
}
// SAFETY: an AudioUnit may be stopped and disposed of from any thread
unsafe impl Send for Unit {}
impl Drop for Unit {
    fn drop(&mut self) {
        // SAFETY: a unit this object made and started; the listener this object added
        unsafe {
            if self.listening {
                AudioObjectRemovePropertyListener(
                    self.dev,
                    &ALIVE_ADDR,
                    alive_cb,
                    self._out.dead as *const AtomicBool as *mut c_void,
                );
            }
            let me = self._out.me as *const Mutex<Weak<Output>> as *mut c_void;
            if self.listening_alive {
                AudioObjectRemovePropertyListener(self.dev, &ALIVE_ADDR, alive_low_cb, me);
            }
            if self.listening_rate {
                AudioObjectRemovePropertyListener(self.dev, &RATE_ADDR, rate_cb, me);
            }
            // stopped first: when Stop returns the render callback has returned for good
            AudioOutputUnitStop(self.unit);
            AudioUnitUninitialize(self.unit);
            AudioComponentInstanceDispose(self.unit);
        }
    }
}

fn null_sink() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // host tests never open CoreAudio
    cfg!(test) || *S.get_or_init(|| std::env::var("VMMATE_AUDIO_SINK").is_ok_and(|v| v == "null"))
}

const ALIVE_ADDR: PropAddr = PropAddr {
    selector: kDeviceIsAlive,
    scope: kScopeGlobal,
    element: 0,
};

/// kAudioDevicePropertyDeviceIsAlive changed (a CoreAudio notification thread): mark the output.
unsafe extern "C" fn alive_cb(
    dev: AudioObjectId,
    _n: u32,
    _addrs: *const PropAddr,
    client: *mut c_void,
) -> OsStatus {
    if !device_alive(dev) {
        // SAFETY: the output's leaked `dead` flag
        unsafe { &*(client as *const AtomicBool) }.store(true, Ordering::Release);
    }
    0
}

const RATE_ADDR: PropAddr = PropAddr {
    selector: kNominalSampleRate,
    scope: kScopeGlobal,
    element: 0,
};

/// The switch's IsAlive listener: a default device's loss is followed, any other is Windows' answer.
unsafe extern "C" fn alive_low_cb(
    dev: AudioObjectId,
    _n: u32,
    _addrs: *const PropAddr,
    client: *mut c_void,
) -> OsStatus {
    // SAFETY: the output's leaked `me`
    let me = unsafe { &*(client as *const Mutex<Weak<Output>>) };
    if !device_alive(dev)
        && let Some(o) = me.lock().unwrap_or_else(|e| e.into_inner()).upgrade()
    {
        if o.was_default {
            o.gone.store(true, Ordering::Release);
            kick_reconf(&o);
        } else {
            o.dead.store(true, Ordering::Release);
        }
    }
    0
}

/// The device's nominal rate changed (a CoreAudio notification thread).
unsafe extern "C" fn rate_cb(
    _dev: AudioObjectId,
    _n: u32,
    _addrs: *const PropAddr,
    client: *mut c_void,
) -> OsStatus {
    // SAFETY: the output's leaked `me`
    let me = unsafe { &*(client as *const Mutex<Weak<Output>>) };
    let o = me.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
    if let Some(o) = o {
        kick_reconf(&o);
    }
    0
}

/// Runs [`reconfigure`] on a thread of its own, one at a time; a kick during a run runs it again.
/// SeqCst on `reconf_pending` and `reconf_running` (Dekker): either this kick sees the thread gone
/// and starts one, or the thread, having cleared `reconf_running`, sees this kick's `pending`.
fn kick_reconf(out: &Arc<Output>) {
    out.reconf_pending.store(true, Ordering::SeqCst);
    if out.reconf_running.swap(true, Ordering::SeqCst) {
        return;
    }
    let o = out.clone();
    let started = track("vmmate-audio-reconf", move || {
        loop {
            o.reconf_pending.store(false, Ordering::SeqCst);
            reconfigure(&o);
            wait_for_probe(&o);
            o.reconf_running.store(false, Ordering::SeqCst);
            // a kick between the two stores found "running" and left: take it over
            if !o.reconf_pending.load(Ordering::SeqCst)
                || o.reconf_running.swap(true, Ordering::SeqCst)
            {
                break;
            }
        }
    });
    if !started {
        out.reconf_running.store(false, Ordering::SeqCst);
    }
}

/// A refused buffer size holds the plan up: the reconfigure thread stays until the hold ends and
/// then runs again (`reconf_pending`), so the planned size is asked for again. A kick, the output's
/// end or PROCESS_DETACH ends the wait at once (within 100 ms).
fn wait_for_probe(out: &Output) {
    let Some(at) = out.refusal.probe_at(now_ns()) else {
        return;
    };
    while !out_stopping(out) && !out.is_dead() && !out.reconf_pending.load(Ordering::SeqCst) {
        let now = now_ns();
        if now >= at {
            out.reconf_pending.store(true, Ordering::SeqCst);
            return;
        }
        std::thread::sleep(Duration::from_nanos((at - now).min(100_000_000)));
    }
}

/// The output is being torn down: nothing more should be done for it.
fn out_stopping(out: &Output) -> bool {
    out.sink_stop.load(Ordering::Acquire) || DETACHED.load(Ordering::Acquire)
}

/// The new default output for an output whose device died, if it can take this output's mix: it
/// has the same channel count. Waits a moment for macOS to name it.
fn follow_target(out: &Output) -> Option<AudioObjectId> {
    let old = out.dev();
    for _ in 0..FOLLOW_TRIES {
        if out_stopping(out) {
            return None;
        }
        let d = default_output_device();
        if d != kAudioObjectUnknown && d != old && device_alive(d) {
            let ch = output_channels(d)? as usize;
            return (ch.clamp(1, format::MAX_CHANNELS as usize) == out.channels).then_some(d);
        }
        std::thread::sleep(FOLLOW_WAIT);
    }
    None
}

/// The device changed under `out`, or its streams want another I/O buffer: brings the output in
/// line. On the reconfigure thread only. Every CoreAudio job that can hang is bounded, and every
/// failure marks the output dead (the application gets AUDCLNT_E_DEVICE_INVALIDATED). The TCC rule
/// is checked before anything touches the device.
fn reconfigure(out: &Arc<Output>) {
    if out.is_dead() || out.sink_stop.load(Ordering::Acquire) || DETACHED.load(Ordering::Acquire) {
        return;
    }
    if null_sink() || out.starting.load(Ordering::Acquire) {
        return;
    }
    let mut dev = out.dev();
    let gone = out.gone.swap(false, Ordering::AcqRel);
    if gone {
        let Some(d) = follow_target(out) else {
            log!("output {dev}: device gone, no default to follow");
            out.dead.store(true, Ordering::Release);
            return;
        };
        dev = d;
    }
    if !device_ok(dev) {
        log!("output {dev}: refused (unknown, or it or the default output has input)");
        out.dead.store(true, Ordering::Release);
        return;
    }
    let Some(rate) = nominal_rate(dev).map(|r| (r as u32).max(8000)) else {
        out.dead.store(true, Ordering::Release);
        return;
    };
    if gone || rate != out.rate() {
        if !rebuild_unit(out, dev, rate) {
            out.dead.store(true, Ordering::Release);
        }
        return;
    }
    out.latency_frames
        .store(output_latency_frames(dev), Ordering::Release);
    retune(out, dev);
}

/// Asks the device for the planned I/O buffer if that is not what was last asked.
fn retune(out: &Arc<Output>, dev: AudioObjectId) {
    if out.fixed_frames {
        return;
    }
    let want = out.planned_frames();
    if want == out.buffer_frames.load(Ordering::Acquire) {
        return;
    }
    let o = out.clone();
    let set = move || {
        let _set = BUFFER_SET.lock().unwrap_or_else(|e| e.into_inner());
        // under the lock: a release that set the flag restores after this, or this sees the flag
        out_stopping(&o) || set_buffer_frame_size(dev, want)
    };
    match bounded(set) {
        Some(true) => {
            out.buffer_frames.store(want, Ordering::Release);
            out.refusal.accepted(want);
            log!("output {dev}: I/O buffer {want} frames");
        }
        Some(false) => {
            out.buffer_refused(dev);
            log!("output {dev}: I/O buffer {want} frames refused");
        }
        None => log!("output {dev}: I/O buffer {want} frames: no answer"),
    }
}

/// Stops the unit, moves the output to `dev` at `rate`, re-rates its streams and starts a new unit.
/// False when CoreAudio failed or hung.
fn rebuild_unit(out: &Arc<Output>, dev: AudioObjectId, rate: u32) -> bool {
    let old = out.unit.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(u) = old
        && bounded(move || drop(u)).is_none()
    {
        return false;
    }
    if out_stopping(out) {
        return true;
    }
    let native = first_native(dev, || buffer_frame_size(dev))
        .unwrap_or(rate / 100)
        .clamp(MIN_FRAMES, 4096);
    let range = buffer_frame_range(dev).unwrap_or((native, native));
    out.native_frames.store(native, Ordering::Release);
    out.range_min.store(range.0, Ordering::Release);
    out.range_max.store(range.1, Ordering::Release);
    out.refusal.reset();
    out.latency_frames
        .store(output_latency_frames(dev), Ordering::Release);
    // the old unit's passes say nothing about the new one
    out.last_frames.store(0, Ordering::Relaxed);
    // under OUTPUTS: a stream joining later (new_stream holds it) reads the new rate, one joined
    // earlier is in this snapshot
    let streams = {
        let _outs = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
        out.dev.store(dev, Ordering::Release);
        out.rate.store(rate, Ordering::Release);
        out.streams.read(|v| v.to_vec())
    };
    for s in &streams {
        retarget_stream(s, rate);
    }
    drop(streams);
    if !out.fixed_frames {
        out.buffer_frames
            .store(out.planned_frames(), Ordering::Release);
    }
    let o = out.clone();
    let made = bounded(move || make_unit(&o));
    log!("output {dev}: rebuilt at {rate} Hz");
    match made {
        Some(Ok(unit)) => {
            let mut slot = out.unit.lock().unwrap_or_else(|e| e.into_inner());
            if out_stopping(out) {
                drop(slot);
                drop(unit);
            } else {
                *slot = Some(unit);
            }
            true
        }
        _ => false,
    }
}

/// The stream's conversion for a new device rate, built off the callback's lock.
fn retarget_stream(s: &Stream, rate: u32) {
    for _ in 0..4 {
        let req = s.mixer().device_rate_request(rate);
        let mut prep = RatePrep::build(&req);
        let done = s.mixer().apply_rate(&mut prep);
        drop(prep);
        if done {
            return;
        }
    }
    log!("a stream kept changing its rate: left at its old device rate");
}

/// Mixes every playing stream of `out` into `buf` (`frames` device frames) at host time `now`.
/// Real-time safe: no lock waited for, no allocation, no log. A stream whose lock an application
/// thread holds right now is skipped for this pass (it plays silence; its data waits).
fn mix_pass(out: &Output, buf: &mut [f32], frames: usize, now: u64) {
    buf[..frames * out.channels].fill(0.0);
    out.streams.read(|streams| {
        for s in streams {
            // before the mixer moves the position and after `last_mix`: position() takes a pair
            // only from outside this
            s.pass_seq.fetch_add(1, Ordering::AcqRel);
            let playing = match s.st.try_lock() {
                Some(mut st) => {
                    st.mix(buf, frames);
                    st.is_playing()
                }
                None => false,
            };
            if playing {
                s.last_mix.store(now, Ordering::Release);
            }
            s.pass_seq.fetch_add(1, Ordering::Release);
            if s.wants_ticks.load(Ordering::Acquire) {
                s.ticks.signal();
            }
        }
    });
    out.last_frames.store(frames as u32, Ordering::Relaxed);
    // the clock now (a commpage read, no syscall): `now` is CoreAudio's timestamp, the buffer's
    // presentation time, which lies ahead by the device's latency and would make the timer late
    out.last_pass.store(host_now(), Ordering::Relaxed);
    out.total_frames.fetch_add(frames as u64, Ordering::Release);
}

unsafe extern "C" fn render_cb(
    refcon: *mut c_void,
    _flags: *mut u32,
    ts: *const AudioTimeStamp,
    _bus: u32,
    frames: u32,
    abl: *mut AudioBufferList,
) -> OsStatus {
    // SAFETY: refcon is the Output the unit holds alive; the buffer list is CoreAudio's, one
    // interleaved f32 buffer of `frames` x channels (the format set on the unit)
    unsafe {
        let out = &*(refcon as *const Output);
        let b = &(*abl).buffers[0];
        let n = (b.size as usize / 4).min(frames as usize * out.channels);
        let buf = std::slice::from_raw_parts_mut(b.data as *mut f32, n);
        let now = if ts.is_null() || (*ts).host_time == 0 {
            host_now()
        } else {
            (*ts).host_time
        };
        mix_pass(out, buf, n / out.channels, now);
    }
    0
}

/// The HAL output unit's constructor binds the default output device, so the TCC rule (a
/// default device with input streams means a microphone prompt) is checked right before it, with
/// nothing between: tearing the old unit down or waiting for this thread can take seconds, and the
/// default may have changed since the caller looked.
fn checked_instance(
    dev: AudioObjectId,
    allowed: impl FnOnce(AudioObjectId) -> bool,
    new: impl FnOnce() -> Option<AudioUnit>,
) -> Result<AudioUnit, Hresult> {
    if !allowed(dev) {
        log!("output {dev}: refused at unit setup (it or the default output has input)");
        return Err(AUDCLNT_E_DEVICE_INVALIDATED);
    }
    new().ok_or(AUDCLNT_E_DEVICE_INVALIDATED)
}

fn make_unit(out: &Arc<Output>) -> Result<Unit, Hresult> {
    let dev = out.dev();
    let rate = out.rate();
    // SAFETY: CoreAudio calls with live arguments; on failure the unit is disposed of
    unsafe {
        let desc = ComponentDesc {
            kind: kAudioUnitType_Output,
            sub_type: kAudioUnitSubType_HALOutput,
            manufacturer: kAudioUnitManufacturer_Apple,
            flags: 0,
            flags_mask: 0,
        };
        let comp = AudioComponentFindNext(std::ptr::null_mut(), &desc);
        if comp.is_null() {
            return Err(AUDCLNT_E_DEVICE_INVALIDATED);
        }
        let unit = checked_instance(dev, device_ok, || {
            let mut unit: AudioUnit = std::ptr::null_mut();
            (AudioComponentInstanceNew(comp, &mut unit) == 0 && !unit.is_null()).then_some(unit)
        })?;
        let mut u = Unit {
            unit,
            dev,
            listening: false,
            listening_alive: false,
            listening_rate: false,
            _out: out.clone(),
        };
        let set = |id: u32, scope: u32, el: u32, p: *const c_void, sz: usize| {
            AudioUnitSetProperty(unit, id, scope, el, p, sz as u32)
        };
        if set(
            kAudioOutputUnitProperty_CurrentDevice,
            kAudioUnitScope_Global,
            0,
            &dev as *const u32 as _,
            4,
        ) != 0
        {
            return Err(AUDCLNT_E_DEVICE_INVALIDATED);
        }
        let asbd = Asbd {
            sample_rate: rate as f64,
            format_id: kAudioFormatLinearPCM,
            format_flags: kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked,
            bytes_per_packet: 4 * out.channels as u32,
            frames_per_packet: 1,
            bytes_per_frame: 4 * out.channels as u32,
            channels_per_frame: out.channels as u32,
            bits_per_channel: 32,
            reserved: 0,
        };
        if set(
            kAudioUnitProperty_StreamFormat,
            kAudioUnitScope_Input,
            0,
            &asbd as *const Asbd as _,
            size_of::<Asbd>(),
        ) != 0
        {
            return Err(AUDCLNT_E_UNSUPPORTED_FORMAT);
        }
        let cb = RenderCallback {
            proc_: render_cb,
            refcon: Arc::as_ptr(out) as *mut c_void,
        };
        if set(
            kAudioUnitProperty_SetRenderCallback,
            kAudioUnitScope_Input,
            0,
            &cb as *const _ as _,
            size_of::<RenderCallback>(),
        ) != 0
        {
            return Err(E_FAIL);
        }
        if out.fixed_frames || out.lowlat {
            let frames = out.buffer_frames.load(Ordering::Acquire);
            // the device's I/O buffer (shared by its clients: CoreAudio uses the smallest asked for)
            let _set = BUFFER_SET.lock().unwrap_or_else(|e| e.into_inner());
            if !out_stopping(out) {
                let refused = set(
                    kBufferFrameSize,
                    kAudioUnitScope_Global,
                    0,
                    &frames as *const u32 as _,
                    4,
                ) != 0;
                if !refused {
                    out.refusal.accepted(frames);
                } else if out.lowlat {
                    out.buffer_refused(dev);
                    log!("output {dev}: I/O buffer {frames} frames refused");
                }
            }
        }
        let maxf: u32 = 4096;
        set(
            kAudioUnitProperty_MaximumFramesPerSlice,
            kAudioUnitScope_Global,
            0,
            &maxf as *const u32 as _,
            4,
        );
        if AudioUnitInitialize(unit) != 0 {
            return Err(AUDCLNT_E_DEVICE_INVALIDATED);
        }
        if AudioOutputUnitStart(unit) != 0 {
            return Err(AUDCLNT_E_DEVICE_INVALIDATED);
        }
        if out.lowlat {
            // device removal and rate changes reach the reconfigure thread
            let me = out.me as *const Mutex<Weak<Output>> as *mut c_void;
            // each on its own: losing one must not cost the other, and Drop removes what is on
            u.listening_alive =
                AudioObjectAddPropertyListener(dev, &ALIVE_ADDR, alive_low_cb, me) == 0;
            u.listening_rate = AudioObjectAddPropertyListener(dev, &RATE_ADDR, rate_cb, me) == 0;
            if !u.listening_alive || !u.listening_rate {
                log!("output {dev}: a device listener was refused");
            }
        } else {
            // device removal: the output is marked dead (Unit's Drop removes the listener)
            u.listening = AudioObjectAddPropertyListener(
                dev,
                &ALIVE_ADDR,
                alive_cb,
                out.dead as *const AtomicBool as *mut c_void,
            ) == 0;
        }
        Ok(u)
    }
}

fn start_null_sink(out: &Arc<Output>) {
    let o = out.clone();
    let stop = out.sink_stop.clone();
    let _ = std::thread::Builder::new()
        .name("vmmate-audio-null".into())
        .spawn(move || {
            let frames = o.buffer_frames.load(Ordering::Acquire) as usize;
            let mut buf = vec![0f32; frames * o.channels];
            let period_ns = frames as u64 * 1_000_000_000 / o.rate() as u64;
            let t0 = host_now();
            let mut n = 0u64;
            while !stop.load(Ordering::Acquire) {
                n += 1;
                // sleep until the n-th period from the start (no drift)
                let due_ns = n * period_ns;
                let el = host_to_ns(host_now() - t0);
                if due_ns > el {
                    std::thread::sleep(Duration::from_nanos(due_ns - el));
                }
                mix_pass(&o, &mut buf, frames, host_now());
            }
        });
}

/// The output's HAL unit, made and started off the caller's thread (WX-7c): the first stream's
/// Initialize returned only after AudioOutputUnitStart (77-91 ms against Wine's 10-30 ms, which
/// starts its unit at IAudioClient::Start); now the stream joins the output at once and the device
/// starts behind it (the first mixing pass then wakes event streams, as on any start). Setup keeps
/// its bound (`bounded`: a hung CoreAudio job counts as late and no new output is made while it
/// is); a failure or a hang marks the output dead (its streams answer
/// AUDCLNT_E_DEVICE_INVALIDATED). An output released while its unit is being made gets the unit
/// stopped as soon as it exists (decided under the unit slot's lock, which release_output_locked
/// and shutdown take after setting `sink_stop`).
fn start_unit(out: &Arc<Output>) {
    let o = out.clone();
    let job = move || {
        let o2 = o.clone();
        match bounded(move || make_unit(&o2)) {
            Some(Ok(unit)) => {
                let mut slot = o.unit.lock().unwrap_or_else(|e| e.into_inner());
                if out_stopping(&o) {
                    drop(slot);
                    drop(unit);
                } else {
                    *slot = Some(unit);
                    drop(slot);
                    // streams joined and the device may have moved while the unit was made
                    o.starting.store(false, Ordering::Release);
                    if o.lowlat {
                        kick_reconf(&o);
                    }
                }
            }
            r => {
                log!(
                    "output {}: unit setup failed ({})",
                    o.dev(),
                    if r.is_none() { "late" } else { "error" }
                );
                o.dead.store(true, Ordering::Release);
            }
        }
    };
    if !spawn_low(out.lowlat, "vmmate-audio-start", job) {
        log!("output {}: unit setup thread not started", out.dev());
        out.dead.store(true, Ordering::Release);
    }
}

/// A helper thread: tracked for PROCESS_DETACH with the switch on, as it always was without it.
fn spawn_low(lowlat: bool, name: &str, f: impl FnOnce() + Send + 'static) -> bool {
    if lowlat {
        track(name, f)
    } else {
        std::thread::Builder::new()
            .name(name.into())
            .spawn(f)
            .is_ok()
    }
}

/// The output for `dev`, made (unit started) on first use. The caller holds OUTPUTS (`outs`) until
/// its stream is in the output's list: release_output decides under the same lock, so an output
/// a new stream joins is never torn down under it.
fn output_for(outs: &mut Vec<Arc<Output>>, dev: AudioObjectId) -> Result<Arc<Output>, Hresult> {
    if DETACHED.load(Ordering::Acquire) {
        return Err(AUDCLNT_E_DEVICE_INVALIDATED);
    }
    // the TCC rule is checked on every join, not only when a unit is made: the default output
    // (which the unit constructor binds first) may have changed since
    if !device_ok(dev) {
        log!("device {dev} refused (unknown, or it or the default output has input)");
        return Err(AUDCLNT_E_DEVICE_INVALIDATED);
    }
    if let Some(o) = outs.iter().find(|o| o.dev() == dev && !o.is_dead()) {
        return Ok(o.clone());
    }
    if LATE.load(Ordering::Acquire) > 0 {
        log!("CoreAudio has a late job: no new output");
        return Err(AUDCLNT_E_DEVICE_INVALIDATED);
    }
    let (rate, channels, latency_frames) = if null_sink() {
        (48000u32, 2usize, 0u32)
    } else {
        // property reads stay on the calling thread (they answered while units hung)
        let rate = nominal_rate(dev).ok_or(AUDCLNT_E_DEVICE_INVALIDATED)? as u32;
        let ch = output_channels(dev).ok_or(AUDCLNT_E_DEVICE_INVALIDATED)? as usize;
        (
            rate.max(8000),
            ch.clamp(1, format::MAX_CHANNELS as usize),
            output_latency_frames(dev),
        )
    };
    // The device's I/O buffer is kept as it is unless VMMATE_AUDIO_FRAMES asks (changing it makes
    // CoreAudio reconfigure the device: ~100 ms more for the first Initialize, measured).
    let asked: Option<u32> = std::env::var("VMMATE_AUDIO_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok());
    let low = lowlat();
    let native_frames = asked
        .or_else(|| {
            if null_sink() {
                None
            } else if low {
                first_native(dev, || buffer_frame_size(dev))
            } else {
                buffer_frame_size(dev)
            }
        })
        .unwrap_or(rate / 100)
        .clamp(MIN_FRAMES, 4096);
    let range = if low && !null_sink() {
        buffer_frame_range(dev).unwrap_or((native_frames, native_frames))
    } else {
        (MIN_FRAMES, 4096)
    };
    let buffer_frames = if low && asked.is_none() {
        plan_frames(rate, native_frames, range, [], lowlat_auto())
    } else {
        native_frames
    };
    let me: &'static Mutex<Weak<Output>> = if low {
        Box::leak(Box::new(Mutex::new(Weak::new())))
    } else {
        &NO_ME
    };
    let out = Arc::new(Output {
        dev: AtomicU32::new(dev),
        rate: AtomicU32::new(rate),
        channels,
        mask: format::default_mask(channels as u32),
        latency_frames: AtomicU32::new(latency_frames),
        buffer_frames: AtomicU32::new(buffer_frames),
        native_frames: AtomicU32::new(native_frames),
        range_min: AtomicU32::new(range.0),
        range_max: AtomicU32::new(range.1),
        refusal: RefusalFloor::new(),
        fixed_frames: asked.is_some(),
        lowlat: low,
        was_default: low && !null_sink() && dev == default_output_device(),
        gone: AtomicBool::new(false),
        reconf_pending: AtomicBool::new(false),
        reconf_running: AtomicBool::new(false),
        total_frames: AtomicU64::new(0),
        last_frames: AtomicU32::new(0),
        last_pass: AtomicU64::new(0),
        me,
        starting: AtomicBool::new(low && !null_sink()),
        streams: StreamList::new(),
        unit: Mutex::new(None),
        sink_stop: Arc::new(AtomicBool::new(false)),
        dead: Box::leak(Box::new(AtomicBool::new(false))),
    });
    if low {
        *me.lock().unwrap_or_else(|e| e.into_inner()) = Arc::downgrade(&out);
    }
    if null_sink() {
        start_null_sink(&out);
    } else {
        start_unit(&out);
    }
    log!(
        "output {dev}: {rate} Hz, {channels} ch, {buffer_frames} frames, latency {latency_frames}"
    );
    outs.push(out.clone());
    Ok(out)
}

/// Drops the output when its last stream is gone: the unit is stopped and disposed of on a thread
/// of its own.
fn release_output(out: &Arc<Output>) {
    let mut outs = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    release_output_locked(&mut outs, out);
}

fn release_output_locked(outs: &mut Vec<Arc<Output>>, out: &Arc<Output>) {
    if out.streams.len() != 0 {
        return;
    }
    outs.retain(|o| !Arc::ptr_eq(o, out));
    out.sink_stop.store(true, Ordering::Release);
    if out.lowlat {
        // a late listener finds nothing, and the Output's allocation can go
        *out.me.lock().unwrap_or_else(|e| e.into_inner()) = Weak::new();
    }
    let unit = out.unit.lock().unwrap_or_else(|e| e.into_inner()).take();
    let restore = restores_buffer(out).then(|| out.dev());
    if unit.is_some() || restore.is_some() {
        spawn_low(out.lowlat, "vmmate-audio-close", move || {
            drop(unit);
            if let Some(dev) = restore {
                give_back_buffer(dev, false);
            }
        });
    }
}

/// Whether this output may have lowered its device's I/O buffer.
fn restores_buffer(out: &Output) -> bool {
    out.lowlat && !out.fixed_frames && !null_sink()
}

/// The last output on `dev` is gone: the device gets back the I/O buffer it had before this process
/// lowered it (the size is device-wide: other programs on it would keep cycling at 3-5 ms). Not if
/// a new output has joined the device since; it holds what it asked for. `detached`: OUTPUTS is
/// already empty for good.
fn give_back_buffer(dev: AudioObjectId, detached: bool) {
    let _set = BUFFER_SET.lock().unwrap_or_else(|e| e.into_inner());
    if !detached
        && OUTPUTS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|o| o.dev() == dev && !o.is_dead())
    {
        return;
    }
    let Some(native) = first_native(dev, || None) else {
        return;
    };
    // the TCC rule before anything touches a device, and only if it is still lowered
    if device_ok(dev)
        && buffer_frame_size(dev).is_some_and(|now| now != native)
        && !set_buffer_frame_size(dev, native)
    {
        log!("output {dev}: I/O buffer not given back ({native} frames)");
    }
}

/// PROCESS_DETACH: every unit stopped before the library and its data go (Wine's driver leaves
/// running units to process exit). Bounded like unit setup; no new output afterwards.
pub fn shutdown() {
    DETACHED.store(true, Ordering::Release);
    let outs = std::mem::take(&mut *OUTPUTS.lock().unwrap_or_else(|e| e.into_inner()));
    let mut units = Vec::new();
    let mut restore: Vec<AudioObjectId> = Vec::new();
    for o in &outs {
        o.dead.store(true, Ordering::Release);
        o.sink_stop.store(true, Ordering::Release);
        if let Some(u) = o.unit.lock().unwrap_or_else(|e| e.into_inner()).take() {
            units.push(u);
        }
        if restores_buffer(o) {
            restore.push(o.dev());
        }
    }
    let work = !units.is_empty() || !restore.is_empty();
    let close = move || {
        drop(units);
        for dev in restore {
            give_back_buffer(dev, true);
        }
    };
    if work && bounded(close).is_none() {
        log!("shutdown: CoreAudio did not stop the units in time");
    }
    // A reconfigure, setup or close thread still running would make a unit in, or return into, an
    // unmapped library. They see the flags above at their next step; a hung CoreAudio call is why
    // this has a bound.
    let left = TRACKED.close(TEARDOWN_WAIT);
    if left.list_locked {
        log!("shutdown: the audio thread list stayed locked (a thread died holding it)");
    } else if left.running != 0 {
        log!("shutdown: {} audio threads still running", left.running);
    }
}

pub fn handle_of(s: Arc<Stream>) -> StreamHandle {
    Arc::into_raw(s) as u64 | 1
}

/// Our stream for a handle, or None (a handle of Wine's driver: forwarded).
pub fn stream_of(h: StreamHandle) -> Option<&'static Stream> {
    if h & 1 == 0 || h < 0x10000 {
        return None;
    }
    // SAFETY: tagged handles are only made by handle_of and live until release_stream
    let s = unsafe { &*((h & !1) as *const Stream) };
    (s.magic == MAGIC).then_some(s)
}

pub fn is_ours(h: StreamHandle) -> bool {
    h & 1 == 1
}

fn dev_of(device: *const u8) -> AudioObjectId {
    if device.is_null() {
        return kAudioObjectUnknown;
    }
    // SAFETY: mmdevapi passes the endpoint's NUL-terminated UID
    device_from_uid(unsafe { CStr::from_ptr(device as *const std::ffi::c_char) })
}

fn device_ok(dev: AudioObjectId) -> bool {
    null_sink() || output_unit_allowed(dev)
}

// ---- the driver calls (render flow; mmdevapi's parameters) ----

pub struct CreateArgs {
    pub device: *const u8,
    pub share: u32,
    pub flags: u32,
    pub duration: i64,
    pub period: i64,
    pub fmt: *const WaveFormatEx,
    pub wow64: bool,
}

/// A stream on `dev`'s output, in that output's mixing list. OUTPUTS is held from the output's
/// lookup to the stream's insertion (the ring's allocation included), so a concurrent release of
/// the output's last stream either finishes first (a new output is made) or sees this stream.
fn new_stream(
    dev: AudioObjectId,
    fmt: format::Format,
    a: &CreateArgs,
) -> Result<Arc<Stream>, Hresult> {
    let mem = NtMem {
        zero_bits: if a.wow64 { 0x7fff_ffff } else { 0 },
    };
    let mut outs = OUTPUTS.lock().unwrap_or_else(|e| e.into_inner());
    let out = output_for(&mut outs, dev)?;
    let device = if out.lowlat {
        let rate = out.rate().max(1) as i64;
        let period = muldiv(a.period, rate, 10_000_000).clamp(0, u32::MAX as i64) as u32;
        muldiv(out.frames_for_new_stream(period) as i64, 10_000_000, rate)
    } else {
        0
    };
    let st = match State::new(
        fmt,
        a.share,
        a.flags,
        ring_duration(out.lowlat, a.share, a.duration, a.period, device),
        a.period,
        out.channels,
        out.mask,
        out.rate(),
        &mem,
    ) {
        Ok(s) => s,
        Err(hr) => {
            release_output_locked(&mut outs, &out);
            return Err(hr);
        }
    };
    let s = Arc::new(Stream {
        magic: MAGIC,
        core: st.core.clone(),
        st: UnfairLock::new(st),
        lowlat: out.lowlat,
        ticks: Semaphore::new(),
        wants_ticks: AtomicBool::new(false),
        quit: AtomicBool::new(false),
        last_mix: AtomicU64::new(0),
        pass_seq: AtomicU32::new(0),
        mem,
        out: out.clone(),
    });
    out.streams.add(s.clone());
    drop(outs);
    if out.lowlat && !out.fixed_frames {
        let want = out.planned_frames();
        if want != out.buffer_frames.load(Ordering::Acquire) {
            kick_reconf(&out);
        }
    }
    Ok(s)
}

pub fn create_stream(a: &CreateArgs) -> Result<(StreamHandle, u32), Hresult> {
    // SAFETY: mmdevapi passes a validated format
    let fmt = unsafe { format::parse(a.fmt) }?;
    let dev = if null_sink() { 1 } else { dev_of(a.device) };
    let s = new_stream(dev, fmt, a)?;
    let out = &s.out;
    // one guard at a time: os_unfair_lock aborts on a recursive lock
    let (bufsize, period) = (s.core.bufsize_frames, s.core.period_frames);
    log!(
        "create_stream: {:?} {} ch {} Hz, buffer {bufsize} frames, period {period} frames -> device {} Hz {} ch",
        fmt.sample,
        fmt.channels,
        fmt.rate,
        out.rate(),
        out.channels
    );
    Ok((handle_of(s), fmt.channels))
}

pub fn release_stream(h: StreamHandle, timer_thread: usize) -> Hresult {
    let Some(s) = stream_of(h) else {
        return E_INVALIDARG;
    };
    s.quit.store(true, Ordering::Release);
    s.ticks.signal();
    if timer_thread != 0
        && let Some(nt) = ntdll()
    {
        // SAFETY: the timer thread's handle, ours to wait on and close (mmdevapi's contract)
        unsafe {
            (nt.wait)(timer_thread, 0, std::ptr::null());
            (nt.close)(timer_thread);
        }
    }
    let out = s.out.clone();
    // after this no mixing pass sees the stream (update waits for a pass in progress)
    out.streams.remove(s);
    // SAFETY: the ring came from s.mem; nothing mixes it any more
    unsafe { s.core.free(&s.mem) };
    let lowlat = s.lowlat;
    // SAFETY: the reference handle_of leaked
    drop(unsafe { Arc::from_raw(s as *const Stream) });
    release_output(&out);
    // the stream that asked for the smallest buffer may be the one that left
    if lowlat && !out.fixed_frames && out.streams.len() != 0 {
        let want = out.planned_frames();
        if want != out.buffer_frames.load(Ordering::Acquire) {
            kick_reconf(&out);
        }
    }
    S_OK
}

/// mmdevapi's per-stream timer thread: sets the stream's event once per mixing pass (Windows
/// signals once per engine period, also while stopped), or every 2 periods if no pass comes;
/// without an event it only waits for the release.
pub fn timer_loop(h: StreamHandle) {
    let Some(s) = stream_of(h) else { return };
    // 1 ms .. 2 s: an application's period is any i64; the waits below double it
    let period_ns = s.core.period.clamp(10_000, 20_000_000) * 100;
    if s.lowlat {
        timer_loop_published(s, period_ns as u64);
        return;
    }
    while !s.quit.load(Ordering::Acquire) {
        let ev = s.core.event();
        s.wants_ticks.store(ev != 0, Ordering::Release);
        if ev == 0 {
            s.ticks.wait_ns(period_ns.max(50_000_000));
            continue;
        }
        s.ticks.wait_ns(2 * period_ns);
        if s.quit.load(Ordering::Acquire) {
            break;
        }
        if let Some(nt) = ntdll() {
            // SAFETY: the application's event handle; this is a Wine thread
            unsafe { (nt.set_event)(ev, std::ptr::null_mut()) };
        }
    }
}

/// The timer thread with the switch on: the callback signals nothing, so this thread sleeps to the
/// end of the next pass and reads what the passes published ([`tick`]).
fn timer_loop_published(s: &Stream, period_ns: u64) {
    set_interactive_qos();
    let out = &s.out;
    let period_ticks = ns_to_host(period_ns);
    let slack_ticks = ns_to_host(TICK_SLACK_NS);
    let max_sleep_ticks = ns_to_host(TICK_MAX_SLEEP_NS);
    let mut seen_frames = out.total_frames.load(Ordering::Acquire);
    let mut last_fire = host_now();
    while !s.quit.load(Ordering::Acquire) {
        let ev = s.core.event();
        if ev == 0 {
            // set_event and release_stream signal this
            s.ticks.wait_ns((period_ns as i64).max(50_000_000));
            last_fire = host_now();
            continue;
        }
        let total_frames = out.total_frames.load(Ordering::Acquire);
        let last_frames = out.last_frames.load(Ordering::Relaxed);
        let rate = out.rate().max(1) as i64;
        let (fire, next) = tick(&TickIn {
            now: host_now(),
            total_frames,
            seen_frames,
            last_pass: out.last_pass.load(Ordering::Relaxed),
            last_frames,
            pass_ticks: ns_to_host(muldiv(last_frames as i64, 1_000_000_000, rate) as u64),
            last_fire,
            period_frames: muldiv(s.core.period, rate, 10_000_000).clamp(1, u32::MAX as i64) as u32,
            period_ticks,
            slack_ticks,
            max_sleep_ticks,
            playing: s.core.is_playing(),
        });
        if fire {
            seen_frames = total_frames;
            last_fire = host_now();
            if let Some(nt) = ntdll() {
                // SAFETY: the application's event handle; this is a Wine thread
                unsafe { (nt.set_event)(ev, std::ptr::null_mut()) };
            }
        }
        wait_until(next);
    }
}

/// GetBuffer. The stream's lock is held only for the bookkeeping: the wrap-around buffer is
/// allocated (NtAllocateVirtualMemory) and freed, and the span filled with silence, with the lock
/// dropped, so the mixer never finds it held across slow work.
pub fn get_render_buffer(h: StreamHandle, frames: u32) -> Result<*mut u8, Hresult> {
    let s = stream_of(h).ok_or(E_INVALIDARG)?;
    if s.out.is_dead() {
        return Err(AUDCLNT_E_DEVICE_INVALIDATED);
    }
    get_buffer_unlocked(s, &s.mem, frames)
}

fn get_buffer_unlocked(s: &Stream, mem: &dyn GuestMem, frames: u32) -> Result<*mut u8, Hresult> {
    let fmt = s.core.fmt;
    // a few rounds at most: each one leaves a wrap buffer at least `frames` long
    for _ in 0..4 {
        let got = {
            let _g = s.gate();
            s.core.try_get_buffer(frames)?
        };
        match got {
            Got::Ptr(p) => {
                if !p.is_null() {
                    // SAFETY: try_get_buffer's span of `frames` frames, which the mixer does not
                    // read (outside the held frames) and nobody else writes (getbuf_last is set)
                    unsafe { fill_silence(&fmt, p, frames) };
                }
                return Ok(p);
            }
            Got::NeedTmp(n) => {
                let p = mem.alloc(n as usize * fmt.block_align as usize);
                if p.is_null() {
                    return Err(E_OUTOFMEMORY);
                }
                let spare = {
                    let _g = s.gate();
                    s.core.install_tmp(p, n)
                };
                if !spare.is_null() {
                    // SAFETY: from `mem`; install_tmp gave it back (no longer the stream's)
                    unsafe { mem.free(spare) };
                }
            }
        }
    }
    Err(E_OUTOFMEMORY)
}

/// IAudioClockAdjustment::SetSampleRate: the resampler or its table built with no lock held,
/// swapped in under it, the replaced one dropped after.
pub fn set_sample_rate(h: StreamHandle, rate: f32) -> Hresult {
    let Some(s) = stream_of(h) else {
        return E_INVALIDARG;
    };
    for _ in 0..4 {
        let req = match s.mixer().rate_request(rate) {
            Ok(r) => r,
            Err(hr) => return hr,
        };
        let mut prep = RatePrep::build(&req);
        let done = s.mixer().apply_rate(&mut prep);
        drop(prep);
        if done {
            return S_OK;
        }
    }
    // the stream kept changing under us (concurrent SetSampleRate calls): do it in one step
    s.mixer().set_sample_rate(rate)
}

/// Whether the stream's device is gone (AUDCLNT_E_DEVICE_INVALIDATED for Start/GetCurrentPadding).
pub fn invalidated(h: StreamHandle) -> bool {
    stream_of(h).is_some_and(|s| s.out.is_dead())
}

pub fn with_stream<R>(h: StreamHandle, f: impl FnOnce(&Core) -> R) -> Option<R> {
    let s = stream_of(h)?;
    let _g = s.gate();
    Some(f(&s.core))
}

/// IAudioClient::Start. With the switch on, an empty event stream's event is set here: Windows asks
/// for the first buffer at once, while the timer thread would wait for the new unit's first pass
/// (some 20 ms after a unit start; Wine's mmdevapi:render render.c:925 wants it within 20 ms). A
/// stream the application filled before Start gets no early event: it would queue a second buffer
/// at once, and the timer's next event, on its own cadence, can come before a whole buffer played
/// (an exclusive event stream's ring holds two, mix.rs). This is the application's thread, so the
/// system call is fine.
pub fn start(h: StreamHandle) -> Option<Hresult> {
    let s = stream_of(h)?;
    let hr = {
        let _g = s.gate();
        s.core.start()
    };
    let ev = s.core.event();
    if hr == S_OK
        && s.lowlat
        && ev != 0
        && s.core.padding() == 0
        && let Some(nt) = ntdll()
    {
        // SAFETY: the application's event handle, on the calling Wine thread
        unsafe { (nt.set_event)(ev, std::ptr::null_mut()) };
    }
    Some(hr)
}

/// IAudioClient::Reset: the one stream-state call that needs the mixer's side.
pub fn reset(h: StreamHandle) -> Option<Hresult> {
    Some(stream_of(h)?.mixer().reset())
}

pub fn set_event(h: StreamHandle, ev: usize) -> Hresult {
    let Some(s) = stream_of(h) else {
        return E_INVALIDARG;
    };
    let hr = {
        let _g = s.gate();
        s.core.set_event(ev)
    };
    if hr == S_OK {
        s.ticks.signal();
    }
    hr
}

/// The position and the host time of the pass that produced it, outside any pass (`Stream::pass_seq`
/// is a seqlock). No pair after a few tries, with passes this close together or a preempted one: the
/// time is 0, so the caller reports the position with "now".
fn position_pair(s: &Stream) -> (u64, u64) {
    for _ in 0..8 {
        let seq = s.pass_seq.load(Ordering::Acquire);
        if seq & 1 == 0 {
            let last = s.last_mix.load(Ordering::Acquire);
            let pos = s.core.position();
            if s.pass_seq.load(Ordering::Acquire) == seq {
                return (pos, last);
            }
        }
        std::thread::yield_now();
    }
    (s.core.position(), 0)
}

/// (position, QPC time of that position in 100 ns). The position moves once per mixing pass;
/// its time is that pass's, so position and time stay a consistent pair (Wine reports "now").
pub fn position(h: StreamHandle) -> Option<(u64, u64)> {
    let s = stream_of(h)?;
    let (pos, playing, last) = {
        let _g = s.gate();
        let (pos, last) = position_pair(s);
        (pos, s.core.is_playing(), last)
    };
    let mut qpc = 0i64;
    let mut freq = 0i64;
    if let Some(nt) = ntdll() {
        // SAFETY: two out values
        unsafe { (nt.qpc)(&mut qpc, &mut freq) };
    }
    let now100 = if freq > 0 {
        (qpc as i128 * 10_000_000 / freq as i128) as u64
    } else {
        0
    };
    let t = if playing && last != 0 {
        let hn = host_now();
        let age = if hn > last {
            host_to_ns(hn - last) / 100
        } else {
            0
        };
        if age < 10_000_000 {
            now100.saturating_sub(age)
        } else {
            now100
        }
    } else {
        now100
    };
    Some((pos, t))
}

pub fn latency(h: StreamHandle) -> Option<i64> {
    let s = stream_of(h)?;
    let out = &s.out;
    // what the device runs at now; the planned size until the first pass
    let buffer = if s.lowlat {
        out.device_frames()
    } else {
        out.buffer_frames.load(Ordering::Acquire)
    };
    let frames = (out.latency_frames.load(Ordering::Acquire) + buffer) as i64;
    Some(muldiv(frames, 10_000_000, out.rate() as i64).saturating_add(s.core.period))
}

/// The shortest period for `device` with the switch on (GetDevicePeriod's minimum), or None to keep
/// Wine's answer.
///
/// # Safety
/// `device` is null or a NUL-terminated UID.
pub unsafe fn min_period(device: *const u8) -> Option<i64> {
    if !lowlat() {
        return None;
    }
    let floor = std::env::var("VMMATE_AUDIO_MIN_PERIOD")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .map_or(MIN_PERIOD, |v| v.clamp(10_000, DEF_PERIOD));
    if null_sink() {
        return Some(floor);
    }
    let dev = dev_of(device);
    // the TCC rule, as everywhere else this library looks at a device
    if !device_ok(dev) {
        return None;
    }
    let rate = nominal_rate(dev)? as u32;
    let (range_min, _) = buffer_frame_range(dev)?;
    Some(min_period_hns(floor, rate, range_min))
}

/// # Safety
/// `device` is null or a NUL-terminated UID; `fmt` a readable format.
pub unsafe fn is_format_supported(device: *const u8, fmt: *const WaveFormatEx) -> Hresult {
    let dev = if null_sink() { 1 } else { dev_of(device) };
    if !device_ok(dev) {
        return AUDCLNT_E_DEVICE_INVALIDATED;
    }
    // SAFETY: mmdevapi passes a validated format
    match unsafe { format::parse(fmt) } {
        Ok(_) => S_OK,
        Err(_) => AUDCLNT_E_UNSUPPORTED_FORMAT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn lowlat_is_on_unless_exactly_0() {
        assert!(lowlat_switch(None), "on since the all-on build");
        assert!(lowlat_switch(Some("1")));
        assert!(!lowlat_switch(Some("0")), "the kill switch");
    }

    fn args() -> CreateArgs {
        CreateArgs {
            device: std::ptr::null(),
            share: AUDCLNT_SHAREMODE_SHARED,
            flags: 0,
            duration: 200_000,
            period: 100_000,
            fmt: std::ptr::null(),
            wow64: false,
        }
    }

    fn fmt(rate: u32) -> format::Format {
        format::Format {
            sample: format::Sample::I16,
            channels: 2,
            rate,
            block_align: 4,
            mask: 0,
        }
    }

    fn test_output() -> Arc<Output> {
        Arc::new(Output {
            dev: AtomicU32::new(0),
            rate: AtomicU32::new(48000),
            channels: 2,
            mask: 3,
            latency_frames: AtomicU32::new(0),
            buffer_frames: AtomicU32::new(480),
            native_frames: AtomicU32::new(480),
            range_min: AtomicU32::new(MIN_FRAMES),
            range_max: AtomicU32::new(4096),
            refusal: RefusalFloor::new(),
            fixed_frames: false,
            lowlat: false,
            was_default: false,
            gone: AtomicBool::new(false),
            reconf_pending: AtomicBool::new(false),
            reconf_running: AtomicBool::new(false),
            total_frames: AtomicU64::new(0),
            last_frames: AtomicU32::new(0),
            last_pass: AtomicU64::new(0),
            me: &NO_ME,
            starting: AtomicBool::new(false),
            streams: StreamList::new(),
            unit: Mutex::new(None),
            sink_stop: Arc::new(AtomicBool::new(true)),
            dead: Box::leak(Box::new(AtomicBool::new(false))),
        })
    }

    fn test_stream(out: &Arc<Output>, st: State) -> Arc<Stream> {
        stream_with(out, st, false)
    }

    fn stream_with(out: &Arc<Output>, st: State, lowlat: bool) -> Arc<Stream> {
        Arc::new(Stream {
            magic: MAGIC,
            core: st.core.clone(),
            st: UnfairLock::new(st),
            lowlat,
            ticks: Semaphore::new(),
            wants_ticks: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            last_mix: AtomicU64::new(0),
            pass_seq: AtomicU32::new(0),
            mem: NtMem { zero_bits: 0 },
            out: out.clone(),
        })
    }

    /// Streams made and released from many threads at once (the null sink mixing meanwhile):
    /// a new stream always joins a live output (the release of the output's last stream by
    /// another thread never tears down the one it joined), and nothing is left at the end.
    #[test]
    fn concurrent_create_release_keeps_outputs_alive() {
        const DEV: AudioObjectId = 0x5eed;
        let joined_dead = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = (0..8)
            .map(|t| {
                let joined_dead = joined_dead.clone();
                std::thread::spawn(move || {
                    for i in 0..300 {
                        let s = new_stream(DEV, fmt(44100), &args()).unwrap();
                        let live = OUTPUTS
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|o| Arc::ptr_eq(o, &s.out))
                            && !s.out.sink_stop.load(Ordering::Acquire);
                        if !live {
                            joined_dead.fetch_add(1, Ordering::Relaxed);
                        }
                        let h = handle_of(s);
                        if (t + i) % 3 == 0 {
                            let p = get_render_buffer(h, 441).unwrap();
                            assert!(!p.is_null());
                            with_stream(h, |st| {
                                assert_eq!(st.release_buffer(441, 0), S_OK);
                                st.start()
                            });
                            assert_eq!(set_sample_rate(h, 48000.0), AUDCLNT_E_UNSUPPORTED_FORMAT);
                        }
                        if i % 7 == 0 {
                            std::thread::yield_now();
                        }
                        assert_eq!(release_stream(h, 0), S_OK);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(joined_dead.load(Ordering::Relaxed), 0);
        assert!(!OUTPUTS.lock().unwrap().iter().any(|o| o.dev() == DEV));
    }

    /// The mixer never waits for a stream's lock: a stream an application thread holds plays
    /// silence for that pass, the others play.
    #[test]
    fn mix_pass_skips_a_held_stream() {
        let out = test_output();
        let mem = NtMem { zero_bits: 0 };
        let mk = || {
            let st = State::new(fmt(48000), 0, 0, 1_000_000, 100_000, 2, 3, 48000, &mem).unwrap();
            let p = st.get_buffer(480, &mem).unwrap();
            // SAFETY: 480 frames of 4 bytes
            unsafe { std::ptr::write_bytes(p, 0x10, 480 * 4) };
            assert_eq!(st.release_buffer(480, 0), S_OK);
            assert_eq!(st.start(), S_OK);
            test_stream(&out, st)
        };
        let (s1, s2) = (mk(), mk());
        out.streams.add(s1.clone());
        out.streams.add(s2.clone());
        let mut buf = vec![0f32; 480 * 2];
        let held = s1.st.lock();
        mix_pass(&out, &mut buf, 480, 1);
        drop(held);
        let one = 0x1010 as f32 / 32768.0;
        assert!((buf[0] - one).abs() < 1e-6, "{}", buf[0]);
        assert_eq!(s1.st.lock().padding(), 480);
        assert_eq!(s2.st.lock().padding(), 0);
        mix_pass(&out, &mut buf, 480, 2);
        assert!((buf[0] - one).abs() < 1e-6);
        assert_eq!(s1.st.lock().padding(), 0);
        for s in [&s1, &s2] {
            out.streams.remove(Arc::as_ptr(s));
            // SAFETY: from NtMem (the heap in tests); no mixing any more
            unsafe { s.st.lock().free(&s.mem) };
        }
    }

    /// SetSampleRate and the wrap buffer in their lock-dropping steps.
    #[test]
    fn rate_change_and_wrap_buffer_in_steps() {
        let out = test_output();
        let mem = NtMem { zero_bits: 0 };
        let st = State::new(
            fmt(44100),
            0,
            AUDCLNT_STREAMFLAGS_RATEADJUST,
            1_000_000,
            100_000,
            2,
            3,
            48000,
            &mem,
        )
        .unwrap();
        let h = handle_of(test_stream(&out, st));
        for r in [48000.0, 22050.0, 96000.0, 44100.0, 47999.0] {
            assert_eq!(set_sample_rate(h, r), S_OK);
        }
        assert_eq!(set_sample_rate(h, -1.0), E_INVALIDARG);
        with_stream(h, |st| st.start());
        let mut buf = vec![0f32; 480 * 2];
        // ring of 4410 frames: 4000 in, 1000 mixed out, then 3000 across the ring's end
        let p = get_render_buffer(h, 4000).unwrap();
        assert!(!p.is_null());
        assert_eq!(with_stream(h, |st| st.release_buffer(4000, 0)), Some(S_OK));
        out.streams.add(
            stream_of(h)
                .map(|s| {
                    // SAFETY: the handle's reference, borrowed for one more owner
                    unsafe { Arc::increment_strong_count(s as *const Stream) };
                    // SAFETY: the count just added
                    unsafe { Arc::from_raw(s as *const Stream) }
                })
                .unwrap(),
        );
        mix_pass(&out, &mut buf, 480, 1);
        mix_pass(&out, &mut buf, 480, 2);
        let held = with_stream(h, |st| st.padding()).unwrap();
        assert!(held < 4000);
        let p = get_render_buffer(h, 4410 - held).unwrap();
        assert!(!p.is_null());
        assert_eq!(
            with_stream(h, |st| st.release_buffer(4410 - held, 0)),
            Some(S_OK)
        );
        assert_eq!(with_stream(h, |st| st.padding()), Some(4410));
        assert_eq!(release_stream(h, 0), S_OK);
    }

    #[test]
    fn plan_frames_targets_5_ms_and_what_streams_ask() {
        let wide = (14, 4096);
        // (rate, native, range, periods) -> frames
        for (rate, native, range, periods, want) in [
            (48000, 512, wide, vec![], 240),    // 5 ms, not the device's 10.7
            (44100, 512, wide, vec![], 220),    // no rate assumed
            (96000, 512, wide, vec![], 480),    // nor here
            (48000, 128, wide, vec![], 128),    // never above what the device had
            (48000, 512, wide, vec![480], 240), // a 10 ms stream changes nothing
            (48000, 512, wide, vec![480, 144], 144), // a 3 ms stream wins
            (48000, 512, wide, vec![0], 240),   // no period
            (48000, 512, wide, vec![8], 32),    // the floor
            (48000, 2048, (1024, 4096), vec![144], 1024), // the device's minimum (Bluetooth)
            (48000, 512, (512, 512), vec![], 512), // a device with one size
        ] {
            assert_eq!(
                plan_frames(rate, native, range, periods.clone(), false),
                want,
                "{rate} {native} {range:?} {periods:?}"
            );
        }
    }

    #[test]
    fn plan_auto_caps_only_for_short_periods() {
        let wide = (32, 4096);
        for (rate, native, periods, want) in [
            (48000, 512, vec![], 512),         // no stream: the device's own buffer
            (48000, 512, vec![480], 480),      // a 10 ms stream: its period, no 5 ms cap
            (48000, 512, vec![0], 512),        // no period
            (48000, 512, vec![479], 240),      // just under 10 ms: the 5 ms cap
            (48000, 512, vec![480, 144], 144), // a 3 ms stream wins
            (44100, 512, vec![441], 441),      // 10 ms at 44.1 kHz
        ] {
            assert_eq!(
                plan_frames(rate, native, wide, periods.clone(), true),
                want,
                "{rate} {native} {periods:?}"
            );
        }
    }

    #[test]
    fn min_period_follows_the_device() {
        assert_eq!(min_period_hns(30_000, 48000, 14), 30_000);
        // 1024 frames at 48 kHz last 21.3 ms, capped at the default period
        assert_eq!(min_period_hns(30_000, 48000, 1024), DEF_PERIOD);
        assert_eq!(min_period_hns(30_000, 48000, 240), 50_000);
        assert_eq!(min_period_hns(30_000, 0, 240), DEF_PERIOD);
    }

    #[test]
    fn only_a_bumped_shared_ring_shrinks() {
        let sh = AUDCLNT_SHAREMODE_SHARED;
        const MS5: i64 = 50_000;
        assert_eq!(ring_duration(true, sh, 300_000, DEF_PERIOD, MS5), 220_000);
        assert_eq!(ring_duration(false, sh, 300_000, DEF_PERIOD, MS5), 300_000);
        assert_eq!(
            ring_duration(true, sh, 5_000_000, DEF_PERIOD, MS5),
            5_000_000
        );
        assert_eq!(ring_duration(true, sh, 150_000, MS5, MS5), 150_000);
        assert_eq!(ring_duration(true, sh, 90_000, 30_000, 30_000), 90_000);
        assert_eq!(
            ring_duration(true, AUDCLNT_SHAREMODE_EXCLUSIVE, 300_000, DEF_PERIOD, MS5),
            300_000
        );
    }

    /// A device pulling more than the plan: the ring holds a period and two of its buffers.
    #[test]
    fn the_ring_follows_a_larger_device_buffer() {
        let sh = AUDCLNT_SHAREMODE_SHARED;
        const P5: i64 = 50_000;
        // 512 frames at 48 kHz, 10.7 ms: a bumped ring needs 31 ms, and stays at the 30 asked
        assert_eq!(
            ring_duration(true, sh, 300_000, DEF_PERIOD, 106_667),
            300_000
        );
        // 8.5 ms: still under what was asked, above the 22 ms
        assert_eq!(
            ring_duration(true, sh, 300_000, DEF_PERIOD, 85_000),
            270_000
        );
        // an IAudioClient3 stream grows past its 3 periods
        assert_eq!(ring_duration(true, sh, 150_000, P5, 106_667), 263_334);
        assert_eq!(ring_duration(true, sh, 150_000, P5, 426_667), 903_334);
        // off: nothing looks at the device
        assert_eq!(ring_duration(false, sh, 150_000, P5, 426_667), 150_000);
    }

    #[test]
    fn a_new_stream_is_sized_for_the_device_it_will_get() {
        let out = test_output();
        out.native_frames.store(512, Ordering::Release);
        out.buffer_frames.store(240, Ordering::Release);
        // no pass yet: the plan, with the new stream's period in it
        assert_eq!(out.frames_for_new_stream(0), 240);
        assert_eq!(out.frames_for_new_stream(144), 144);
        // passes at what was asked: still the plan
        out.last_frames.store(240, Ordering::Relaxed);
        assert_eq!(out.frames_for_new_stream(144), 144);
        // passes larger than asked: the device does not do it, and they are the truth
        out.last_frames.store(1024, Ordering::Relaxed);
        assert_eq!(out.frames_for_new_stream(144), 1024);
        assert_eq!(out.device_frames(), 1024);
        // a device that refused a size: its size is the floor of the plan from then on
        out.last_frames.store(0, Ordering::Relaxed);
        out.range_min.store(512, Ordering::Release);
        assert_eq!(out.planned_with(144), 512);
    }

    /// backlog 103 (host.rs:454): a refused size holds the plan at what the device kept only while
    /// the hold lasts; then the plan is back at its floor and the reconfigure thread asks again.
    #[test]
    fn a_refused_size_holds_the_plan_for_a_while() {
        let out = test_output();
        out.native_frames.store(512, Ordering::Release);
        assert_eq!(out.planned_frames(), 240);
        out.refusal.refused(512, now_ns());
        assert_eq!(out.planned_frames(), 512);
        assert_eq!(out.planned_with(144), 512);
        assert!(out.refusal.probe_at(now_ns()).is_some());
        // a release or PROCESS_DETACH ends the reconfigure thread's wait at once
        let started = std::time::Instant::now();
        wait_for_probe(&out);
        assert!(started.elapsed() < Duration::from_millis(50));
        assert!(!out.reconf_pending.load(Ordering::SeqCst));
        // the hold ends: the wait marks a run due, and the plan is back at 5 ms
        out.sink_stop.store(false, Ordering::Release);
        out.refusal.refused(
            512,
            now_ns().saturating_sub(crate::lifecycle::REFUSAL_HOLD_NS * 2 - 20_000_000),
        );
        let started = std::time::Instant::now();
        wait_for_probe(&out);
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(out.reconf_pending.load(Ordering::SeqCst));
        assert_eq!(out.planned_frames(), 240);
        // a size taken below the floor ends the refusal; a rebuilt unit forgets it
        out.refusal.accepted(240);
        assert_eq!(out.refusal.probe_at(now_ns()), None);
        out.refusal.refused(512, now_ns());
        out.refusal.reset();
        assert_eq!(out.planned_frames(), 240);
    }

    /// The TCC check is the last thing before the unit constructor, and a refusal never reaches it.
    #[test]
    fn the_tcc_rule_is_checked_right_before_the_unit_is_made() {
        let order = std::cell::RefCell::new(Vec::new());
        let unit = 0x1000 as AudioUnit;
        let r = checked_instance(
            7,
            |d| {
                order.borrow_mut().push(("allowed", d));
                true
            },
            || {
                order.borrow_mut().push(("new", 0));
                Some(unit)
            },
        );
        assert_eq!(r, Ok(unit));
        assert_eq!(*order.borrow(), [("allowed", 7), ("new", 0)]);
        order.borrow_mut().clear();
        let r = checked_instance(7, |_| false, || panic!("made after a refusal"));
        assert_eq!(r, Err(AUDCLNT_E_DEVICE_INVALIDATED));
        // the constructor failing is the same answer
        let r = checked_instance(7, |_| true, || None);
        assert_eq!(r, Err(AUDCLNT_E_DEVICE_INVALIDATED));
    }

    /// The first size seen stays the device's, whatever we lowered it to since.
    #[test]
    fn the_native_buffer_does_not_ratchet() {
        const DEV: AudioObjectId = 0xfeed_0001;
        assert_eq!(first_native(DEV, || None), None);
        assert_eq!(first_native(DEV, || Some(512)), Some(512));
        assert_eq!(first_native(DEV, || Some(240)), Some(512));
        assert_eq!(first_native(DEV, || panic!("not read again")), Some(512));
    }

    /// A pair is only taken outside a pass: mid-pass the position may be new and the time old, so
    /// the time is left out.
    #[test]
    fn position_takes_no_pair_inside_a_pass() {
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        let st = State::new(
            fmt(48000),
            AUDCLNT_SHAREMODE_SHARED,
            0,
            200_000,
            100_000,
            2,
            3,
            48000,
            &mem,
        )
        .unwrap();
        let s = stream_with(&out, st, true);
        s.last_mix.store(77, Ordering::Release);
        assert_eq!(position_pair(&s).1, 77);
        s.pass_seq.store(1, Ordering::Release);
        assert_eq!(position_pair(&s).1, 0);
        s.pass_seq.store(2, Ordering::Release);
        assert_eq!(position_pair(&s).1, 77);
        // a pass leaves the sequence even
        out.streams.add(s.clone());
        let mut buf = vec![0f32; 480];
        mix_pass(&out, &mut buf, 240, 88);
        assert_eq!(s.pass_seq.load(Ordering::Acquire), 4);
        out.streams.remove(Arc::as_ptr(&s));
        // SAFETY: the ring came from mem; nothing mixes it any more
        unsafe { s.core.free(&mem) };
    }

    fn tick_in() -> TickIn {
        TickIn {
            now: 1_000_000,
            total_frames: 0,
            seen_frames: 0,
            last_pass: 1_000_000,
            last_frames: 240,
            pass_ticks: 120_000, // 5 ms at 24 MHz
            last_fire: 1_000_000,
            period_frames: 480,
            period_ticks: 240_000, // 10 ms
            slack_ticks: 6_000,    // 250 us
            max_sleep_ticks: 480_000,
            playing: true,
        }
    }

    #[test]
    fn tick_fires_every_period_while_stopped() {
        let mut i = tick_in();
        i.now += 240_000;
        assert!(!tick(&i).0);
        i.playing = false;
        assert!(tick(&i).0);
    }

    #[test]
    fn tick_fires_per_stream_period() {
        let mut i = tick_in();
        // a 10 ms stream on a 5 ms device: not after one pass, after two
        i.total_frames = 240;
        assert!(!tick(&i).0);
        i.total_frames = 480;
        assert!(tick(&i).0);
        // a 3 ms stream on a 5 ms device: every pass
        let mut i = tick_in();
        i.period_frames = 144;
        i.period_ticks = 72_000;
        i.total_frames = 240;
        assert!(tick(&i).0);
    }

    #[test]
    fn tick_covers_a_stalled_device_without_spinning() {
        let mut i = tick_in();
        // just after a pass: sleep to the end of the next one plus the slack
        assert_eq!(tick(&i).1, 1_000_000 + 120_000 + 6_000);
        // the pass is late: look again soon
        i.now = 1_000_000 + 130_000;
        assert_eq!(tick(&i), (false, i.now + 6_000));
        // no pass for two: the slow pace, no polling at the slack
        i.now = 1_000_000 + 2 * 120_000 + 6_000;
        assert_eq!(tick(&i).1, i.now + i.period_ticks);
        // and the event still comes every two periods
        i.now = 1_000_000 + 2 * i.period_ticks;
        assert!(tick(&i).0);
        // before any pass at all
        let mut i = tick_in();
        i.last_pass = 0;
        assert_eq!(tick(&i), (false, i.now + i.period_ticks));
        // a period longer than the sleep cap never sleeps past the cap (release waits for this)
        let mut i = tick_in();
        i.last_pass = 0;
        i.period_ticks = 12_000_000;
        assert_eq!(tick(&i).1, i.now + i.max_sleep_ticks);
    }

    #[test]
    fn a_pass_publishes_for_the_timer_threads() {
        let out = test_output();
        let mut buf = vec![0f32; 480];
        mix_pass(&out, &mut buf, 240, 77);
        mix_pass(&out, &mut buf, 240, 88);
        assert_eq!(out.total_frames.load(Ordering::Acquire), 480);
        assert_eq!(out.last_frames.load(Ordering::Relaxed), 240);
        // the time of the pass, not the buffer's presentation time passed in
        let t = out.last_pass.load(Ordering::Relaxed);
        assert!(t > 88 && t <= host_now());
    }

    /// The real-time rule the tests can check directly: a pass allocates nothing, on every path
    /// through the mixer (rates both ways, channel maps, a volume change, an underrun).
    #[test]
    fn a_pass_allocates_nothing() {
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        let mk = |rate: u32, ch: u32, flags: u32| {
            let f = format::Format {
                sample: format::Sample::I16,
                channels: ch,
                rate,
                block_align: 2 * ch,
                mask: 0,
            };
            let st = State::new(f, 0, flags, 2_000_000, 100_000, 2, 3, 48000, &mem).unwrap();
            let n = st.bufsize_frames / 2;
            assert!(!st.get_buffer(n, &mem).unwrap().is_null());
            assert_eq!(st.release_buffer(n, 0), S_OK);
            assert_eq!(st.start(), S_OK);
            stream_with(&out, st, true)
        };
        let streams = [
            mk(48000, 2, 0),
            mk(44100, 2, 0),
            mk(8000, 1, 0),
            mk(192000, 2, 0),
            mk(48000, 6, 0),
        ];
        for s in &streams {
            out.streams.add(s.clone());
        }
        let mut buf = vec![0f32; 4096 * 2];
        // the counter counts
        let before = crate::test_alloc::count();
        drop(std::hint::black_box(vec![0u8; 16]));
        assert!(crate::test_alloc::count() > before);
        let before = crate::test_alloc::count();
        // short and long passes, more than the rings hold (the underrun path too)
        for (i, frames) in [240usize, 1, 4096, 32, 512, 4096, 4096]
            .into_iter()
            .enumerate()
        {
            for s in &streams {
                s.core.set_volumes(0.5 + i as f32 / 100.0, &[], &[]);
            }
            mix_pass(&out, &mut buf, frames, 1 + i as u64);
        }
        assert_eq!(crate::test_alloc::count() - before, 0);
        for s in &streams {
            out.streams.remove(Arc::as_ptr(s));
            // SAFETY: from NtMem; no mixing any more
            unsafe { s.core.free(&s.mem) };
        }
    }

    /// With the switch on the application's calls never meet the mixer's lock: all of them finish
    /// while it is held, which also means a pass never finds it held because of them.
    #[test]
    fn app_calls_do_not_touch_the_mixers_lock() {
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        let st = State::new(
            fmt(48000),
            0,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            1_000_000,
            100_000,
            2,
            3,
            48000,
            &mem,
        )
        .unwrap();
        let s = stream_with(&out, st, true);
        let h = handle_of(s.clone());
        let held = s.st.lock();
        assert_eq!(set_event(h, 0x1234), S_OK);
        assert!(!get_render_buffer(h, 480).unwrap().is_null());
        assert_eq!(with_stream(h, |c| c.release_buffer(480, 0)), Some(S_OK));
        assert_eq!(with_stream(h, |c| c.padding()), Some(480));
        assert_eq!(with_stream(h, |c| c.start()), Some(S_OK));
        assert_eq!(with_stream(h, |c| c.stop()), Some(S_OK));
        with_stream(h, |c| c.set_volumes(0.5, &[], &[]));
        assert!(position(h).is_some());
        assert!(latency(h).is_some());
        drop(held);
        assert_eq!(reset(h), Some(S_OK));
        assert_eq!(with_stream(h, |c| c.padding()), Some(0));
        assert_eq!(release_stream(h, 0), S_OK);
    }

    /// One application thread and one mixer on a small ring, every path of the ring at once (the
    /// wrap buffer included): nothing lost, repeated or reordered, with the switch on.
    #[test]
    fn spsc_ring_keeps_every_frame_in_order() {
        const FRAMES: u32 = 200_000;
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        let st = State::new(fmt(48000), 0, 0, 20_000, 10_000, 2, 3, 48000, &mem).unwrap();
        let s = stream_with(&out, st, true);
        let bufsize = s.core.bufsize_frames;
        assert_eq!(s.core.start(), S_OK);
        let h = handle_of(s.clone());
        let producer = {
            let s = s.clone();
            std::thread::spawn(move || {
                let mut next = 0u32;
                // sizes that keep moving the wrap point
                let mut want = 1;
                while next < FRAMES {
                    let room = bufsize - s.core.padding();
                    let n = room.min(want).min(FRAMES - next);
                    want = want % 37 + 1;
                    if n == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                    let p = get_render_buffer(h, n).unwrap() as *mut i16;
                    for i in 0..n {
                        let v = ((next + i) % 32_000) as i16;
                        // SAFETY: GetBuffer's span of n stereo i16 frames
                        unsafe {
                            *p.add(2 * i as usize) = v;
                            *p.add(2 * i as usize + 1) = v;
                        }
                    }
                    assert_eq!(s.core.release_buffer(n, 0), S_OK);
                    next += n;
                }
            })
        };
        let mut got = 0u32;
        let mut buf = vec![0f32; 2 * 64];
        let mut frames = 1usize;
        while got < FRAMES {
            frames = frames % 64 + 1;
            buf[..frames * 2].fill(0.0);
            let taken = s.st.lock().mix(&mut buf, frames);
            for f in buf[..taken * 2].as_chunks::<2>().0 {
                let want = (got % 32_000) as f32 / 32768.0;
                assert!(
                    (f[0] - want).abs() < 1e-5 && f[0] == f[1],
                    "frame {got}: {}",
                    f[0]
                );
                got += 1;
            }
        }
        producer.join().unwrap();
        assert_eq!(s.core.padding(), 0);
        assert_eq!(s.core.position(), FRAMES as u64 * 4);
        assert_eq!(release_stream(h, 0), S_OK);
    }

    /// A device rate change converts each stream to the new rate, with the input rate kept.
    #[test]
    fn retarget_moves_streams_to_the_device_rate() {
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        let st = State::new(fmt(48000), 0, 0, 1_000_000, 100_000, 2, 3, 48000, &mem).unwrap();
        let s = stream_with(&out, st, true);
        s.core.get_buffer(4000, &mem).unwrap();
        assert_eq!(s.core.release_buffer(4000, 0), S_OK);
        s.core.start();
        retarget_stream(&s, 44100);
        let mut buf = vec![0f32; 2 * 1000];
        // 1000 frames at 44.1 kHz take about 1088 frames of 48 kHz input
        let taken = s.st.lock().mix(&mut buf, 1000);
        assert!((taken as i64 - 1088).abs() < 20, "{taken}");
        assert_eq!(s.st.lock().dev_rate, 44100);
        // back at the input's rate no conversion stays
        retarget_stream(&s, 48000);
        let before = s.core.padding();
        let mut buf = vec![0f32; 2 * 100];
        assert_eq!(s.st.lock().mix(&mut buf, 100), 100);
        assert_eq!(s.core.padding(), before - 100);
        // SAFETY: from NtMem; no mixing any more
        unsafe { s.core.free(&s.mem) };
    }

    /// A rate change built before another one landed is refused, never installed over it.
    #[test]
    fn a_stale_rate_prep_is_refused() {
        let mem = NtMem { zero_bits: 0 };
        let mut st = State::new(
            fmt(44100),
            0,
            AUDCLNT_STREAMFLAGS_RATEADJUST,
            1_000_000,
            100_000,
            2,
            3,
            48000,
            &mem,
        )
        .unwrap();
        let old = st.device_rate_request(96000);
        assert_eq!(st.set_sample_rate(22050.0), S_OK);
        let mut prep = RatePrep::build(&old);
        assert!(!st.apply_rate(&mut prep));
        assert_eq!(st.dev_rate, 48000);
        // SAFETY: from NtMem
        unsafe { st.free(&mem) };
    }

    /// Releasing an output with the switch on empties the listeners' cell: a listener that fires
    /// late finds nothing, and the Output's allocation is not kept by the leaked cell.
    #[test]
    fn release_empties_the_listeners_cell() {
        let cell: &'static Mutex<Weak<Output>> = Box::leak(Box::new(Mutex::new(Weak::new())));
        let base = test_output();
        let out = Arc::new(Output {
            dev: AtomicU32::new(0),
            rate: AtomicU32::new(48000),
            channels: 2,
            mask: 3,
            latency_frames: AtomicU32::new(0),
            buffer_frames: AtomicU32::new(240),
            native_frames: AtomicU32::new(512),
            range_min: AtomicU32::new(MIN_FRAMES),
            range_max: AtomicU32::new(4096),
            refusal: RefusalFloor::new(),
            fixed_frames: false,
            lowlat: true,
            was_default: false,
            gone: AtomicBool::new(false),
            reconf_pending: AtomicBool::new(false),
            reconf_running: AtomicBool::new(false),
            total_frames: AtomicU64::new(0),
            last_frames: AtomicU32::new(0),
            last_pass: AtomicU64::new(0),
            me: cell,
            starting: AtomicBool::new(false),
            streams: StreamList::new(),
            unit: Mutex::new(None),
            sink_stop: base.sink_stop.clone(),
            dead: base.dead,
        });
        *cell.lock().unwrap() = Arc::downgrade(&out);
        assert!(cell.lock().unwrap().upgrade().is_some());
        let mut outs = vec![out.clone()];
        release_output_locked(&mut outs, &out);
        assert!(outs.is_empty());
        assert_eq!(cell.lock().unwrap().weak_count(), 0);
        assert!(cell.lock().unwrap().upgrade().is_none());
    }

    /// `lock_spin` waits for a holder without parking, and excludes.
    #[test]
    fn lock_spin_excludes() {
        let l = Arc::new(UnfairLock::new(0u64));
        let ts: Vec<_> = (0..4)
            .map(|_| {
                let l = l.clone();
                std::thread::spawn(move || {
                    for _ in 0..20_000 {
                        *l.lock_spin() += 1;
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(*l.lock_spin(), 80_000);
    }

    /// The published timer loop ends promptly on release, stream without an event or with one.
    #[test]
    fn published_timer_loop_ends_on_quit() {
        let mem = NtMem { zero_bits: 0 };
        let out = test_output();
        for ev in [0usize, 0x1234] {
            let st = State::new(
                fmt(48000),
                0,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                1_000_000,
                100_000,
                2,
                3,
                48000,
                &mem,
            )
            .unwrap();
            let s = stream_with(&out, st, true);
            if ev != 0 {
                assert_eq!(s.core.set_event(ev), S_OK);
            }
            let t = {
                let s = s.clone();
                std::thread::spawn(move || timer_loop_published(&s, 10_000_000))
            };
            std::thread::sleep(Duration::from_millis(5));
            let t0 = std::time::Instant::now();
            s.quit.store(true, Ordering::Release);
            s.ticks.signal();
            t.join().unwrap();
            assert!(t0.elapsed() < Duration::from_millis(500));
            // SAFETY: from NtMem
            unsafe { s.core.free(&s.mem) };
        }
    }
}
