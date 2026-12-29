//! Stage-boundary GPU timestamps per encoder (VMMATE_GPU_PASS_TIMES, docs/designs/gpu-pass-times.md).
//!
//! Apple GPUs sample counters only at stage boundaries (a TBDR GPU shades a pass's fragments after all of
//! its geometry), so each encoder gets slots in a classic MTLCounterSampleBuffer through its pass
//! descriptor: four for a render pass (vertex start/end, fragment start/end), two for compute and blit.
//! Every encoder comes from [CommandBuffer]'s render_pass/resolve/compute/blit, which call slots() before
//! creating it; the encoder carries an [Open] (its entry and the shader tags its owner sets with
//! tag()), harvested when it ends. At commit the command buffer's [Samples] go to the sink registered
//! by [enable] as a [Pending], which the receiver resolves after completion, off the app and executor
//! threads. Off ([enable] never called): one relaxed load per encoder.
//!
//! Sample buffers come from one pool per process, made on the enabling device (a command buffer of
//! another device runs unsampled), at most [POOL_MAX] of [SAMPLES] samples each. A buffer goes back to
//! the pool only after its command buffer completed (or was never committed); one whose command buffer
//! never completed is leaked, never reused while the GPU might still write it.
//!
//! D3D timestamp queries (VMMATE_GPU_TIMESTAMPS, docs/designs/gpu-timestamps.md) ride on the same slots:
//! [stamp] records where in the command buffer a timestamp arrived; before its signal (or commit)
//! [flush_stamps] asks the registered [Picker] which slot each one takes, encodes a marker encoder when
//! one has no encoder with work around it, then resolves the slots on the GPU into a scratch buffer paired
//! with the sample buffer (offset 0: macOS wants 256-byte resolve offsets) and copies 8 bytes per
//! timestamp to its destination, all before the signal that covers the work.

use crate::{CommandBuffer, Completion, Device, Id, Pool, Sel, release};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Samples per sample buffer (8 bytes each: 16 KB, under Metal's 32 KB sample buffer limit).
pub const SAMPLES: u32 = 2048;
/// Sample buffers the pool makes at most: command buffers in flight plus those waiting for the
/// receiver's next poll (a few hundred command buffers a second, polled every 25 ms), with room.
pub const POOL_MAX: usize = 128;
/// Shader pairs kept per encoder.
pub const MAX_TAGS: usize = 8;
/// MTLCounterSamplingPointAtStageBoundary.
const AT_STAGE_BOUNDARY: usize = 0;

/// Encoder kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Render,
    Compute,
    Blit,
}

impl Kind {
    /// Sample slots an encoder of this kind takes.
    pub fn slots(self) -> u32 {
        match self {
            Kind::Render => 4,
            Kind::Compute | Kind::Blit => 2,
        }
    }
}

/// One sampled encoder of a command buffer, in encoding order.
#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub kind: Kind,
    /// First of its slots.
    pub first: u32,
    /// Hash of the attachments (render): size, format and sample count of each, in slot order.
    pub sig: u64,
    /// First attachment's size and MTLPixelFormat, and the attachment count (render).
    pub size: (u32, u32),
    pub format: u32,
    pub attachments: u8,
    pub tags: [(u64, u64); MAX_TAGS],
    pub ntags: u8,
    /// More distinct pairs were set than [MAX_TAGS].
    pub overflow: bool,
    /// It had GPU work (render: a pipeline was set; compute and blit: always), so Metal wrote its samples.
    pub worked: bool,
}

impl Entry {
    pub fn tags(&self) -> &[(u64, u64)] {
        &self.tags[..usize::from(self.ntags)]
    }
}

/// What an open encoder carries while sampling is on: its entry and the tags set so far.
#[derive(Clone, Copy, Debug)]
pub struct Open {
    entry: u32,
    tags: [(u64, u64); MAX_TAGS],
    ntags: u8,
    overflow: bool,
    worked: bool,
}

impl Open {
    fn new(entry: u32) -> Open {
        Open {
            entry,
            tags: [(0, 0); MAX_TAGS],
            ntags: 0,
            overflow: false,
            worked: false,
        }
    }

    /// The encoder got GPU work (a render encoder's pipeline was set).
    pub fn work(&mut self) {
        self.worked = true;
    }

    pub fn worked(&self) -> bool {
        self.worked
    }

    /// Adds a shader pair (deduplicated; the first [MAX_TAGS] distinct ones are kept).
    pub fn tag(&mut self, t: (u64, u64)) {
        let n = usize::from(self.ntags);
        if self.tags[..n].contains(&t) {
            return;
        }
        if n == MAX_TAGS {
            self.overflow = true;
            return;
        }
        self.tags[n] = t;
        self.ntags += 1;
    }
}

