//! VMMATE_D3D_OFFTHREAD (default on; `0` off, `2` queue without the worker): the
//! immediate context's recordable calls leave the game's thread. A setter, draw, clear, copy or
//! small UpdateSubresource validates as before (every guest read on the calling thread), then
//! stores its operation, the same closure a deferred context records ([super::methods::rec]), in
//! place in the device's [Queue] and returns without the device lock. A native worker thread per
//! device (QOS_CLASS_USER_INTERACTIVE) replays the queue on the immediate context under the lock,
//! one operation at a time, and lets the lock go after the current one while anybody spins for it.
//!
//! Ordering: every other lock take of the device ([crate::table::Table::try_lock]: getters, Map,
//! GetData, Present, a Release reaching 0, device calls on any thread) first replays what is
//! queued ([catch_up]), so it sees the calls the context made before it, as the inline path did.
//! A Release to 0 of an object a queued call binds therefore finds that call's hold taken.
//!
//! The worker holds the lock marked [crate::table::NATIVE_HELD], so a guest spinner never sets
//! CONTENDED behind it (only a guest call can deliver the wake); it spins and yields instead.
//!
//! Off-thread queue design (prior art: DXVK's CS chunks, Mesa's
//! u_threaded_context, wined3d's CS).

use std::cell::{Cell, UnsafeCell};
use std::mem::{MaybeUninit, align_of, size_of};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::time::{Duration, Instant};

use super::State;
use super::imm::Imm;
use super::world::{self, World};
use super::xfer::{self, ResInfo};
use crate::fasthash::FastMap;
use crate::objects::Obj;
use crate::table::{Domain, DomainState, Guard, Handle, Kind, TABLE};

/// How the immediate context records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Every call runs inline under the device lock (main's path).
    Off,
    /// Calls queue; the next lock take replays them on its thread (no worker): a screen arm.
    Batch,
    /// Calls queue; the worker replays them.
    Worker,
}

#[cfg(test)]
thread_local! {
    /// Tests: the mode for devices whose queue this thread creates (default Off).
    pub static MODE_TEST: Cell<Option<Mode>> = const { Cell::new(None) };
}

/// The switch, read once (tests: [MODE_TEST], else Off).
pub fn mode() -> Mode {
    #[cfg(test)]
    {
        MODE_TEST.with(Cell::get).unwrap_or(Mode::Off)
    }
    #[cfg(not(test))]
    {
        static M: OnceLock<Mode> = OnceLock::new();
        *M.get_or_init(
            || match std::env::var("VMMATE_D3D_OFFTHREAD").ok().as_deref() {
                Some("0") => Mode::Off,
                Some("2") => Mode::Batch,
                _ => Mode::Worker,
            },
        )
    }
}

/// Queue bytes per device (a frame of Valley queues about 1.5 MB, but the worker keeps up, so the
/// queue holds a few operations at a time; a full queue falls back to the inline path).
pub const RING: usize = 256 << 10;
/// Record granularity: a header slot, so a record never wraps and a skip always fits.
const SLOT: usize = 32;
/// The largest UpdateSubresource payload carried in the queue (bigger ones run inline): the
/// recorder's inline limit, so a replayed update never stages in the upload heap and never waits
/// for heap room under the worker's lock (a spinner there would spin for the GPU's time).
pub const PAYLOAD_MAX: usize = crate::recorder::INLINE_MAX;
/// The worker spins this long on an empty queue before it parks.
const SPIN: Duration = Duration::from_micros(40);

/// VMMATE_D3D_CS_SPIN (default short since V989E; `0` the old [SPIN] spin): the worker
/// spins [SPIN_SHORT_US] instead of [SPIN] on an empty queue and for spinners to leave, timed by
/// the generic timer (CNTVCT, a register read) instead of a clock call per iteration, and a lock
/// it cannot take is retried for that long and then after a [LOCKED_NAP_NS] nap on its word, not
/// in an unbounded loop (most of the worker's cycles in one game were these
/// spins). VMMATE_D3D_CS_SPIN_US overrides the spin length in microseconds. (WFE on the tail's
/// line was measured and dropped: on an M2 under macOS 27 one WFE returns after ~20 ns, so it
/// idles nothing; wfe_probe.)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Spin {
    Old,
    Short,
}

impl std::fmt::Display for Spin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Spin::Old => "old",
            Spin::Short => "short",
        })
    }
}

/// [Spin::Short]'s spin, about one producer call.
const SPIN_SHORT_US: u64 = 4;
/// VMMATE_D3D_CS_SPIN_US's ceiling (0 parks at once).
const SPIN_US_MAX: u64 = 200;
/// How long the worker naps on a lock word a guest thread holds before it looks again.
const LOCKED_NAP_NS: u64 = 50_000;