/// A command buffer's samples: its sample buffer (None: none could be had, every encoder is dropped)
/// and its entries.
pub struct Samples {
    buf: Option<Id>,
    /// The GPU clock when this command buffer took the buffer (0: unknown). Slots an encoder did not
    /// write (an encoder with no GPU work writes none) still hold an earlier command buffer's values,
    /// all older than this; see [fresh].
    since: u64,
    used: u32,
    entries: Vec<Entry>,
    /// Encoders that got no slots.
    dropped: u32,
    /// The entry of the open encoder (None: none open, or it got no slots).
    open: Option<u32>,
    /// Timestamps waiting for [flush_stamps].
    stamps: Vec<Stamp>,
    /// Where [flush_stamps] resolves the slots (taken with the first timestamp, recycled with the
    /// sample buffer).
    scratch: Option<Id>,
}

/// A timestamp recorded by [stamp]: where it arrived and its destination (+1 reference).
struct Stamp {
    at: Cursor,
    dst: Id,
    offset: usize,
    /// Unsampled: the command buffer's previous sampled value instead of [DROPPED].
    repeat: bool,
}

/// Where in a command buffer a timestamp arrived (tsquery's `At`): sampled encoders made before it (the
/// open one included), whether the newest is open, and whether it had work by then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub entries: u32,
    pub open: bool,
    pub open_worked: bool,
}

/// A sampled encoder as the [Picker] sees it: kind, first slot, whether it had work.
pub type EncView = (Kind, u32, bool);

/// The sample a timestamp takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Slot(u32),
    /// A marker encoder's end (no encoder with work around the timestamp).
    Marker,
}

/// Chooses each timestamp's sample (vmmate-gpu tsquery::attribute), registered by [set_picker].
pub type Picker = fn(&[EncView], Cursor) -> Pick;

static PICKER: OnceLock<Picker> = OnceLock::new();
static STAMPS_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Registers how timestamps pick their samples (once; later calls change nothing). Without a picker
/// [stamp] records nothing.
pub fn set_picker(p: Picker) {
    let _ = PICKER.set(p);
}

/// Timestamps that could not be written so far (no sample buffer, no slot, no marker).
pub fn stamps_dropped() -> u64 {
    STAMPS_DROPPED.load(Relaxed)
}

// SAFETY: the sample buffer is only resolved after its command buffer completed, from one thread; Metal
// objects may be released from any thread.
unsafe impl Send for Samples {}

impl Samples {
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn dropped(&self) -> u32 {
        self.dropped
    }

    /// Gives back the newest entry's slots (its encoder could not be made).
    pub(crate) fn unreserve(&mut self) {
        if let Some(e) = self.entries.pop() {
            self.used = e.first;
        }
        self.open = None;
    }

    /// Records the end of the open encoder (its tags, whether it had work) on its entry.
    pub(crate) fn close(&mut self, o: Open) {
        if let Some(e) = self.entries.get_mut(o.entry as usize) {
            e.tags = o.tags;
            e.ntags = o.ntags;
            e.overflow = o.overflow;
            e.worked |= o.worked;
        }
    }

    /// No encoder is open any more.
    pub(crate) fn ended(&mut self) {
        self.open = None;
    }

    /// The timestamps of every entry (render: vertex start, end, fragment start, end; compute and
    /// blit: start, end, 0, 0); 0 or u64::MAX where Metal wrote none. Call only after the command buffer
    /// completed.
    fn resolve(&mut self) -> Vec<[u64; 4]> {
        let Some(buf) = self.buf else {
            return vec![[0; 4]; self.entries.len()];
        };
        let _pool = Pool::new();
        let f = msg!(unsafe extern "C" fn(Id, Sel, NsRange) -> Id);
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> *const u8);
        let len = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
        // SAFETY: a live sample buffer of SAMPLES samples, range inside it; the NSData is autoreleased
        // into _pool and read before it drains.
        let data = unsafe {
            f(
                buf,
                sel!("resolveCounterRange:"),
                NsRange {
                    location: 0,
                    length: self.used as usize,
                },
            )
        };
        let mut words = vec![0u64; self.used as usize];
        if !data.is_null() {
            // SAFETY: NSData bytes/length of a live object; at most words.len() * 8 bytes copied.
            unsafe {
                let p = get(data, sel!("bytes"));
                let n = len(data, sel!("length")).min(words.len() * 8);
                if !p.is_null() {
                    std::ptr::copy_nonoverlapping(p, words.as_mut_ptr().cast::<u8>(), n);
                }
            }
        }
        let since = self.since;
        self.entries
            .iter()
            .map(|e| {
                let at = |i: u32| {
                    words
                        .get((e.first + i) as usize)
                        .copied()
                        .filter(|&t| fresh(t, since))
                        .unwrap_or(0)
                };
                match e.kind {
                    Kind::Render => [at(0), at(1), at(2), at(3)],
                    Kind::Compute | Kind::Blit => [at(0), at(1), 0, 0],
                }
            })
            .collect()
    }

    /// Returns the sample buffer and the scratch buffer to the pool (its command buffer is done with them).
    fn recycle(&mut self) {
        for s in self.stamps.drain(..) {
            release(s.dst);
        }
        if let Some(b) = self.scratch.take() {
            match STATE.get().and_then(|s| s.scratch.lock().ok()) {
                Some(mut p) if p.len() < POOL_MAX => p.push(b),
                _ => release(b),
            }
        }
        let Some(buf) = self.buf.take() else { return };
        match STATE.get().and_then(|s| s.pool.lock().ok()) {
            Some(mut p) if p.free.len() < POOL_MAX => p.free.push(buf),
            _ => release(buf),
        }
    }
}

impl Drop for Samples {
    /// An uncommitted command buffer's samples: the GPU never saw the buffer.
    fn drop(&mut self) {
        self.recycle();
    }
}

/// NSRange by value.
#[repr(C)]
#[derive(Clone, Copy)]
struct NsRange {
    location: usize,
    length: usize,
}

/// A committed command buffer's samples, handed to the sink.
pub struct Pending {
    done: Completion,
    samples: Box<Samples>,
}

/// A completed command buffer's results.
pub struct Resolved {
    /// GPUEndTime - GPUStartTime in seconds (0 if it failed).
    pub gpu_seconds: f64,
    pub entries: Vec<Entry>,
    /// Per entry, as Samples::resolve describes.
    pub raw: Vec<[u64; 4]>,
    pub dropped: u32,
}

impl Pending {
    /// Whether the command buffer completed (or failed). Never blocks.
    pub fn is_done(&self) -> bool {
        self.done.poll().is_some()
    }

    /// Waits (at most timeout) for the command buffer, then resolves its samples and recycles the sample
    /// buffer. None when it did not complete in time: the sample buffer is then leaked (the GPU may still
    /// write it).
    pub fn resolve(mut self, timeout: Duration) -> Option<Resolved> {
        let ok = self.done.wait_for(timeout)?.is_ok();
        let raw = if ok {
            self.samples.resolve()
        } else {
            vec![[0; 4]; self.samples.entries.len()]
        };
        let r = Resolved {
            gpu_seconds: if ok { self.done.gpu_seconds() } else { 0.0 },
            entries: std::mem::take(&mut self.samples.entries),
            raw,
            dropped: self.samples.dropped,
        };
        self.samples.recycle();
        Some(r)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // not resolved (or timed out): keep the buffers out of the pool unless the GPU is done with them
        if self.done.poll().is_none() {
            self.samples.buf = None;
            self.samples.scratch = None;
        }
    }
}

type Sink = Box<dyn Fn(Pending) + Send + Sync>;

struct State {
    device: usize,
    set: usize,
    pool: Mutex<PoolState>,
    /// Free scratch buffers ([SCRATCH_BYTES], shared storage) for [flush_stamps].
    scratch: Mutex<Vec<Id>>,
    sink: Sink,
}

struct PoolState {
    free: Vec<Id>,
    made: usize,
    /// A sample buffer could not be made: none is tried again.
    failed: bool,
}

// SAFETY: the raw ids are Metal objects (sample buffers, the device, its counter set), which are
// thread-safe; the pool is behind a mutex.
unsafe impl Send for State {}
// SAFETY: as above.
unsafe impl Sync for State {}

static ON: AtomicBool = AtomicBool::new(false);
static STATE: OnceLock<State> = OnceLock::new();

/// Whether encoders are sampled.
pub fn on() -> bool {
    ON.load(Relaxed)
}

/// Turns sampling on for command buffers of dev (once per process: later calls change nothing). sink
/// receives every committed command buffer's samples; it must not block.
pub fn enable(dev: &Device, sink: Sink) -> Result<(), String> {
    if STATE.get().is_some() {
        return Ok(());
    }
    let supports = msg!(unsafe extern "C" fn(Id, Sel, usize) -> bool);
    // SAFETY: -[MTLDevice supportsCounterSampling:] with a sampling point value.
    if !unsafe {
        supports(
            dev.raw(),
            sel!("supportsCounterSampling:"),
            AT_STAGE_BOUNDARY,
        )
    } {
        return Err("this GPU cannot sample counters at stage boundaries".into());
    }
    let set = timestamp_set(dev).ok_or("no timestamp counter set")?;
    // the device and its counter set outlive the process's executors: keep a reference
    let _ = STATE.set(State {
        device: crate::retain(dev.raw()) as usize,
        set: set as usize,
        pool: Mutex::new(PoolState {
            free: Vec::new(),
            made: 0,
            failed: false,
        }),
        scratch: Mutex::new(Vec::new()),
        sink,
    });
    ON.store(true, Relaxed);
    Ok(())
}