/// VMMATE_D3D_CS_SPIN parser: default short, exact `0` the old spin.
pub(super) fn spin_from(v: Option<&str>) -> Spin {
    match v {
        Some("0") => Spin::Old,
        _ => Spin::Short,
    }
}

/// Tests: when set, [spin_mode] reports Spin::Old (VMMATE_D3D_CS_SPIN=0).
#[cfg(test)]
pub static SPIN_OLD_TEST: AtomicBool = AtomicBool::new(false);

fn spin_mode() -> (Spin, u64, u64) {
    static S: OnceLock<(Spin, u64, u64)> = OnceLock::new();
    let (mode, ticks, us) = *S.get_or_init(|| {
        let mode = spin_from(std::env::var("VMMATE_D3D_CS_SPIN").ok().as_deref());
        let us = std::env::var("VMMATE_D3D_CS_SPIN_US")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(SPIN_SHORT_US)
            .min(SPIN_US_MAX);
        (mode, us.checked_mul(timer::per_us()).unwrap_or(0), us)
    });
    #[cfg(test)]
    let mode = if SPIN_OLD_TEST.load(Ordering::Relaxed) {
        Spin::Old
    } else {
        mode
    };
    (mode, ticks, us)
}

/// The generic timer: CNTVCT_EL0, readable at EL0 on every Apple chip from M1 on (24 MHz there), so
/// a P and an E core spin the same time; a monotonic nanosecond count elsewhere (test hosts).
pub(super) mod timer {
    #[cfg(target_arch = "aarch64")]
    #[inline]
    pub fn now() -> u64 {
        let v: u64;
        // SAFETY: reads the virtual counter, which EL0 may read on macOS.
        unsafe {
            core::arch::asm!("mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack, preserves_flags))
        };
        v
    }

    #[cfg(target_arch = "aarch64")]
    pub fn per_us() -> u64 {
        let f: u64;
        // SAFETY: reads the counter frequency, readable at EL0.
        unsafe {
            core::arch::asm!("mrs {}, cntfrq_el0", out(reg) f, options(nomem, nostack, preserves_flags))
        };
        (f / 1_000_000).max(1)
    }

    #[cfg(not(target_arch = "aarch64"))]
    pub fn now() -> u64 {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }

    #[cfg(not(target_arch = "aarch64"))]
    pub fn per_us() -> u64 {
        1_000
    }
}
/// A parked worker looks at its device at least this often (a destroyed device ends it; each look
/// takes the device lock once).
const PARK: Duration = Duration::from_millis(50);
/// L2 (VMMATE_D3D_CS_PARK=1): the idle park's period instead ([PARK] bounds how late a destroyed
/// device's worker ends; producers wake a parked worker, so the period only matters when idle).
const PARK_IDLE: Duration = Duration::from_secs(1);
/// Producer lookups between two clears of its resource-description cache (generations wrap only
/// after 4096 x 4096 frees of one slot; the cache never lives that long).
const INFO_LOOKUPS: u32 = 1 << 16;
/// Entries the cache keeps at most.
const INFO_MAX: usize = 4096;

#[repr(C, align(128))]
struct Line<T>(T);

type RunFn = unsafe fn(*mut u8, &mut Imm, &mut World<'_>, &[u8]);
type DropFn = unsafe fn(*mut u8);

/// One record: [SLOT] bytes of header, the closure at +SLOT, its payload after it.
#[repr(C)]
struct Header {
    /// None: a skip to the ring's start.
    run: Option<RunFn>,
    drop: Option<DropFn>,
    /// The whole record, a multiple of [SLOT].
    size: u32,
    payload: u32,
    len: u32,
    /// The recording thread's TEB, the op's World::teb32 (End records the thread that ends a query).
    teb: u32,
}

const _: () = assert!(size_of::<Header>() <= SLOT && RING.is_multiple_of(SLOT));

/// A queued operation: run once on the immediate context, with the payload bytes it carries.
pub trait Replay: Send + 'static {
    fn replay(self, c: &mut Imm, w: &mut World<'_>, payload: &[u8]);
}

/// An operation without payload (a deferred context's closure, [super::methods::rec]).
pub struct Plain<F>(pub F);

impl<F> Replay for Plain<F>
where
    F: FnOnce(&mut Imm, &mut World<'_>) + Send + 'static,
{
    fn replay(self, c: &mut Imm, w: &mut World<'_>, _: &[u8]) {
        (self.0)(c, w);
    }
}

/// An operation reading the bytes the producer copied (UpdateSubresource).
pub struct Bytes<F>(pub F);

impl<F> Replay for Bytes<F>
where
    F: FnOnce(&mut Imm, &mut World<'_>, &[u8]) + Send + 'static,
{
    fn replay(self, c: &mut Imm, w: &mut World<'_>, payload: &[u8]) {
        (self.0)(c, w, payload);
    }
}

unsafe fn run_op<F: Replay>(p: *mut u8, c: &mut Imm, w: &mut World<'_>, b: &[u8]) {
    // SAFETY: p holds an F written by push and not read since (the record is consumed once).
    let f = unsafe { std::ptr::read(p.cast::<F>()) };
    f.replay(c, w, b);
}

unsafe fn drop_op<F>(p: *mut u8) {
    // SAFETY: as in run_op.
    drop(unsafe { std::ptr::read(p.cast::<F>()) });
}

/// The calls a queue saw (VMMATE_BOUNDARY_STATS / VMMATE_D3D_PROFILE print them).
#[derive(Default)]
pub struct Stats {
    pub queued: AtomicU64,
    pub worker_ops: AtomicU64,
    pub inline_ops: AtomicU64,
    pub catch_ups: AtomicU64,
    pub full: AtomicU64,
    pub wakes: AtomicU64,
    pub parks: AtomicU64,
    /// Times the worker set parked before its last pending check, parked or not.
    pub armed: AtomicU64,
    pub yields: AtomicU64,
    /// Stats on only: nanoseconds the worker spun on an empty queue before it parked or found work.
    pub spin_ns: AtomicU64,
    /// VMMATE_D3D_CS_SPIN: lock takes the worker lost to a guest holder, and the naps it took after.
    pub locked_waits: AtomicU64,
    pub locked_naps: AtomicU64,
    /// Times the worker returned after seeing its domain Dead.
    pub exits: AtomicU64,
    /// Stats on only (allocated with the queue, empty otherwise): per [slot] of the calling method,
    /// the operations it queued, the catch-ups it forced and the operations those replayed on the
    /// caller's thread.
    pub by_method: Box<[[AtomicU64; 3]]>,
}

/// [Stats::by_method]'s index for method id: the METHODS index, then the recorder's lookup, no
/// call, and any other id.
fn slot(id: u16) -> usize {
    let n = vmmate_d3d_w64abi::methods::METHODS.len();
    match id {
        crate::calltls::LOOKUP => n,
        crate::calltls::NO_METHOD => n + 1,
        _ if usize::from(id) < n => usize::from(id),
        _ => n + 2,
    }
}

/// A stats line's name for [slot] i.
fn slot_name(i: usize) -> &'static str {
    let m = vmmate_d3d_w64abi::methods::METHODS;
    match i.checked_sub(m.len()) {
        None => m[i].name,
        Some(0) => "lookup",
        Some(1) => "none",
        Some(_) => "other",
    }
}

/// What only the producer (the thread inside a recordable call, under [Queue::producer]) touches.
struct Prod {
    infos: FastMap<u32, ResInfo>,
    lookups: u32,
}

/// A device's off-thread queue: a single-producer ring of operations; the consumer is whoever
/// holds the device lock.
pub struct Queue {
    buf: Box<[UnsafeCell<MaybeUninit<u128>>]>,
    /// Consumed bytes (written by the lock holder).
    head: Line<AtomicUsize>,
    /// Published bytes (written by the producer).
    tail: Line<AtomicUsize>,
    prod_lock: Line<AtomicU32>,
    prod: UnsafeCell<Prod>,
    parked: Line<AtomicU32>,
    /// Set when the domain is killed; the worker stops parking and exits at its next lock take.
    killed: Line<AtomicBool>,
    worker: OnceLock<std::thread::Thread>,
    pub domain: &'static Domain,
    pub mode: Mode,
    pub stats: Stats,
}

// SAFETY: buf regions are written only by the producer before it publishes them (Release on tail)
// and read only by the lock holder after it sees them (Acquire); prod only under prod_lock.
unsafe impl Sync for Queue {}
// SAFETY: as above.
unsafe impl Send for Queue {}

impl Queue {
    fn new(domain: &'static Domain, mode: Mode) -> Queue {
        Queue {
            buf: (0..RING / 16)
                .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
                .collect(),
            head: Line(AtomicUsize::new(0)),
            tail: Line(AtomicUsize::new(0)),
            prod_lock: Line(AtomicU32::new(0)),
            prod: UnsafeCell::new(Prod {
                infos: FastMap::default(),
                lookups: 0,
            }),
            parked: Line(AtomicU32::new(0)),
            killed: Line(AtomicBool::new(false)),
            worker: OnceLock::new(),
            domain,
            mode,
            stats: Stats {
                by_method: if stats_due().is_some() {
                    (0..vmmate_d3d_w64abi::methods::METHODS.len() + 3)
                        .map(|_| Default::default())
                        .collect()
                } else {
                    Box::default()
                },
                ..Stats::default()
            },
        }
    }

    fn at(&self, pos: usize) -> *mut u8 {
        // SAFETY: pos % RING is inside buf (RING bytes).
        unsafe { self.buf.as_ptr().cast::<u8>().add(pos % RING).cast_mut() }
    }

    /// Operations queued and not replayed yet.
    pub fn pending(&self) -> bool {
        self.head.0.load(Ordering::Acquire) != self.tail.0.load(Ordering::Acquire)
    }

    fn is_killed(&self) -> bool {
        self.killed.0.load(Ordering::Acquire)
    }

    /// The producer side, None while another thread records on this context (an app calling the
    /// immediate context from two threads at once: that call takes the inline path).
    pub fn producer(&self, teb: u32) -> Option<Producer<'_>> {
        self.prod_lock
            .0
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .ok()
            .map(|_| Producer { q: self, teb })
    }

    /// Replays one queued operation on c (the caller holds the device lock). False: none left.
    fn replay_one(&self, c: &mut Imm, w: &mut World<'_>) -> bool {
        loop {
            let head = self.head.0.load(Ordering::Relaxed);
            if head == self.tail.0.load(Ordering::Acquire) {
                return false;
            }
            let p = self.at(head);
            // SAFETY: a published record starts at head (the producer wrote it before tail).
            let h = unsafe { std::ptr::read(p.cast::<Header>()) };
            let size = h.size as usize;
            let Some(run) = h.run else {
                self.head.0.store(head + size, Ordering::Release);
                continue;
            };
            // SAFETY: payload and len describe bytes of this record (push wrote them).
            let payload =
                unsafe { std::slice::from_raw_parts(p.add(h.payload as usize), h.len as usize) };
            w.teb32 = h.teb;
            // SAFETY: the closure at p + SLOT is run once, then the record is released.
            unsafe { run(p.add(SLOT), c, w, payload) };
            self.head.0.store(head + size, Ordering::Release);
            return true;
        }
    }

    /// Drops what is queued without running it (the immediate context is gone or the device was
    /// removed: the inline path would have refused those calls the same way).
    fn discard(&self) {
        loop {
            let head = self.head.0.load(Ordering::Relaxed);
            if head == self.tail.0.load(Ordering::Acquire) {
                return;
            }
            let p = self.at(head);
            // SAFETY: as in replay_one.
            let h = unsafe { std::ptr::read(p.cast::<Header>()) };
            if let Some(d) = h.drop {
                // SAFETY: as in replay_one; the closure is dropped instead of run.
                unsafe { d(p.add(SLOT)) };
            }
            self.head.0.store(head + h.size as usize, Ordering::Release);
        }
    }

    fn wake(&self) {
        self.wake_with(wake1());
    }

    /// once (VMMATE_D3D_CS_WAKE1): the first push to see the worker parked clears the flag, so a
    /// park costs one unpark; otherwise every push until the worker runs again unparks it.
    fn wake_with(&self, once: bool) {
        fence(Ordering::SeqCst);
        let parked = self.parked.0.load(Ordering::Relaxed) != 0
            && (!once || self.parked.0.swap(0, Ordering::Relaxed) != 0);
        if parked && let Some(t) = self.worker.get() {
            self.stats.wakes.fetch_add(1, Ordering::Relaxed);
            t.unpark();
        }
    }
}

/// The recording side of a [Queue], held for one call.
pub struct Producer<'q> {
    q: &'q Queue,
    /// The recording thread's TEB, carried to each op it queues.
    teb: u32,
}

impl Drop for Producer<'_> {
    fn drop(&mut self) {
        self.q.prod_lock.0.store(0, Ordering::Release);
    }
}

impl Producer<'_> {
    /// Queues op with len payload bytes that fill writes (fill's error: nothing is published).
    /// Ok(Err(op)): no room, op handed back (the caller takes the inline path).
    pub fn push<F, E>(
        &mut self,
        len: usize,
        fill: impl FnOnce(&mut [u8]) -> Result<(), E>,
        op: F,
    ) -> Result<Result<(), F>, E>
    where
        F: Replay,
    {
        const { assert!(align_of::<F>() <= 16) };
        let q = self.q;
        let round = |n: usize| n.div_ceil(SLOT) * SLOT;
        let payload = SLOT + size_of::<F>().div_ceil(16) * 16;
        let size = round(payload + len);
        if size > RING / 4 {
            return Ok(Err(op));
        }
        let tail = q.tail.0.load(Ordering::Relaxed);
        let off = tail % RING;
        let skip = if off + size > RING { RING - off } else { 0 };
        if tail + skip + size - q.head.0.load(Ordering::Acquire) > RING {
            q.stats.full.fetch_add(1, Ordering::Relaxed);
            return Ok(Err(op));
        }
        let at = tail + skip;
        let p = q.at(at);
        // SAFETY: [at, at + size) is free (checked against head) and ours until published.
        let data = unsafe { std::slice::from_raw_parts_mut(p.add(payload), len) };
        fill(data)?;
        if skip > 0 {
            // SAFETY: [tail, tail + skip) is free as well and holds at least one SLOT.
            unsafe {
                std::ptr::write(
                    q.at(tail).cast::<Header>(),
                    Header {
                        run: None,
                        drop: None,
                        size: skip as u32,
                        payload: 0,
                        len: 0,
                        teb: 0,
                    },
                )
            };
        }
        // SAFETY: p is 16-aligned (records are SLOT multiples from a 16-aligned buffer) and free.
        unsafe {
            std::ptr::write(
                p.cast::<Header>(),
                Header {
                    run: Some(run_op::<F>),
                    drop: Some(drop_op::<F>),
                    size: size as u32,
                    payload: payload as u32,
                    len: len as u32,
                    teb: self.teb,
                },
            );
            std::ptr::write(p.add(SLOT).cast::<F>(), op);
        }
        q.tail.0.store(at + size, Ordering::Release);
        q.stats.queued.fetch_add(1, Ordering::Relaxed);
        if !q.stats.by_method.is_empty() {
            let id = crate::calltls::CallTls::here().method.get();
            q.stats.by_method[slot(id)][0].fetch_add(1, Ordering::Relaxed);
        }
        q.wake();
        Ok(Ok(()))
    }

    /// The description of resource h for an update's plan, from the producer's cache (a resource's
    /// description never changes while its handle lives), else read under the lock. None: not a
    /// live resource of this device, a back buffer, or the lock is busy (the inline path decides).
    pub fn info(&mut self, h: Handle) -> Option<ResInfo> {
        // SAFETY: prod is the producer's (we hold prod_lock).
        let p = unsafe { &mut *self.q.prod.get() };
        p.lookups += 1;
        if p.lookups >= INFO_LOOKUPS || p.infos.len() >= INFO_MAX {
            p.infos.clear();
            p.lookups = 0;
        }
        if let Some(i) = p.infos.get(&h.0) {
            return Some(*i);
        }
        let tag = stats_due().map(|_| {
            let th = crate::calltls::CallTls::here();
            (th, th.method.replace(crate::calltls::LOOKUP))
        });
        let g = TABLE.try_lock(
            self.q.domain,
            Duration::from_nanos(u64::from(vmmate_d3d_w64abi::LOCK_SPIN_NS)),
        );
        if let Some((th, id)) = tag {
            th.method.set(id);
        }
        let mut g = g.ok()?;
        let (_, objs) = g.split();
        let i = xfer::resource_info(&objs, Some(h));
        if i.id == 0 || i.backbuffer {
            return None;
        }
        p.infos.insert(h.0, i);
        Some(i)
    }
}