/// The device's "timestamp" counter set, +1 (the caller owns the reference). counterSets is an
/// autoreleased array that may be the sets' only owner, so the set is retained before the lookup's pool
/// drains.
fn timestamp_set(dev: &Device) -> Option<Id> {
    let _pool = Pool::new();
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let count = msg!(unsafe extern "C" fn(Id, Sel) -> usize);
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    // SAFETY: counterSets is an NSArray of MTLCounterSet (or nil); each has a name NSString. The array
    // and its sets are only valid until _pool drains: the found set is retained before that.
    unsafe {
        let sets = get(dev.raw(), sel!("counterSets"));
        if sets.is_null() {
            return None;
        }
        (0..count(sets, sel!("count")))
            .map(|i| at(sets, sel!("objectAtIndex:"), i))
            .find(|&s| crate::ns_str(get(s, sel!("name"))) == "timestamp")
            .map(crate::retain)
    }
}

/// How far after its command buffer took the sample buffer a timestamp may lie, in GPU ticks (about 18
/// minutes at Apple's 1 ns ticks): a command buffer is committed within a frame and runs within GPU_WAIT,
/// while values from before a GPU clock reset (sleep and wake, a GPU restart) lie far outside.
pub const FRESH_WINDOW: u64 = 1 << 40;

/// Whether timestamp t was written by the command buffer that took its sample buffer at GPU time since
/// (0: unknown, then any written value counts). An unwritten slot keeps an earlier command buffer's value,
/// which is older than since; after a clock reset since is small and the old values lie past the window.
pub fn fresh(t: u64, since: u64) -> bool {
    if t == 0 || t == u64::MAX {
        return false;
    }
    since == 0 || (t >= since && t - since <= FRESH_WINDOW)
}

/// The GPU clock now (0 if Metal gave none).
fn gpu_now(s: &State) -> u64 {
    let f = msg!(unsafe extern "C" fn(Id, Sel, *mut u64, *mut u64));
    let (mut cpu, mut gpu) = (0u64, 0u64);
    // SAFETY: -[MTLDevice sampleTimestamps:gpuTimestamp:] writes two MTLTimestamps.
    unsafe {
        f(
            s.device as Id,
            sel!("sampleTimestamps:gpuTimestamp:"),
            &mut cpu,
            &mut gpu,
        )
    };
    gpu
}

/// A (host ns, GPU timestamp) pair taken together with sampleTimestamps:gpuTimestamp:, for the tick
/// calibration; None while sampling is off.
pub fn clock_pair() -> Option<(u64, u64)> {
    let s = STATE.get()?;
    let host = std::time::Instant::now();
    let gpu = gpu_now(s);
    Some((host_ns(host), gpu))
}

/// ns of instant t since the first call (a monotonic host clock for the calibration).
fn host_ns(t: std::time::Instant) -> u64 {
    static ZERO: OnceLock<std::time::Instant> = OnceLock::new();
    let z = *ZERO.get_or_init(|| t);
    t.saturating_duration_since(z).as_nanos() as u64
}

fn new_sample_buffer(s: &State) -> Result<Id, String> {
    let _pool = Pool::new();
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let make = msg!(unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id);
    // SAFETY: a new (+1) descriptor configured with the device's own timestamp set, shared storage and
    // SAMPLES samples, released after use; newCounterSampleBufferWithDescriptor:error: returns +1 or nil
    // (the error is autoreleased into _pool).
    unsafe {
        let d = get(class!("MTLCounterSampleBufferDescriptor"), sel!("new"));
        if d.is_null() {
            return Err("no MTLCounterSampleBufferDescriptor".into());
        }
        set_obj(d, sel!("setCounterSet:"), s.set as Id);
        set(d, sel!("setSampleCount:"), SAMPLES as usize);
        set(d, sel!("setStorageMode:"), 0); // MTLStorageModeShared
        let mut err: Id = std::ptr::null_mut();
        let b = make(
            s.device as Id,
            sel!("newCounterSampleBufferWithDescriptor:error:"),
            d,
            &mut err,
        );
        release(d);
        if b.is_null() {
            return Err(crate::description(err));
        }
        Ok(b)
    }
}

/// A sample buffer for a new command buffer: from the pool, else a new one while fewer than POOL_MAX
/// were made.
fn acquire(s: &State) -> Option<Id> {
    let mut p = s.pool.lock().ok()?;
    if let Some(b) = p.free.pop() {
        return Some(b);
    }
    if p.made >= POOL_MAX || p.failed {
        return None;
    }
    p.made += 1;
    drop(p);
    let b = new_sample_buffer(s);
    if let Err(e) = &b
        && let Ok(mut p) = s.pool.lock()
    {
        p.made -= 1;
        if !p.failed {
            p.failed = true;
            // a measurement thread's note; a failed write to stderr is ignored
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "passtime: no sample buffer ({e}); sampling stops"
            );
        }
    }
    b.ok()
}