/// The queue of device domain d, made on first use when the mode records; None: inline.
pub fn queue(d: &'static Domain) -> Option<&'static Queue> {
    let p = d.ext.load(Ordering::Acquire);
    if !p.is_null() {
        // SAFETY: ext only ever holds a leaked Queue (below).
        let q = unsafe { &*p.cast::<Queue>() };
        return (q.mode != Mode::Off).then_some(q);
    }
    let mode = mode();
    if mode == Mode::Off {
        return None;
    }
    crate::table::set_catch_up(catch_up);
    crate::table::set_kill_hook(on_kill);
    let q: &'static Queue = Box::leak(Box::new(Queue::new(d, mode)));
    let ours = std::ptr::from_ref(q).cast_mut().cast::<()>();
    if d.ext
        .compare_exchange(
            std::ptr::null_mut(),
            ours,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        // another thread made it first; ours stays unused (a few hundred KB, once)
        return queue(d);
    }
    if mode == Mode::Worker {
        let _ = std::thread::Builder::new()
            .name("vmmate-d3d-cs".into())
            .spawn(move || worker(q));
    }
    Some(q)
}

/// Runs f on the device's immediate context under g (the World a call gets), then destroys what
/// the replay let go. Discards the queue when the device was removed or has no immediate context.
fn with_imm(g: &mut Guard<'_>, q: &Queue, f: impl FnOnce(&mut Imm, &mut World<'_>)) {
    let (st, objs) = g.split();
    let DomainState::Device(st) = st else {
        q.discard();
        return;
    };
    if st.removed != 0 {
        q.discard();
        return;
    }
    let imm = st.immediate;
    let Some(mut w) = World::of(st, objs) else {
        q.discard();
        return;
    };
    let state = match w.objs.get_mut(imm, Kind::Context) {
        Some(Obj::Context(c)) => c.state.take(),
        _ => None,
    };
    let Some(mut state) = state else {
        q.discard();
        return;
    };
    if let State::Immediate(c) = &mut *state {
        f(c, &mut w);
    } else {
        q.discard();
    }
    w.wait = None;
    for h in std::mem::take(&mut w.dead) {
        world::destroy(&mut w, h);
    }
    if let Some(Obj::Context(c)) = w.objs.get_mut(imm, Kind::Context) {
        c.state = Some(state);
    }
}

/// Every lock take of a device but the worker's (table::set_catch_up): replays the queue first.
fn catch_up(g: &mut Guard<'_>) {
    let p = g.domain().ext.load(Ordering::Acquire);
    if p.is_null() {
        return;
    }
    // SAFETY: ext only ever holds a leaked Queue.
    let q = unsafe { &*p.cast::<Queue>() };
    if !q.pending() {
        return;
    }
    q.stats.catch_ups.fetch_add(1, Ordering::Relaxed);
    // a take outside a context call (device calls, Release to 0, Present) runs under the app's
    // FPCR: the replay gets the default one, as on the worker and in a context call (A' item 8)
    let _fp = crate::fpcr::Fpcr::enter();
    let mut n = 0u64;
    with_imm(g, q, |c, w| {
        while q.replay_one(c, w) {
            n += 1;
        }
    });
    q.stats.inline_ops.fetch_add(n, Ordering::Relaxed);
    if !q.stats.by_method.is_empty() {
        let e = &q.stats.by_method[slot(crate::calltls::CallTls::here().method.get())];
        e[1].fetch_add(1, Ordering::Relaxed);
        e[2].fetch_add(n, Ordering::Relaxed);
    }
}

/// Tests: at most n queued operations of h's device replayed under its lock, then let go: a
/// worker that stops for a spinner.
#[cfg(test)]
pub fn replay_some(h: Handle, mut n: usize) {
    let d = TABLE.peek(h).expect("live").domain;
    let q = queue(d).expect("a queue");
    let mut g = TABLE.try_lock_native(d).expect("the lock is free");
    with_imm(&mut g, q, |c, w| {
        while n > 0 && q.replay_one(c, w) {
            n -= 1;
        }
    });
}