/// Attachment summary of a render pass for [Entry]: signature, first attachment's size and format,
/// attachment count.
pub(crate) struct PassInfo {
    pub sig: u64,
    pub size: (u32, u32),
    pub format: u32,
    pub attachments: u8,
}

impl PassInfo {
    pub(crate) fn new<'a>(atts: impl Iterator<Item = Option<&'a crate::Texture>>) -> PassInfo {
        let mut p = PassInfo {
            sig: 0xcbf2_9ce4_8422_2325,
            size: (0, 0),
            format: 0,
            attachments: 0,
        };
        for a in atts {
            let v = a.map_or([0u64; 4], |t| {
                [
                    u64::from(t.width()),
                    u64::from(t.height()),
                    t.format() as u64,
                    u64::from(t.samples()),
                ]
            });
            for w in v {
                for b in w.to_le_bytes() {
                    p.sig = (p.sig ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
                }
            }
            if let Some(t) = a {
                if p.attachments == 0 {
                    p.size = (t.width(), t.height());
                    p.format = t.format() as u32;
                }
                p.attachments = p.attachments.saturating_add(1);
            }
        }
        p
    }
}

/// Reserves the slots of a new encoder of this kind in the command buffer's samples: the sample buffer
/// and first slot to attach to its pass descriptor, and the [Open] the encoder carries. None when
/// sampling is off, or no slots could be had (counted as dropped).
pub(crate) fn slots(
    cb: &mut CommandBuffer,
    kind: Kind,
    info: Option<PassInfo>,
) -> Option<(Id, u32, Open)> {
    if !on() {
        return None;
    }
    let s = STATE.get()?;
    let samples = samples_of(cb, s);
    let n = kind.slots();
    let Some(buf) = samples.buf.filter(|_| samples.used + n <= SAMPLES) else {
        samples.dropped += 1;
        samples.open = None;
        return None;
    };
    let first = samples.used;
    samples.used += n;
    let info = info.unwrap_or(PassInfo {
        sig: 0,
        size: (0, 0),
        format: 0,
        attachments: 0,
    });
    let entry = samples.entries.len() as u32;
    samples.entries.push(Entry {
        kind,
        first,
        sig: info.sig,
        size: info.size,
        format: info.format,
        attachments: info.attachments,
        tags: [(0, 0); MAX_TAGS],
        ntags: 0,
        overflow: false,
        worked: kind != Kind::Render,
    });
    samples.open = Some(entry);
    Some((buf, first, Open::new(entry)))
}

/// The command buffer's samples, made (with a sample buffer from the pool when it runs on the enabling
/// device) on first use.
fn samples_of<'a>(cb: &'a mut CommandBuffer, s: &State) -> &'a mut Samples {
    let raw = cb.raw;
    cb.samples.get_or_insert_with(|| {
        let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        // SAFETY: -[MTLCommandBuffer device] on a live command buffer (not retained).
        let dev = unsafe { get(raw, sel!("device")) };
        let buf = (dev as usize == s.device).then(|| acquire(s)).flatten();
        Box::new(Samples {
            buf,
            since: if buf.is_some() { gpu_now(s) } else { 0 },
            used: 0,
            entries: Vec::new(),
            dropped: 0,
            open: None,
            stamps: Vec::new(),
            scratch: None,
        })
    })
}

/// Records a D3D timestamp at this point of the command buffer: the GPU time at which the work before it
/// completed, 8 bytes written to `dst` at `offset` before the command buffer's next signal or its commit
/// ([flush_stamps]); an unsampled one (a command buffer without a sample buffer, another device or the
/// pool exhausted) gets [DROPPED] written instead, or with `repeat` the command buffer's previous sampled
/// value (none: the destination keeps its contents). False when nothing will be written: sampling is off or no [Picker] is
/// registered.
///
/// # Safety
/// `offset + 8 <= dst.len()` and `offset` is a multiple of 4 (blit copy rules), checked by the caller.
pub unsafe fn stamp(
    cb: &mut CommandBuffer,
    dst: &crate::Buffer,
    offset: usize,
    repeat: bool,
) -> bool {
    if !on() || PICKER.get().is_none() {
        return false;
    }
    let Some(s) = STATE.get() else { return false };
    let open_worked = match (&cb.render, &cb.compute, &cb.blit) {
        (Some(r), _, _) => r.worked(),
        (None, Some(_), _) | (None, None, Some(_)) => true,
        (None, None, None) => false,
    };
    let samples = samples_of(cb, s);
    // without a sample buffer it is still recorded: flush_stamps writes it as DROPPED
    let at = Cursor {
        entries: samples.entries.len() as u32,
        open: samples.open.is_some(),
        open_worked,
    };
    samples.stamps.push(Stamp {
        at,
        dst: crate::retain(dst.raw()),
        offset,
        repeat,
    });
    true
}