/// Wakes a killed device's worker so it stops parking and exits at its next lock take
/// ([crate::table::set_kill_hook]).
fn on_kill(d: &'static Domain) {
    let p = d.ext.load(Ordering::Acquire);
    if p.is_null() {
        return;
    }
    // SAFETY: ext only ever holds a leaked Queue.
    let q = unsafe { &*p.cast::<Queue>() };
    q.killed.0.store(true, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    if let Some(t) = q.worker.get() {
        t.unpark();
    }
}

thread_local! {
    static IS_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Whether the calling thread is a CS worker (tests).
pub fn on_worker() -> bool {
    IS_WORKER.with(Cell::get)
}

#[cfg(target_os = "macos")]
fn set_qos() {
    unsafe extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: plain libSystem call on the calling thread.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) };
}

#[cfg(not(target_os = "macos"))]
fn set_qos() {}

/// The FPCR every call runs with (the IEEE default, A' item 11): the worker's own.
#[cfg(target_arch = "aarch64")]
fn default_fpcr() {
    // SAFETY: writes this thread's FPCR to 0 (round to nearest, no traps, no flush).
    unsafe { std::arch::asm!("msr fpcr, xzr", options(nomem, nostack)) };
}

#[cfg(not(target_arch = "aarch64"))]
fn default_fpcr() {}

/// VMMATE_BOUNDARY_STATS / VMMATE_D3D_PROFILE are set (the queue's stats lines print).
pub(crate) fn stats_on() -> bool {
    stats_due().is_some()
}

fn stats_due() -> Option<Duration> {
    static S: OnceLock<Option<Duration>> = OnceLock::new();
    *S.get_or_init(|| {
        let on = |k: &str| std::env::var(k).is_ok_and(|v| !v.is_empty() && v != "0");
        (on("VMMATE_BOUNDARY_STATS") || on("VMMATE_D3D_PROFILE")).then(|| Duration::from_secs(10))
    })
}

fn print_stats(q: &Queue) {
    let s = &q.stats;
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let (spin, _, spin_us) = spin_mode();
    eprintln!(
        "vmmate-d3d: offthread switches wake1={} park={} spin={} spin_us={} armed={}",
        u8::from(wake1()),
        u8::from(crate::table::cs_park()),
        spin,
        spin_us,
        l(&s.armed)
    );
    eprintln!(
        "vmmate-d3d: offthread queued={} worker_ops={} inline_ops={} catch_ups={} full={} wakes={} parks={} yields={}",
        l(&s.queued),
        l(&s.worker_ops),
        l(&s.inline_ops),
        l(&s.catch_ups),
        l(&s.full),
        l(&s.wakes),
        l(&s.parks),
        l(&s.yields)
    );
    let b = &crate::table::BEHIND;
    eprintln!(
        "vmmate-d3d: offthread worker_spin_us={} locked_waits={} locked_naps={} behind_worker takes={} wait_us={} naps={} (process)",
        l(&s.spin_ns) / 1000,
        l(&s.locked_waits),
        l(&s.locked_naps),
        l(&b[0]),
        l(&b[1]) / 1000,
        l(&b[2])
    );
    let c = &crate::guest::COPIES;
    eprintln!(
        "vmmate-d3d: offthread guest copy_in={} in_bytes={} copy_out={} out_bytes={} (process)",
        l(&c[0]),
        l(&c[1]),
        l(&c[2]),
        l(&c[3])
    );
    let rows: Vec<(usize, [u64; 3])> = s
        .by_method
        .iter()
        .map(|e| e.each_ref().map(l))
        .enumerate()
        .filter(|(_, e)| e.iter().any(|&n| n != 0))
        .collect();
    let top = |key: fn(&[u64; 3]) -> u64, n: usize, show: fn(&[u64; 3]) -> String| {
        let mut r: Vec<&(usize, [u64; 3])> = rows.iter().filter(|(_, e)| key(e) != 0).collect();
        r.sort_unstable_by_key(|(_, e)| std::cmp::Reverse(key(e)));
        r.iter()
            .take(n)
            .map(|(i, e)| format!("{}={}", slot_name(*i), show(e)))
            .collect::<Vec<_>>()
            .join(" ")
    };
    eprintln!(
        "vmmate-d3d: offthread queued_by {}",
        top(|e| e[0], 16, |e| e[0].to_string())
    );
    eprintln!(
        "vmmate-d3d: offthread catch_up_by method=catch_ups/inline_ops {}",
        top(|e| e[2], 12, |e| format!("{}/{}", e[1], e[2]))
    );
}

/// Tests: override for [wake1] (starts true, the shipping default).
#[cfg(test)]
pub static WAKE1_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

#[cfg(test)]
pub static ARM_DELAY_Q: AtomicUsize = AtomicUsize::new(0);

#[cfg(test)]
pub static ARM_DELAY_US: AtomicU64 = AtomicU64::new(0);

/// VMMATE_D3D_CS_WAKE1 parser: default on, exact `0` off.
pub(super) fn wake1_from(v: Option<&str>) -> bool {
    v != Some("0")
}

/// VMMATE_D3D_CS_WAKE1 (default on since V989E; `0` off): one unpark per worker park.
fn wake1() -> bool {
    #[cfg(test)]
    {
        WAKE1_TEST.load(Ordering::Relaxed)
    }
    #[cfg(not(test))]
    {
        static S: OnceLock<bool> = OnceLock::new();
        *S.get_or_init(|| wake1_from(std::env::var("VMMATE_D3D_CS_WAKE1").ok().as_deref()))
    }
}

#[cfg(test)]
impl Queue {
    /// Tests: the unparks n pushes against a parked worker (this thread) cost, and whether the
    /// flag is still set after them.
    pub fn wakes_while_parked(&self, once: bool, n: usize) -> (u64, bool) {
        let _ = self.worker.set(std::thread::current());
        self.parked.0.store(1, Ordering::SeqCst);
        let w0 = self.stats.wakes.load(Ordering::Relaxed);
        for _ in 0..n {
            self.wake_with(once);
        }
        let w = self.stats.wakes.load(Ordering::Relaxed) - w0;
        let still = self.parked.0.swap(0, Ordering::SeqCst) != 0;
        (w, still)
    }
}