/// Bytes of a scratch buffer: every slot's resolved timestamp, then the word a marker fills.
const SCRATCH_BYTES: usize = SAMPLES as usize * 8 + 256;

/// A scratch buffer from the pool, else a new one (shared storage); None if Metal made none.
fn take_scratch(s: &State) -> Option<Id> {
    if let Some(b) = s.scratch.lock().ok().and_then(|mut p| p.pop()) {
        return Some(b);
    }
    let make = msg!(unsafe extern "C" fn(Id, Sel, usize, usize) -> Id);
    // SAFETY: -[MTLDevice newBufferWithLength:options:] returns +1 or nil; options 0 = shared storage.
    let b = unsafe {
        make(
            s.device as Id,
            sel!("newBufferWithLength:options:"),
            SCRATCH_BYTES,
            0,
        )
    };
    (!b.is_null()).then_some(b)
}

/// A raw blit encoder (unsampled) of a command buffer with no encoder open; ended by the caller.
fn raw_blit(cb: &CommandBuffer, desc: Option<Id>) -> Option<Id> {
    let f = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let with = msg!(unsafe extern "C" fn(Id, Sel, Id) -> Id);
    // SAFETY: no encoder is open (the callers end it first); the encoder is autoreleased into the
    // caller's pool and ended before it drains.
    let e = unsafe {
        match desc {
            Some(d) => with(cb.raw, sel!("blitCommandEncoderWithDescriptor:"), d),
            None => f(cb.raw, sel!("blitCommandEncoder")),
        }
    };
    if !e.is_null() {
        vmmate_bstats::unix::add(vmmate_bstats::col::ENC, 1);
    }
    (!e.is_null()).then_some(e)
}

fn end_raw(e: Id) {
    let f = msg!(unsafe extern "C" fn(Id, Sel));
    // SAFETY: a live encoder from raw_blit, ended once.
    unsafe { f(e, sel!("endEncoding")) };
}

/// A marker: a blit encoder with work (a 4-byte fill of the scratch buffer's last word) in its own
/// slots; returns its end slot.
fn marker(cb: &mut CommandBuffer, scratch: Id) -> Option<u32> {
    let (buf, first, _) = slots(cb, Kind::Blit, None)?;
    // SAFETY: an autorelease pool is in place (flush_stamps); first + 2 <= SAMPLES (slots).
    let Some(e) = raw_blit(cb, Some(unsafe { encoder_pass(Kind::Blit, buf, first) })) else {
        if let Some(s) = cb.samples.as_mut() {
            s.unreserve();
        }
        return None;
    };
    let fill = msg!(unsafe extern "C" fn(Id, Sel, Id, NsRange, u8));
    // SAFETY: live encoder and scratch buffer; the range is its last word.
    unsafe {
        fill(
            e,
            sel!("fillBuffer:range:value:"),
            scratch,
            NsRange {
                location: SCRATCH_BYTES - 4,
                length: 4,
            },
            0,
        )
    };
    end_raw(e);
    if let Some(s) = cb.samples.as_mut() {
        s.ended();
    }
    Some(first + 1)
}