/// The worker: replays the queue under the lock taken [crate::table::NATIVE_HELD], one operation
/// at a time, letting go while anybody spins for the lock; spins briefly on an empty queue, then
/// parks until the producer wakes it. Ends when its device is destroyed.
fn worker(q: &'static Queue) {
    IS_WORKER.with(|w| w.set(true));
    // before the first park: a producer that sees parked set always finds the thread to unpark
    let _ = q.worker.set(std::thread::current());
    set_qos();
    default_fpcr();
    let mut last = Instant::now();
    loop {
        if let Some(every) = stats_due()
            && last.elapsed() >= every
        {
            print_stats(q);
            last = Instant::now();
        }
        if !q.pending() && !q.is_killed() {
            let t0 = Instant::now();
            match spin_mode() {
                (Spin::Old, _, _) => {
                    while !q.pending() && !q.is_killed() && t0.elapsed() < SPIN {
                        std::hint::spin_loop();
                    }
                }
                (Spin::Short, budget, _) => {
                    let end = timer::now().wrapping_add(budget);
                    while !q.pending()
                        && !q.is_killed()
                        && (timer::now().wrapping_sub(end) as i64) < 0
                    {
                        std::hint::spin_loop();
                    }
                }
            }
            if stats_due().is_some() {
                q.stats
                    .spin_ns
                    .fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            if !q.pending() && !q.is_killed() {
                q.parked.0.store(1, Ordering::SeqCst);
                fence(Ordering::SeqCst);
                q.stats.armed.fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                {
                    fence(Ordering::SeqCst);
                    let us = ARM_DELAY_US.load(Ordering::SeqCst);
                    if us != 0
                        && ARM_DELAY_Q.load(Ordering::Relaxed) == std::ptr::from_ref(q) as usize
                    {
                        std::thread::sleep(Duration::from_micros(us));
                    }
                }
                if !q.pending() && !q.is_killed() {
                    q.stats.parks.fetch_add(1, Ordering::Relaxed);
                    std::thread::park_timeout(if crate::table::cs_park() {
                        PARK_IDLE
                    } else {
                        PARK
                    });
                }
                q.parked.0.store(0, Ordering::SeqCst);
                if !q.pending() && !q.is_killed() {
                    let Some(mut g) = TABLE.try_lock_native(q.domain) else {
                        continue;
                    };
                    if matches!(g.state(), DomainState::Dead) {
                        q.discard();
                        drop(g);
                        q.stats.exits.fetch_add(1, Ordering::Release);
                        return;
                    }
                    continue;
                }
            }
        }
        let Some(mut g) = TABLE.try_lock_native(q.domain).or_else(|| locked_wait(q)) else {
            continue;
        };
        if matches!(g.state(), DomainState::Dead) {
            q.discard();
            drop(g);
            q.stats.exits.fetch_add(1, Ordering::Release);
            return;
        }
        let mut n = 0u64;
        with_imm(&mut g, q, |c, w| {
            while q.domain.spinners() == 0 && q.replay_one(c, w) {
                n += 1;
            }
        });
        q.stats.worker_ops.fetch_add(n, Ordering::Relaxed);
        drop(g);
        // a Present's kick is never queued; this is the backstop for one a replay deferred
        if let Some(k) = crate::exec::take_kick(crate::calltls::CallTls::here()) {
            k.native();
        }
        if q.domain.spinners() != 0 {
            q.stats.yields.fetch_add(1, Ordering::Relaxed);
            match spin_mode() {
                (Spin::Old, _, _) => {
                    let t0 = Instant::now();
                    while q.domain.spinners() != 0 && t0.elapsed() < SPIN {
                        std::hint::spin_loop();
                    }
                }
                (_, budget, _) => {
                    let end = timer::now().wrapping_add(budget);
                    while q.domain.spinners() != 0 && (timer::now().wrapping_sub(end) as i64) < 0 {
                        std::hint::spin_loop();
                    }
                }
            }
        }
    }
}

/// The worker found its device's lock held by a guest thread: Old spins once more; the other
/// modes spin up to their budget for it, then nap [LOCKED_NAP_NS] on the word (the holder replays
/// the queue itself in its catch-up meanwhile) and give the loop a second try.
fn locked_wait(q: &'static Queue) -> Option<Guard<'static>> {
    let (mode, budget, _) = spin_mode();
    if mode == Spin::Old && !q.is_killed() {
        std::hint::spin_loop();
        return None;
    }
    q.stats.locked_waits.fetch_add(1, Ordering::Relaxed);
    let end = timer::now().wrapping_add(budget);
    while (timer::now().wrapping_sub(end) as i64) < 0 {
        std::hint::spin_loop();
        if let Some(g) = TABLE.try_lock_native(q.domain) {
            return Some(g);
        }
    }
    q.stats.locked_naps.fetch_add(1, Ordering::Relaxed);
    crate::table::nap_on_word(q.domain, LOCKED_NAP_NS);
    TABLE.try_lock_native(q.domain)
}