/// Writes the command buffer's recorded timestamps ([stamp]): called with no encoder open, before its
/// signal or its commit. Each takes the sample the [Picker] names (a marker encoder when it names none);
/// one blit encoder resolves the slots into the scratch buffer, a second copies each timestamp's 8 bytes
/// to its destination. Timestamps that get no sample are dropped: counted, and their destination words
/// filled with [DROPPED] in queue order, so the reader knows to fall back.
pub(crate) fn flush_stamps(cb: &mut CommandBuffer) {
    let Some(stamps) = cb
        .samples
        .as_mut()
        .filter(|s| !s.stamps.is_empty())
        .map(|s| std::mem::take(&mut s.stamps))
    else {
        return;
    };
    let release_all = |v: &[Stamp]| v.iter().for_each(|s| release(s.dst));
    let (Some(s), Some(pick)) = (STATE.get(), PICKER.get()) else {
        release_all(&stamps);
        return;
    };
    // G1: the raw resolve blits below run after every pass before them (untracked passes may
    // still overlap otherwise)
    cb.barrier();
    let _pool = Pool::new();
    let samples = samples_of(cb, s);
    let scratch = match samples.scratch {
        Some(b) => Some(b),
        None => {
            samples.scratch = take_scratch(s);
            samples.scratch
        }
    };
    let (Some(scratch), Some(buf)) = (scratch, samples.buf) else {
        drop_all(cb, &stamps);
        release_all(&stamps);
        return;
    };
    let view: Vec<EncView> = samples
        .entries
        .iter()
        .map(|e| (e.kind, e.first, e.worked))
        .collect();
    let picks: Vec<Pick> = stamps.iter().map(|st| pick(&view, st.at)).collect();
    let mark = if picks.contains(&Pick::Marker) {
        marker(cb, scratch)
    } else {
        None
    };
    let slot_of = |p: &Pick| match *p {
        Pick::Slot(x) => Some(x),
        Pick::Marker => mark,
    };
    let used = cb.samples.as_ref().map_or(0, |s| s.used);
    let hi = picks
        .iter()
        .filter_map(slot_of)
        .filter(|&x| x < used)
        .max()
        .map_or(0, |x| x + 1);
    if hi == 0 {
        drop_all(cb, &stamps);
        release_all(&stamps);
        return;
    }
    let Some(e) = raw_blit(cb, None) else {
        drop_all(cb, &stamps);
        release_all(&stamps);
        return;
    };
    let resolve = msg!(unsafe extern "C" fn(Id, Sel, Id, NsRange, Id, usize));
    // SAFETY: live encoder, sample buffer and scratch buffer; slots 0..hi lie inside the sample buffer
    // (hi <= used <= SAMPLES) and their 8-byte results inside the scratch buffer at offset 0.
    unsafe {
        resolve(
            e,
            sel!("resolveCounters:inRange:destinationBuffer:destinationOffset:"),
            buf,
            NsRange {
                location: 0,
                length: hi as usize,
            },
            scratch,
            0,
        )
    };
    end_raw(e);
    let mut dropped = 0u64;
    if let Some(e) = raw_blit(cb, None) {
        let copy = msg!(unsafe extern "C" fn(Id, Sel, Id, usize, Id, usize, usize));
        let mut last = None;
        for (st, p) in stamps.iter().zip(&picks) {
            let got = slot_of(p).filter(|&x| x < hi);
            if got.is_some() {
                last = got;
            } else {
                dropped += 1;
            }
            match got.or(last.filter(|_| st.repeat)) {
                // SAFETY: live encoder and buffers; the source word lies in the resolved range, the
                // destination range inside dst (stamp's contract).
                Some(x) => unsafe {
                    copy(
                        e,
                        sel!("copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:"),
                        scratch,
                        x as usize * 8,
                        st.dst,
                        st.offset,
                        8,
                    )
                },
                None => {
                    if !st.repeat {
                        fill_dropped(e, st);
                    }
                }
            }
        }
        end_raw(e);
    } else {
        dropped = stamps.len() as u64;
    }
    if dropped > 0 {
        STAMPS_DROPPED.fetch_add(dropped, Relaxed);
    }
    release_all(&stamps);
}

/// What a dropped timestamp's destination word reads (every byte 0xFF): the D3D fronts fall back to their
/// CPU estimate and report the bracket disjoint.
pub const DROPPED: u64 = u64::MAX;

/// Fills a dropped stamp's word with [DROPPED] in encoder `e` (a live raw blit encoder).
fn fill_dropped(e: Id, st: &Stamp) {
    let fill = msg!(unsafe extern "C" fn(Id, Sel, Id, NsRange, u8));
    // SAFETY: live encoder; the 8 bytes at st.offset lie inside st.dst ([stamp]'s contract), both
    // multiples of 4.
    unsafe {
        fill(
            e,
            sel!("fillBuffer:range:value:"),
            st.dst,
            NsRange {
                location: st.offset,
                length: 8,
            },
            0xFF,
        )
    };
}

/// Every stamp dropped: counted and filled with [DROPPED] in one raw blit encoder (none if Metal gives
/// none: their words keep 0, which the fronts treat the same way).
fn drop_all(cb: &CommandBuffer, stamps: &[Stamp]) {
    STAMPS_DROPPED.fetch_add(stamps.len() as u64, Relaxed);
    if let Some(e) = raw_blit(cb, None) {
        stamps
            .iter()
            .filter(|st| !st.repeat)
            .for_each(|st| fill_dropped(e, st));
        end_raw(e);
    }
}

/// Points a render pass descriptor's sample buffer attachment 0 at four slots from first.
///
/// # Safety
/// desc is a live MTLRenderPassDescriptor; buf a live sample buffer with first + 4 <= SAMPLES.
pub(crate) unsafe fn attach_render(desc: Id, buf: Id, first: u32) {
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    let f = first as usize;
    // SAFETY: per the contract; the attachment descriptor is owned by desc.
    unsafe {
        let a = at(
            get(desc, sel!("sampleBufferAttachments")),
            sel!("objectAtIndexedSubscript:"),
            0,
        );
        set_obj(a, sel!("setSampleBuffer:"), buf);
        set(a, sel!("setStartOfVertexSampleIndex:"), f);
        set(a, sel!("setEndOfVertexSampleIndex:"), f + 1);
        set(a, sel!("setStartOfFragmentSampleIndex:"), f + 2);
        set(a, sel!("setEndOfFragmentSampleIndex:"), f + 3);
    }
}

/// A compute or blit pass descriptor (autoreleased) whose sample buffer attachment 0 takes two slots
/// from first.
///
/// # Safety
/// An autorelease pool is in place; buf is a live sample buffer with first + 2 <= SAMPLES.
pub(crate) unsafe fn encoder_pass(kind: Kind, buf: Id, first: u32) -> Id {
    let get = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
    let at = msg!(unsafe extern "C" fn(Id, Sel, usize) -> Id);
    let set_obj = msg!(unsafe extern "C" fn(Id, Sel, Id));
    let set = msg!(unsafe extern "C" fn(Id, Sel, usize));
    // SAFETY: per the contract; the descriptor classes' factory methods return autoreleased objects
    // (serial dispatch for compute, as computeCommandEncoder).
    unsafe {
        let desc = if kind == Kind::Blit {
            get(class!("MTLBlitPassDescriptor"), sel!("blitPassDescriptor"))
        } else {
            get(
                class!("MTLComputePassDescriptor"),
                sel!("computePassDescriptor"),
            )
        };
        let a = at(
            get(desc, sel!("sampleBufferAttachments")),
            sel!("objectAtIndexedSubscript:"),
            0,
        );
        set_obj(a, sel!("setSampleBuffer:"), buf);
        set(a, sel!("setStartOfEncoderSampleIndex:"), first as usize);
        set(a, sel!("setEndOfEncoderSampleIndex:"), first as usize + 1);
        desc
    }
}

/// At commit: hands the command buffer's samples (if any) to the sink.
pub(crate) fn committed(cb: &mut CommandBuffer) {
    let Some(samples) = cb.samples.take() else {
        return;
    };
    let Some(s) = STATE.get() else { return };
    (s.sink)(Pending {
        done: cb.tracker(),
        samples,
    });
}

#[cfg(test)]
mod tests {
    use super::{FRESH_WINDOW, fresh};

    #[test]
    fn stale_and_unwritten_samples_are_not_fresh() {
        let since = 5_000_000_000;
        // written by this command buffer
        assert!(fresh(since, since));
        assert!(fresh(since + 123, since));
        // never written, or Metal's error value
        assert!(!fresh(0, since));
        assert!(!fresh(u64::MAX, since));
        // left by an earlier command buffer (also one that failed or timed out and completed later: it
        // finished before this one took the buffer)
        assert!(!fresh(since - 1, since));
        assert!(!fresh(1, since));
    }

    #[test]
    fn a_gpu_clock_reset_does_not_let_old_values_through() {
        // after sleep and wake the clock restarted near 0; the buffer still holds pre-reset values
        let since = 2_000;
        assert!(fresh(2_500, since));
        assert!(!fresh(9_000_000_000_000_000, since));
        assert!(fresh(since + FRESH_WINDOW, since));
        assert!(!fresh(since + FRESH_WINDOW + 1, since));
    }

    #[test]
    fn an_unknown_start_accepts_any_written_value() {
        assert!(fresh(7, 0));
        assert!(fresh(u64::MAX - 1, 0));
        assert!(!fresh(0, 0));
        assert!(!fresh(u64::MAX, 0));
    }

    /// -[MTLDevice counterSets] is an autoreleased array that may be its sets' only owner, so
    /// the set timestamp_set hands back must still be alive after the lookup's pool drained (the old
    /// code returned it +0 and enable retained it only afterwards: a message to a freed object).
    #[test]
    fn the_timestamp_set_outlives_its_lookup_pool() {
        vmmate_gpulock::gpu_test_guard!();
        use crate::{Id, Pool, Sel, release};
        unsafe extern "C" {
            fn objc_storeWeak(location: *mut Id, obj: Id) -> Id;
            fn objc_loadWeak(location: *mut Id) -> Id;
        }
        let dev = crate::Device::system_default().expect("Metal device");
        let set = super::timestamp_set(&dev).expect("a timestamp counter set (every Apple GPU)");
        let mut weak: Id = std::ptr::null_mut();
        // SAFETY: set is a live object (+1, ours); weak is cleared below before it goes out of scope.
        unsafe { objc_storeWeak(&mut weak, set) };
        {
            let _pool = Pool::new();
            // a second lookup: its array and that array's sets come and go with this pool
            if let Some(again) = super::timestamp_set(&dev) {
                release(again);
            }
        }
        let name = msg!(unsafe extern "C" fn(Id, Sel) -> Id);
        let (alive, named) = {
            let _pool = Pool::new();
            // SAFETY: a weak location set above; the loaded object (or nil) is autoreleased into _pool.
            let s = unsafe { objc_loadWeak(&mut weak) };
            // SAFETY: s is nil or the live set (an NSString name, read before _pool drains).
            (s == set, unsafe { crate::ns_str(name(s, sel!("name"))) })
        };
        // SAFETY: clears the weak location set above.
        unsafe { objc_storeWeak(&mut weak, std::ptr::null_mut()) };
        assert!(alive, "the timestamp counter set died with its lookup pool");
        assert_eq!(named, "timestamp");
        release(set);
    }
}
