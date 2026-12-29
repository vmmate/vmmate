//! Compile lookahead, the executor's side (`VMMATE_COMPILE_LOOKAHEAD=1`, docs/designs/compile-lookahead.md).
//!
//! The ring is in order, so the executor cannot encode past a draw whose pipeline is missing. But
//! while it builds one, the commands that need the next ones are already in the ring. At a first
//! use that misses the cache, after a slow first use, and at the start of a drain shortly after a
//! miss, the executor walks the records ahead of it ([`PeekRing`], no execution, no GPU work),
//! keeps the few bindings a pipeline key reads (`vmmate_gpucmd::lookahead::Scan`), resolves each
//! queued draw's ids against its own objects and queues the missing pipelines on the prewarm
//! workers through `Executor::queue_pipeline_build` (single flight: the draw takes the finished
//! build, waits for the running one, or builds an unstarted one itself).
//!
//! Everything read from the ring here is a hint: the consumer still validates and decodes every
//! record itself, and a wrong prediction costs one worker build of a pipeline no draw takes. A
//! scan is bounded ([`MAX_RECORDS`] records, payloads of at most [`MAX_PAYLOAD`] bytes copied,
//! `pipeline::MAX_AHEAD` builds ahead) and never waits: shaders are looked at with `try_get` only.
//! Nothing here runs on a draw that hits the pipeline cache.
//!
//! The `lookahead:` line is printed by every executor, with the switch on or off ([`line`]).

use crate::pipeline::{self, COLOR_SLOTS, Key, KeyParts};
use crate::prewarm::{Origin, PipelineBuild, Stage};
use crate::startup::Why;
use crate::{ExecError, Executor, Object};
use std::collections::VecDeque;
use std::time::{Duration, Instant};
use vmmate_gpucmd::Any;
use vmmate_gpucmd::cmd::{Cmd, ShaderStage, ViewKind, op};
use vmmate_gpucmd::coldcompile;
use vmmate_gpucmd::lookahead::{Candidate, Found, Live, Scan, changes_objects, created_ids};
use vmmate_gpucmd::ring::{PeekRecord, PeekRing};

/// Most ring records one scan walks.
pub(crate) const MAX_RECORDS: usize = 16384;
/// Largest payload a scan copies out of the ring (the state commands it decodes are tens of
/// bytes; a larger record of one of their opcodes is skipped like any other).
pub(crate) const MAX_PAYLOAD: usize = 1024;
/// Drains that start with a scan after a first use missed the cache.
const ARMED_DRAINS: u8 = 8;
/// A first use this slow (microseconds) is followed by a scan: the producer wrote more meanwhile.
pub(crate) const SLOW_FIRST_USE_US: u64 = 2000;
/// Shortest time between two `lookahead:` lines printed at presents.
const TICK: Duration = Duration::from_secs(10);
/// Largest value the line prints (12 digits), so the line is one write at any value.
const MAX_PRINTED: u64 = 999_999_999_999;
/// Create-ahead (`VMMATE_CREATE_AHEAD=1`): most creates one scan runs, most payload bytes it copies
/// for creates and destroys (the first record always fits), and the time after its first create
/// past which it runs no more, so a draw the executor is blocked on waits at most about that long.
const MAX_AHEAD_CREATES: u32 = 32;
const MAX_AHEAD_BYTES: usize = 4 << 20;
const MAX_AHEAD_TIME: Duration = Duration::from_millis(1);
/// Most creates run ahead the executor has not taken ([`Lookahead::ran`]).
const MAX_RAN: usize = 256;
/// Most ids one window tracks ([`Lookahead::named`]); one more stops create-ahead.
const MAX_NAMED: usize = 256;

/// The scans' own counters (the executor's thread only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Counts {
    scans: u64,
    records: u64,
    draws: u64,
    computes: u64,
    known: u64,
    unresolved: u64,
    unsupported: u64,
    restarts: u64,
    ahead_creates: u64,
    ahead_create_stops: u64,
}

/// The `lookahead:` line's values (`Executor::lookahead_totals`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Totals {
    pub scans: u64,
    pub records: u64,
    pub draws: u64,
    pub started: u64,
    pub ready: u64,
    pub waited: u64,
    pub taken_over: u64,
    pub wasted: u64,
    pub failures: u64,
    pub known: u64,
    pub unresolved: u64,
    pub unsupported: u64,
    pub restarts: u64,
    pub ahead_creates: u64,
    pub ahead_create_stops: u64,
    pub exec_builds: u64,
    pub exec_build_us: u64,
    pub max_build_us: u64,
    pub max_wait_us: u64,
    pub workers: u64,
}

/// The `lookahead:` line (key order is fixed: scripts read it by key). `scans` lookahead scans;
/// `records` ring records walked; `draws` distinct queued draw states resolved; `started` compiles
/// started ahead (pipelines and compute pipelines); `ready` / `waited` / `taken_over` first uses that
/// found their lookahead pipeline finished, waited for it, or built it before a worker started;
/// `wasted` lookahead compiles no draw used so far; `failures` of those, the ones a first use found
/// failed on their worker; `known` candidates already built or with a job; `unresolved` /
/// `unsupported` candidates without a job, each counted once per ring position; `restarts` scans
/// that started over; `ahead_creates` creates run ahead of the executor (`VMMATE_CREATE_AHEAD=1`);
/// `ahead_create_stops` windows where create-ahead stopped before a create it could not run;
/// `exec_builds` first uses with no job at all; `exec_build_ms` the executor's
/// total first-use time; `max_build_ms` its longest single first-use build; `max_wait_ms` its
/// longest single wait for a worker's build; `workers` prewarm threads. The last five are live
/// with the switch off. Whole (one write) at any value: every value prints up to [`MAX_PRINTED`].
pub(crate) fn line(t: &Totals, why: Why, on: bool) -> String {
    let n = |v: u64| v.min(MAX_PRINTED);
    format!(
        "vmmate-gpu: lookahead: v1 why={} scans={} records={} draws={} started={} ready={} \
         waited={} taken_over={} wasted={} failures={} known={} unresolved={} unsupported={} \
         restarts={} ahead_creates={} ahead_create_stops={} exec_builds={} exec_build_ms={} \
         max_build_ms={} max_wait_ms={} workers={} mode={}",
        why.name(),
        n(t.scans),
        n(t.records),
        n(t.draws),
        n(t.started),
        n(t.ready),
        n(t.waited),
        n(t.taken_over),
        n(t.wasted),
        n(t.failures),
        n(t.known),
        n(t.unresolved),
        n(t.unsupported),
        n(t.restarts),
        n(t.ahead_creates),
        n(t.ahead_create_stops),
        n(t.exec_builds),
        n(t.exec_build_us / 1000),
        n(t.max_build_us / 1000),
        n(t.max_wait_us / 1000),
        n(t.workers),
        if on { "on" } else { "off" },
    )
}

/// Whether a present prints the line: a value changed since the last print, [`TICK`] ago or more.
fn tick_due<T: PartialEq>(printed: &T, now: &T, since: Duration) -> bool {
    printed != now && since >= TICK
}

/// Whether a scan starts over at the executor's position instead of continuing at its cursor: no
/// window yet; the cursor is outside `[at, end]` (the executor overtook it, or this is another
/// ring); or the executor has taken the create or destroy record an unresolved candidate came
/// after (`restart_after`, the position after that record), so the object exists now.
fn starts_over(cursor: Option<u64>, (at, end): (u64, u64), restart_after: Option<u64>) -> bool {
    cursor.is_none_or(|c| c < at || c > end) || restart_after.is_some_and(|p| at >= p)
}

/// A scan stops before a record that can yield a candidate while no job can be queued, so the
/// candidate is not lost (the next scan continues at that record).
fn yields(opcode: u16) -> bool {
    matches!(
        opcode,
        op::DRAW
            | op::DRAW_INDEXED
            | op::DRAW_INDIRECT
            | op::DRAW_INDEXED_INDIRECT
            | op::DRAW_AUTO
            | op::SET_COMPUTE_SHADER
    )
}

/// One executor's lookahead state. Its thread only; the shared words it reads are the ring's
/// cursors.
pub(crate) struct Lookahead {
    pub on: bool,
    /// The ring being drained (set for the length of `Executor::drain_heap`).
    ring: Option<Peek>,
    /// The shadow of the queued commands (made when the switch goes on).
    scan: Option<Box<Scan>>,
    /// Where the next scan continues (None: no window yet).
    cursor: Option<u64>,
    /// Payloads are decoded from this private copy, never from the ring.
    scratch: Vec<u8>,
    /// The ids the executor last executed, where a scan starts (it may start in a pass).
    pub live: Live,
    /// Drains left that start with a scan.
    armed: u8,
    /// The position after the last create or destroy record the scan walked in this window.
    last_change: Option<u64>,
    /// The position after the create or destroy record the first unresolved candidate of this
    /// window came after ([`starts_over`]).
    restart_after: Option<u64>,
    /// The furthest position a scan has walked to in this ring: a scan that started over walks
    /// records again, and their unresolved and unsupported candidates are counted once.
    walked_to: u64,
    /// The ring drained last ([`PeekRing::id`]) and the position its drain ended at: a drain of
    /// another ring, or of one whose position went back (re-initialised), starts a new window.
    ring_id: usize,
    drained_to: u64,
    /// Set by such a drain: the next scan drops the tracked builds' positions.
    other_ring: bool,
    /// `VMMATE_CREATE_AHEAD=1` with the lookahead on.
    pub create_ahead: bool,
    /// The upload heap of the drain (as `ring`), which creates run ahead read their data from.
    heap: Option<HeapParts>,
    /// The creates run ahead that the executor has not taken yet, in ring order.
    pub ran: VecDeque<Ran>,
    /// The position after the last create run ahead: every state create up to it in this window
    /// ran (they are a gap-free prefix in ring order).
    done_to: u64,
    /// The ids the DESTROY records and the creates not run ahead walked in this window name, with
    /// the position after each record.
    named: Vec<(u64, u32)>,
    /// Create-ahead stopped in this window (until the scan starts over).
    ahead_stopped: bool,
    counts: Counts,
    /// The last line printed and when (the executor's start before the first), and the
    /// `cold-compile:` line printed with it.
    printed: Totals,
    printed_at: Instant,
    cold_printed: coldcompile::Totals,
    cold_printed_at: Instant,
    /// The executor's cold phase (`VMMATE_COLD_COMPILE=1`, docs/designs/cold-compile.md).
    cold_phase: coldcompile::ColdPhase,
}

/// The handle in an executor that may move between threads between drains: it is set at a
/// drain's start from that drain's consumer and cleared at its end.
struct Peek(PeekRing);

// SAFETY: a PeekRing is a pointer and a length; it is only used inside the drain that set it, on
// the thread driving that drain's consumer (`Consumer::peek_ring`'s contract), and is None
// between drains.
unsafe impl Send for Peek {}

/// The address and length of a drain's upload heap (`Heap::parts`).
#[derive(Clone, Copy)]
struct HeapParts(*const u8, usize);

// SAFETY: as `Peek`: set at a drain's start, cleared at its end, used on the drain's thread only.
unsafe impl Send for HeapParts {}

/// A create the lookahead ran ahead of the executor: its record's position, opcode and id, and the
/// create's result, which the in-order pass takes at that record instead of creating again
/// (`Executor::drain_heap`).
pub(crate) struct Ran {
    pub at: u64,
    opcode: u16,
    id: u32,
    result: Result<(), ExecError>,
}

/// What [`Lookahead::walk`] makes of a record: a step, or a state create to run now.
enum Walk<'s> {
    Step(Step),
    Run(Cmd<'s>, u32),
}

/// What a scan does at a create or destroy record with create-ahead on.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    /// The create ran (now or in an earlier scan of this window).
    Ran,
    /// Walked: a view create or a destroy.
    Walked,
    /// Create-ahead stops for this window.
    Stop,
    /// The scan ends before this record (a cap): the next scan continues at it.
    Pause,
}

/// A scan's create-ahead budget, and the executor's position when it started.
#[derive(Default)]
struct Budget {
    at: u64,
    creates: u32,
    bytes: usize,
    first: Option<Instant>,
}

/// The state creates create-ahead runs: what a pipeline key reads, created by host code alone.
fn runs_ahead(opcode: u16) -> bool {
    matches!(
        opcode,
        op::CREATE_SHADER
            | op::CREATE_INPUT_LAYOUT
            | op::CREATE_BLEND_STATE
            | op::CREATE_RASTERIZER_STATE
            | op::CREATE_DEPTH_STENCIL_STATE
    )
}

/// The id a state create or a DESTROY names.
fn object_id(cmd: &Cmd<'_>) -> Option<u32> {
    match *cmd {
        Cmd::CreateShader { id, .. }
        | Cmd::CreateInputLayout { id, .. }
        | Cmd::CreateBlendState { id, .. }
        | Cmd::CreateRasterizerState { id, .. }
        | Cmd::CreateDepthStencilState { id, .. }
        | Cmd::Destroy { id } => Some(id),
        _ => None,
    }
}

impl Lookahead {
    pub(crate) fn new(on: bool, dynamic_strides: bool, now: Instant) -> Lookahead {
        Lookahead {
            on,
            ring: None,
            scan: on.then(|| Box::new(Scan::new(dynamic_strides))),
            cursor: None,
            scratch: Vec::new(),
            live: Live::default(),
            armed: 0,
            last_change: None,
            restart_after: None,
            walked_to: 0,
            ring_id: 0,
            drained_to: 0,
            other_ring: false,
            create_ahead: on && crate::prewarm::create_ahead_enabled(),
            heap: None,
            ran: VecDeque::new(),
            done_to: 0,
            named: Vec::new(),
            ahead_stopped: false,
            counts: Counts::default(),
            printed: Totals::default(),
            printed_at: now,
            cold_printed: coldcompile::Totals::default(),
            cold_printed_at: now,
            cold_phase: coldcompile::ColdPhase::default(),
        }
    }

    /// A drain starts on `ring` at position `at` with `heap` (`Heap::parts`). True: it starts
    /// with a scan (a first use missed the cache in one of the last [`ARMED_DRAINS`] drains).
    /// An error: another ring, or this one re-initialised, while creates run ahead wait to be
    /// taken; their objects exist and their records never come (one executor drains one ring,
    /// and every drain takes every committed record, so the ring is broken).
    pub(crate) fn begin_drain(
        &mut self,
        ring: PeekRing,
        heap: (*const u8, usize),
        at: u64,
    ) -> Result<bool, vmmate_gpucmd::ring::RingError> {
        if ring.id() != self.ring_id || at < self.drained_to {
            if !self.ran.is_empty() {
                return Err(vmmate_gpucmd::ring::RingError::BadCursor);
            }
            // positions of another ring, or of this one before a re-init, are not comparable
            self.ring_id = ring.id();
            self.cursor = None;
            self.walked_to = at;
            self.other_ring = true;
            self.ran.clear();
            self.done_to = 0;
        }
        self.ring = Some(Peek(ring));
        if self.create_ahead {
            self.heap = Some(HeapParts(heap.0, heap.1));
            if self.ran.capacity() == 0 {
                self.ran.reserve_exact(MAX_RAN);
                self.named.reserve_exact(MAX_NAMED);
            }
        }
        Ok(self.take_armed())
    }

    /// What create-ahead does at a create or destroy record (`Executor::create_ahead`). Creates run
    /// as a gap-free prefix of the window in ring order, so shader indices and layout serials are
    /// the in-order ones: a state create at or before `done_to` ran in an earlier scan. Stops for
    /// the window: a state create while `inert` (startup pipelines on: their pairing reads the
    /// executor's state at each create), one whose id is `live` or named in the window by a
    /// DESTROY or by a create not run ahead (resources, views, samplers, heaps, imports: their ids
    /// are read from the payload's first bytes only), a stream-output create (it takes shader
    /// indices), a record that does not decode, more than [`MAX_NAMED`] ids. Pauses (the scan ends
    /// before the record): [`MAX_AHEAD_CREATES`], [`MAX_AHEAD_BYTES`], [`MAX_AHEAD_TIME`] after the
    /// scan's first create, [`MAX_RAN`] queued.
    ///
    /// When `rec.opcode == op::DESTROY` decodes cleanly, the second tuple element carries
    /// `Some(id)` (even if `MAX_NAMED` stops create-ahead) so `scan_ahead` can feed `scan`
    /// without decoding twice.
    fn walk_step<'s>(
        &mut self,
        ring: &PeekRing,
        rec: &PeekRecord,
        scratch: &'s mut Vec<u8>,
        b: &mut Budget,
        inert: bool,
        live: &dyn Fn(u32) -> bool,
    ) -> (Walk<'s>, Option<u32>) {
        let state = runs_ahead(rec.opcode);
        if state && rec.next <= self.done_to {
            return (Walk::Step(Step::Ran), None);
        }
        if state && inert {
            return (Walk::Step(self.stop_ahead(rec.next)), None);
        }
        if rec.opcode == op::CREATE_STREAM_OUTPUT {
            return (Walk::Step(self.stop_ahead(rec.next)), None);
        }
        if !state && rec.opcode != op::DESTROY {
            for id in created_ids(rec.opcode, ring.payload_head(rec))
                .into_iter()
                .flatten()
            {
                if !self.name(rec.next, id, b.at) {
                    return (Walk::Step(self.stop_ahead(rec.next)), None);
                }
            }
            return (Walk::Step(Step::Walked), None);
        }
        if state
            && (b.creates == MAX_AHEAD_CREATES
                || self.ran.len() == MAX_RAN
                || (b.bytes > 0 && b.bytes + rec.payload_len() > MAX_AHEAD_BYTES)
                || b.first.is_some_and(|t| t.elapsed() >= MAX_AHEAD_TIME))
        {
            return (Walk::Step(Step::Pause), None);
        }
        b.bytes += rec.payload_len();
        // Every opcode reaching here is either one of the 5 Core `runs_ahead` state creates or
        // Core `op::DESTROY`, so decode via `Cmd::decode` directly.
        let cmd = match Cmd::decode(rec.opcode, rec.flags, ring.payload(rec, scratch)) {
            Ok(c) => c,
            Err(_) => return (Walk::Step(self.stop_ahead(rec.next)), None),
        };
        let Some(id) = object_id(&cmd) else {
            return (Walk::Step(self.stop_ahead(rec.next)), None);
        };
        if !state {
            if !self.name(rec.next, id, b.at) {
                return (Walk::Step(self.stop_ahead(rec.next)), Some(id));
            }
            return (Walk::Step(Step::Walked), Some(id));
        }
        // (ids whose records the executor has taken, before `b.at`, are covered by `live`)
        if live(id) || self.named.iter().any(|&(next, d)| d == id && next > b.at) {
            return (Walk::Step(self.stop_ahead(rec.next)), None);
        }
        (Walk::Run(cmd, id), None)
    }

    #[cfg(test)]
    fn walk<'s>(
        &mut self,
        ring: &PeekRing,
        rec: &PeekRecord,
        scratch: &'s mut Vec<u8>,
        b: &mut Budget,
        inert: bool,
        live: &dyn Fn(u32) -> bool,
    ) -> Walk<'s> {
        self.walk_step(ring, rec, scratch, b, inert, live).0
    }

    /// Records that the record ending at `next` names `id`; false when [`MAX_NAMED`] ids after
    /// `at` are tracked already.
    fn name(&mut self, next: u64, id: u32, at: u64) -> bool {
        if self.named.len() == MAX_NAMED {
            self.named.retain(|&(n, _)| n > at);
        }
        if self.named.len() == MAX_NAMED {
            return false;
        }
        self.named.push((next, id));
        true
    }

    /// Create-ahead stops for this window at the record that ends at `next`; the scan starts over
    /// once the executor took it (or earlier, at a restart point set before).
    fn stop_ahead(&mut self, next: u64) -> Step {
        self.counts.ahead_create_stops += 1;
        self.ahead_stopped = true;
        self.restart_after = Some(self.restart_after.map_or(next, |p| p.min(next)));
        Step::Stop
    }

    fn take_armed(&mut self) -> bool {
        if self.armed == 0 {
            return false;
        }
        self.armed -= 1;
        true
    }

    /// Create-ahead turns on (a test knob): no window yet and nothing run ahead in it.
    pub(crate) fn restart_ahead(&mut self) {
        self.cursor = None;
        self.done_to = 0;
    }

    /// The drain ends at position `at`.
    pub(crate) fn end_drain(&mut self, at: u64) {
        self.ring = None;
        self.heap = None;
        self.drained_to = at;
    }

    /// The record taken in order at position `at` may be a create run ahead (`ran`'s front is at
    /// or before `at`): its result, or None when it is not the record that ran (the producer
    /// changed a committed record: the ring is broken).
    pub(crate) fn take_ran(&mut self, at: u64, cmd: &Any<'_>) -> Option<Result<(), ExecError>> {
        let r = self.ran.pop_front()?;
        let Any::Core(c) = cmd else {
            return None;
        };
        (r.at == at && r.opcode == c.opcode() && object_id(c) == Some(r.id)).then_some(r.result)
    }

    /// A first use missed the pipeline cache.
    pub(crate) fn missed(&mut self) {
        self.armed = ARMED_DRAINS;
    }

    /// A candidate that names an object the executor does not have (yet): the scan starts over
    /// once the executor is past the last create or destroy record before it. `first`: its
    /// record is walked for the first time ([`Lookahead::first_walk`]), so it is counted.
    fn unresolved(&mut self, first: bool) {
        self.counts.unresolved += u64::from(first);
        if self.restart_after.is_none() {
            self.restart_after = self.last_change;
        }
    }
}

impl Lookahead {
    /// Whether the record that ends at `next` is walked for the first time in this ring.
    fn first_walk(&self, next: u64) -> bool {
        next > self.walked_to
    }
}

/// What a queued draw's ids resolve to.
enum Resolved {
    Build(Box<PipelineBuild>),
    /// An id the executor does not have: created later in the window, or never.
    Unresolved,
    /// Resolved, and no pipeline is built ahead for it: a draw that fails or exits early (a wrong
    /// kind of object, attachments that do not go together, a sample mask without any sample, a
    /// patch list without tessellation shaders or the reverse), a mesh shader, a stream-output
    /// object, geometry or tessellation shaders not translated yet.
    Unsupported,
}

impl Executor {
    /// Test knob: the compile lookahead (`VMMATE_COMPILE_LOOKAHEAD`) from now on.
    pub(crate) fn switch_lookahead(&mut self, on: bool) {
        let (totals, at) = (self.lookahead.printed, self.lookahead.printed_at);
        let cold = (
            self.lookahead.cold_printed,
            self.lookahead.cold_printed_at,
            self.lookahead.cold_phase,
        );
        // creates run ahead stay to be taken in order
        let ran = std::mem::take(&mut self.lookahead.ran);
        let l = &self.lookahead;
        let (ring_id, drained_to, done_to) = (l.ring_id, l.drained_to, l.done_to);
        self.lookahead = Lookahead::new(on, self.bind.dynamic_strides, at);
        self.lookahead.printed = totals;
        (
            self.lookahead.cold_printed,
            self.lookahead.cold_printed_at,
            self.lookahead.cold_phase,
        ) = cold;
        self.lookahead.ran = ran;
        let l = &mut self.lookahead;
        (l.ring_id, l.drained_to, l.done_to) = (ring_id, drained_to, done_to);
    }

    /// The `lookahead:` line's values now (plain reads, no walk: `Executor::stats` runs on the
    /// display's real-time path).
    pub(crate) fn lookahead_totals(&self) -> Totals {
        let (c, a) = (&self.lookahead.counts, &self.pipelines.ahead);
        Totals {
            scans: c.scans,
            records: c.records,
            draws: c.draws,
            started: a.started + c.computes,
            ready: a.ready,
            waited: a.waited,
            taken_over: a.taken_over,
            wasted: a.wasted(),
            failures: a.failures,
            known: c.known,
            unresolved: c.unresolved,
            unsupported: c.unsupported,
            restarts: c.restarts,
            ahead_creates: c.ahead_creates,
            ahead_create_stops: c.ahead_create_stops,
            exec_builds: self.pipelines.exec_builds,
            exec_build_us: self.pipelines.build_us,
            max_build_us: self.pipelines.max_build_us,
            max_wait_us: self.pipelines.max_wait_us,
            workers: self.prewarm.as_ref().map_or(0, |p| p.workers() as u64),
        }
    }

    /// The `cold-compile:` line's totals (docs/designs/cold-compile.md): the shader cache's library
    /// counts and the prewarm's library-lane counts.
    pub(crate) fn cold_totals(&self) -> coldcompile::Totals {
        let mut t = self.shaders.cold_totals();
        if let Some(p) = &self.prewarm {
            [
                t.lib_jobs,
                t.lib_in_phase,
                t.lib_built,
                t.lib_skipped,
                t.lib_dropped,
                t.lib_pending,
                t.busy_lib,
            ] = p.lib_counts();
        }
        t.phase_us = self.lookahead.cold_phase.ended_after_us().unwrap_or(0);
        t
    }

    /// Whether create-time compiles go on the library lane (the switch, or the test knob).
    fn cold_on(&self) -> bool {
        self.prewarm.as_ref().map_or(
            crate::prewarm::cold_enabled(),
            crate::prewarm::Prewarm::cold,
        )
    }

    /// A shader create (in order or run ahead): the cold phase goes on while they come.
    /// The cap is checked here too, for an executor that never presents.
    pub(crate) fn cold_create(&mut self) {
        let cap = coldcompile::CAP_MS * 1000;
        if self.cold_on()
            && self
                .lookahead
                .cold_phase
                .create(crate::shader::now_us(), cap)
            && let Some(p) = self.prewarm.as_mut()
        {
            p.end_cold();
        }
    }

    /// A present: ends the cold phase once no shader was created for the quiet period (or at its
    /// cap); the clock is read only while the phase lasts.
    fn cold_present(&mut self) {
        let phase = &mut self.lookahead.cold_phase;
        if phase.ended() || !phase.started() {
            return;
        }
        let quiet = crate::prewarm::cold_quiet_ms() * 1000;
        if phase.present(crate::shader::now_us(), quiet, coldcompile::CAP_MS * 1000)
            && let Some(p) = self.prewarm.as_mut()
        {
            p.end_cold();
        }
    }

    /// Prints the `cold-compile:` line, one whole write.
    fn print_cold(&mut self, why: Why) {
        let cold = self.cold_totals();
        let on = self.cold_on();
        crate::startup::print(&coldcompile::line(&cold, why.name(), on));
        self.lookahead.cold_printed = cold;
        self.lookahead.cold_printed_at = Instant::now();
    }

    /// Prints the `lookahead:` line and the `cold-compile:` line after it, each one whole write
    /// (`startup::print`).
    pub(crate) fn print_lookahead(&mut self, why: Why) {
        let t = self.lookahead_totals();
        self.print_lookahead_line(t, why);
        self.print_cold(why);
    }

    fn print_lookahead_line(&mut self, t: Totals, why: Why) {
        crate::startup::print(&line(&t, why, self.lookahead.on));
        self.lookahead.printed = t;
        self.lookahead.printed_at = Instant::now();
    }

    /// A present: each line (`lookahead:`, `cold-compile:`) again when one of its own values changed
    /// and its last print is [`TICK`] old, so a harness that kills the game still has the latest
    /// state; and the cold phase's end. The clock is read only after a change or while the cold
    /// phase lasts.
    pub(crate) fn lookahead_present(&mut self) {
        self.cold_present();
        let cold = self.cold_totals();
        if cold != self.lookahead.cold_printed {
            let since = Instant::now().saturating_duration_since(self.lookahead.cold_printed_at);
            if tick_due(&self.lookahead.cold_printed, &cold, since) {
                self.print_cold(Why::Tick);
            }
        }
        let t = self.lookahead_totals();
        if t == self.lookahead.printed {
            return;
        }
        let since = Instant::now().saturating_duration_since(self.lookahead.printed_at);
        if tick_due(&self.lookahead.printed, &t, since) {
            self.print_lookahead_line(t, Why::Tick);
        }
    }

    /// The executor's bindings as ids, where a scan starts.
    fn live(&self) -> Live {
        let mut live = self.lookahead.live;
        if !self.bind.dynamic_strides {
            for (s, vb) in live.strides.iter_mut().zip(&self.bind.vbs) {
                *s = vb.as_ref().map_or(0, |v| v.stride);
            }
        }
        live
    }

    /// One bounded scan of the records ahead of the executor (nothing outside a drain, or with
    /// the switch off). Records are walked once: a scan continues where the last one stopped,
    /// unless it starts over ([`starts_over`]). `building`: the key of the draw that missed the
    /// cache and is about to build it on this thread; the draws queued behind it with its state
    /// get no job (that draw would only take the job over itself).
    pub(crate) fn look_ahead(&mut self, building: Option<Key>) {
        let Some(Peek(ring)) = self.lookahead.ring.take() else {
            return;
        };
        self.scan_ahead(&ring, building);
        self.lookahead.ring = Some(Peek(ring));
    }

    fn scan_ahead(&mut self, ring: &PeekRing, building: Option<Key>) {
        let Some((at, end)) = ring.bounds() else {
            return;
        };
        let Some(mut scan) = self.lookahead.scan.take() else {
            return;
        };
        let keep = self.skip.on;
        self.pipelines.reap(at, keep);
        let mut cursor = match self.lookahead.cursor {
            Some(c) if !starts_over(Some(c), (at, end), self.lookahead.restart_after) => c,
            c => {
                // another ring, or one that started over: no build is ahead of this position,
                // and nothing of it was walked
                if c.is_some_and(|c| c > end) || std::mem::take(&mut self.lookahead.other_ring) {
                    self.pipelines.reap(u64::MAX, keep);
                    self.lookahead.walked_to = at;
                }
                scan.start_with_persist(&self.live(), self.persist_pass);
                self.lookahead.counts.restarts += u64::from(c.is_some());
                self.lookahead.last_change = None;
                self.lookahead.restart_after = None;
                self.lookahead.named.clear();
                self.lookahead.ahead_stopped = false;
                at
            }
        };
        self.lookahead.counts.scans += 1;
        let mut scratch = std::mem::take(&mut self.lookahead.scratch);
        // create-ahead (`create_ahead` stops at a create while startup pipelines are on)
        let mut budget =
            (self.lookahead.create_ahead && !self.lookahead.ahead_stopped).then(|| Budget {
                at,
                ..Budget::default()
            });
        for _ in 0..MAX_RECORDS {
            let Some(rec) = ring.frame(cursor, end) else {
                break;
            };
            if yields(rec.opcode) && self.pipelines.ahead_full() {
                break;
            }
            let mut ran = false;
            let mut pre_destroy: Option<Option<u32>> = None;
            if (changes_objects(rec.opcode) || created_ids(rec.opcode, [0; 8])[0].is_some())
                && let Some(b) = budget.as_mut()
            {
                let (step, destroyed) = self.create_ahead(ring, &rec, &mut scratch, b);
                if rec.opcode == op::DESTROY {
                    pre_destroy = Some(destroyed);
                }
                match step {
                    Step::Pause => break,
                    Step::Ran => ran = true,
                    Step::Walked => {}
                    Step::Stop => budget = None,
                }
            }
            self.lookahead.counts.records += 1;
            // (a create that ran is done: the draws behind it resolve now)
            if changes_objects(rec.opcode) && !ran {
                self.lookahead.last_change = Some(rec.next);
            }
            if scan.wants(rec.opcode) && rec.payload_len() <= MAX_PAYLOAD {
                let found = match pre_destroy {
                    Some(Some(id)) => scan.feed(&Any::Core(Cmd::Destroy { id })),
                    Some(None) => None,
                    None => Any::decode(rec.opcode, rec.flags, ring.payload(&rec, &mut scratch))
                        .ok()
                        .and_then(|cmd| scan.feed(&cmd)),
                };
                if let Some(found) = found {
                    self.found(&mut scan, found, rec.next, building);
                }
            }
            self.lookahead.walked_to = self.lookahead.walked_to.max(rec.next);
            cursor = rec.next;
        }
        self.lookahead.scratch = scratch;
        self.lookahead.cursor = Some(cursor);
        self.lookahead.scan = Some(scan);
    }

    /// A create or destroy record a scan walks with create-ahead on (`VMMATE_CREATE_AHEAD=1`,
    /// compile-lookahead.md "PLA2 plan"). A state create ([`runs_ahead`]) runs here through the
    /// executor's own create code and is queued in [`Lookahead::ran`] with its result; the
    /// in-order pass takes that instead of creating again. Which records run, stop or pause:
    /// [`Lookahead::walk`].
    fn create_ahead(
        &mut self,
        ring: &PeekRing,
        rec: &PeekRecord,
        scratch: &mut Vec<u8>,
        b: &mut Budget,
    ) -> (Step, Option<u32>) {
        let objects = &self.objects;
        let inert = self.pairing.is_some();
        let (cmd, id) = match self
            .lookahead
            .walk_step(ring, rec, scratch, b, inert, &|id| {
                objects.contains_key(&id)
            }) {
            (Walk::Run(cmd, id), _) => (cmd, id),
            (Walk::Step(s), destroyed) => return (s, destroyed),
        };
        #[cfg(debug_assertions)]
        assert!(
            !crate::heap_mut_live(),
            "create-ahead reads the heap while a bytes_mut borrow of it lives"
        );
        let Some(HeapParts(p, n)) = self.lookahead.heap else {
            return (self.lookahead.stop_ahead(rec.next), None);
        };
        b.first.get_or_insert_with(Instant::now);
        // SAFETY: the parts of this drain's heap (`Heap::parts`), cleared at its end; nothing
        // holds a `bytes_mut` borrow of it while a scan runs (a scan runs inside `exec`, which
        // has the heap shared, or from a draw of `exec_ext`, which takes no `bytes_mut`). The
        // range a record ahead of the consumer names is not reused before its fence (upload.rs).
        let heap = unsafe { std::slice::from_raw_parts(p, n) };
        let result = self.create_state(cmd, heap);
        self.lookahead.ran.push_back(Ran {
            at: rec.at,
            opcode: rec.opcode,
            id,
            result,
        });
        self.lookahead.done_to = rec.next;
        self.lookahead.counts.ahead_creates += 1;
        b.creates += 1;
        (Step::Ran, None)
    }

    /// A queued draw state or compute shader the scan had not seen: its build is queued unless it
    /// is known (built, with a job, or `building` on this thread now), unresolved or unsupported.
    /// `next`: the ring position after its record.
    fn found(&mut self, scan: &mut Scan, found: Found, next: u64, building: Option<Key>) {
        let first = self.lookahead.first_walk(next);
        match found {
            Found::Unresolved => self.lookahead.unresolved(first),
            Found::Compute(id) => match self.objects.get(&id) {
                Some(Object::Shader(c)) if c.stage() == ShaderStage::Compute => {
                    let c = c.clone();
                    let dev = &self.device;
                    let started = self
                        .prewarm
                        .get_or_insert_with(|| {
                            crate::prewarm::Prewarm::empty(dev, self.pipelines.mtl4.clone())
                        })
                        .hint_compute(dev, &c);
                    if started {
                        self.lookahead.counts.computes += 1;
                    } else {
                        self.lookahead.counts.known += 1;
                    }
                    scan.remember(&found);
                }
                Some(_) => {
                    self.lookahead.counts.unsupported += u64::from(first);
                    scan.remember(&found);
                }
                None => self.lookahead.unresolved(first),
            },
            Found::Draw(c) => match self.resolve_ahead(&c) {
                Resolved::Build(build) => {
                    self.lookahead.counts.draws += 1;
                    let own = building.is_some_and(|k| build.keys.contains(&k));
                    if !own && self.queue_pipeline_build(*build, Origin::Lookahead { at: next }) {
                        scan.remember(&found);
                    } else if own || !self.pipelines.ahead_full() {
                        self.lookahead.counts.known += 1;
                        scan.remember(&found);
                    }
                }
                Resolved::Unresolved => self.lookahead.unresolved(first),
                Resolved::Unsupported => {
                    self.lookahead.counts.unsupported += u64::from(first);
                    scan.remember(&found);
                }
            },
        }
    }

    /// The pipeline a queued draw with `c`'s ids will ask for, from the executor's objects as
    /// `Cmd::BeginPass` and `resolve_objects` read them. Never waits for a translation.
    fn resolve_ahead(&self, c: &Candidate) -> Resolved {
        // the pass: formats, sample count and the depth attachment's UNORM maximum; attachments
        // must share the sample count and the layer count (BeginPass fails otherwise)
        let mut colors = [None; COLOR_SLOTS];
        let mut depth = None;
        let (mut samples, mut depth_unorm) = (1u32, 0u32);
        let mut shape = None;
        let targets = c
            .rtv
            .iter()
            .enumerate()
            .map(|(i, &id)| (Some(i), id, ViewKind::RenderTarget))
            .chain([(None, c.dsv, ViewKind::DepthStencil)]);
        for (slot, id, kind) in targets {
            if id == 0 {
                continue;
            }
            let v = match self.objects.get(&id) {
                Some(Object::View(v)) if v.kind == kind => v,
                Some(_) => return Resolved::Unsupported,
                None => return Resolved::Unresolved,
            };
            let this = (v.texture.samples(), v.layers.count);
            if *shape.get_or_insert(this) != this {
                return Resolved::Unsupported;
            }
            samples = samples.max(this.0);
            match slot.and_then(|i| colors.get_mut(i)) {
                Some(color) => *color = Some(v.texture.format()),
                None => (depth, depth_unorm) = (Some(v.texture.format()), v.depth_unorm),
            }
        }
        let o = match self.resolve_objects(0, &c.state) {
            Ok(o) => o,
            Err(ExecError::UnknownId { .. }) => return Resolved::Unresolved,
            Err(_) => return Resolved::Unsupported,
        };
        // (a mesh shader as the vertex shader: only DispatchMesh draws, mesh12)
        let bits = 1u32.checked_shl(samples).map_or(u32::MAX, |b| b - 1);
        if o.vs.stage() == ShaderStage::Mesh || c.state.sample_mask & bits == 0 {
            return Resolved::Unsupported;
        }
        // a geometry or tessellation stage is predicted only once translated (the job needs the
        // shaders); a stream-output object changes the key in ways a job does not build
        let translated = |id: u32, stage: ShaderStage| match self.objects.get(&id) {
            Some(Object::Shader(s)) if s.stage() == stage => {
                s.try_get().ok_or(Resolved::Unsupported)
            }
            Some(_) => Err(Resolved::Unsupported),
            None => Err(Resolved::Unresolved),
        };
        let gs = match c.gs {
            0 => None,
            id => match translated(id, ShaderStage::Geometry) {
                Ok(g) => Some(g),
                Err(r) => return r,
            },
        };
        let tess = match (c.hs, c.ds) {
            (0, 0) => None,
            (0, _) | (_, 0) => return Resolved::Unsupported,
            (h, d) => match (
                translated(h, ShaderStage::Hull),
                translated(d, ShaderStage::Domain),
            ) {
                (Ok(h), Ok(d)) => Some((h, d)),
                (Err(r), _) | (_, Err(r)) => return r,
            },
        };
        // D3D: patch lists draw only through a hull and a domain shader, and those only with
        // patch lists (`Executor::draw` drops the others)
        let patches = crate::tess::patch_points(c.state.topology).is_some();
        if patches != tess.is_some() || (tess.is_some() && !crate::prewarm::tess_enabled()) {
            return Resolved::Unsupported;
        }
        let dynamic_strides = self.bind.dynamic_strides;
        let key = |writes_layer: bool| {
            pipeline::draw_key(&KeyParts {
                vs: o.vs.handle().index,
                writes_layer,
                ps: o.ps.as_ref().map_or(u32::MAX, |p| p.handle().index),
                layout: o.layout.as_deref(),
                strides: (!dynamic_strides).then_some(c.strides),
                colors,
                depth,
                depth_unorm,
                samples,
                blend: o.blend,
                primitive: o.primitive,
                topology: c.state.topology,
                sample_mask: c.state.sample_mask,
                bias: o.raster.bias[0],
                gs: gs.as_ref().map_or(u32::MAX, |g| g.index),
                tess: tess
                    .as_ref()
                    .map_or((u32::MAX, u32::MAX), |(h, d)| (h.index, d.index)),
            })
        };
        // a vertex shader still translating: the key for each value of its `writes_layer` (as
        // a hint, `PipelineCache::expect_either`)
        let keys = match o.vs.try_get() {
            Some(vs) => [key(vs.writes_layer); 2],
            None => [key(false), key(true)],
        };
        Resolved::Build(Box::new(PipelineBuild {
            keys,
            vs: Stage::Created(o.vs),
            ps: o.ps.map(Stage::Created),
            gs,
            tess,
            layout: o.layout,
            colors,
            depth,
            dynamic_strides,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_names_every_key_in_order() {
        let t = Totals {
            scans: 1,
            records: 2,
            draws: 3,
            started: 4,
            ready: 5,
            waited: 6,
            taken_over: 7,
            wasted: 8,
            failures: 2,
            known: 9,
            unresolved: 10,
            unsupported: 11,
            restarts: 12,
            ahead_creates: 17,
            ahead_create_stops: 18,
            exec_builds: 13,
            exec_build_us: 14_999,
            max_build_us: 16_500,
            max_wait_us: 15_000,
            workers: 4,
        };
        let l = line(&t, Why::Tick, true);
        assert_eq!(
            l,
            "vmmate-gpu: lookahead: v1 why=tick scans=1 records=2 draws=3 started=4 ready=5 \
             waited=6 taken_over=7 wasted=8 failures=2 known=9 unresolved=10 unsupported=11 \
             restarts=12 ahead_creates=17 ahead_create_stops=18 exec_builds=13 exec_build_ms=14 \
             max_build_ms=16 max_wait_ms=15 workers=4 mode=on"
        );
        let keys: Vec<&str> = l
            .split(' ')
            .skip(3)
            .filter_map(|kv| kv.split_once('=').map(|(k, _)| k))
            .collect();
        assert_eq!(keys.len(), 22, "why, 20 values and mode: {keys:?}");
        let off = line(&Totals::default(), Why::Drop, false);
        assert!(off.starts_with("vmmate-gpu: lookahead: v1 why=drop scans=0 "));
        assert!(off.ends_with(" workers=0 mode=off"));
    }

    /// The worst case stays whole (one write of at most vmmate-gpucmd's diag::MAX_LINE, newline
    /// included) at any value, with the longest `why` and `mode`.
    #[test]
    fn the_line_never_splits() {
        let t = Totals {
            scans: u64::MAX,
            records: u64::MAX,
            draws: u64::MAX,
            started: u64::MAX,
            ready: u64::MAX,
            waited: u64::MAX,
            taken_over: u64::MAX,
            wasted: u64::MAX,
            failures: u64::MAX,
            known: u64::MAX,
            unresolved: u64::MAX,
            unsupported: u64::MAX,
            restarts: u64::MAX,
            ahead_creates: u64::MAX,
            ahead_create_stops: u64::MAX,
            exec_builds: u64::MAX,
            exec_build_us: u64::MAX,
            max_build_us: u64::MAX,
            max_wait_us: u64::MAX,
            workers: u64::MAX,
        };
        let l = line(&t, Why::Quiet, false);
        assert!(l.contains(" scans=999999999999 "), "{l}");
        assert!(l.contains(" failures=999999999999 "), "{l}");
        assert!(l.contains(" max_build_ms=999999999999 "), "{l}");
        assert!(l.contains(" max_wait_ms=999999999999 "), "{l}");
        assert_eq!(
            l.split(' ')
                .filter(|kv| kv.ends_with("=999999999999"))
                .count(),
            20,
            "every value is capped: {l}"
        );
        assert!(l.len() < vmmate_gpucmd::diag::MAX_LINE, "{}: {l}", l.len());
    }

    #[test]
    fn a_present_prints_only_a_changed_line_and_at_most_every_ten_seconds() {
        let a = Totals::default();
        let b = Totals {
            exec_builds: 1,
            ..a
        };
        assert!(
            !tick_due(&a, &a, Duration::from_secs(60)),
            "nothing changed"
        );
        assert!(!tick_due(&a, &b, Duration::from_millis(9_999)));
        assert!(tick_due(&a, &b, TICK));
        // a build taken after the executor passed it moves one count to another
        let kept = Totals { wasted: 1, ..a };
        let taken = Totals { ready: 1, ..a };
        assert!(tick_due(&kept, &taken, TICK));
    }

    #[test]
    fn a_scan_continues_at_its_cursor_unless_it_is_outside_the_window() {
        let w = (100, 500);
        assert!(starts_over(None, w, None), "no window yet");
        assert!(!starts_over(Some(100), w, None));
        assert!(!starts_over(Some(300), w, None));
        assert!(!starts_over(Some(500), w, None), "everything was walked");
        assert!(starts_over(Some(92), w, None), "the executor overtook it");
        assert!(starts_over(Some(508), w, None), "another ring");
    }

    #[test]
    fn a_scan_starts_over_once_the_executor_took_the_create_an_unresolved_draw_came_after() {
        // the create record ends at 240; the executor's position is the record after the one
        // it took last
        assert!(
            !starts_over(Some(400), (232, 500), Some(240)),
            "not there yet"
        );
        assert!(starts_over(Some(400), (240, 500), Some(240)), "taken");
        assert!(starts_over(Some(400), (300, 500), Some(240)));
        assert!(
            !starts_over(Some(400), (300, 500), None),
            "nothing waited for"
        );
    }

    #[test]
    fn the_first_unresolved_candidate_names_the_record_to_wait_for() {
        let mut l = Lookahead::new(true, true, Instant::now());
        l.unresolved(true);
        assert_eq!(
            l.restart_after, None,
            "no create or destroy before it: never"
        );
        l.last_change = Some(240);
        l.unresolved(true);
        l.last_change = Some(480);
        l.unresolved(true);
        assert_eq!(l.restart_after, Some(240), "the first one's");
        assert_eq!(l.counts.unresolved, 3);
    }

    #[test]
    fn a_candidate_walked_again_after_a_restart_is_counted_once() {
        let mut l = Lookahead::new(true, true, Instant::now());
        // the first scan walks to 480 and finds an unresolved draw whose record ends at 400
        assert!(l.first_walk(400));
        l.last_change = Some(240);
        l.unresolved(l.first_walk(400));
        l.walked_to = 480;
        // the scan starts over (the executor took the create) and walks the same records
        (l.last_change, l.restart_after) = (Some(320), None);
        assert!(!l.first_walk(400) && !l.first_walk(480));
        l.unresolved(l.first_walk(400));
        assert_eq!(l.counts.unresolved, 1, "the same draw, not a second one");
        assert_eq!(
            l.restart_after,
            Some(320),
            "and it still names the record to wait for"
        );
        // a record past the furthest one walked counts
        assert!(l.first_walk(488));
        l.unresolved(l.first_walk(488));
        assert_eq!(l.counts.unresolved, 2);
    }

    #[test]
    fn a_miss_arms_the_next_drains() {
        let mut l = Lookahead::new(true, true, Instant::now());
        assert!(l.scan.is_some());
        assert!(Lookahead::new(false, true, Instant::now()).scan.is_none());
        assert!(!l.take_armed(), "no scan at a drain's start before a miss");
        l.missed();
        l.missed();
        for drain in 0..ARMED_DRAINS {
            assert!(l.take_armed(), "drain {drain}");
        }
        assert!(!l.take_armed(), "and no later one");
    }

    #[test]
    fn a_scan_stops_before_a_draw_it_could_not_queue() {
        for o in [
            op::DRAW,
            op::DRAW_INDEXED,
            op::DRAW_INDIRECT,
            op::DRAW_INDEXED_INDIRECT,
            op::DRAW_AUTO,
            op::SET_COMPUTE_SHADER,
        ] {
            assert!(yields(o), "{o:#x}");
        }
        for o in [
            op::BEGIN_PASS,
            op::SET_STATE,
            op::DESTROY,
            op::CREATE_SHADER,
        ] {
            assert!(!yields(o), "{o:#x}");
        }
    }
    #[test]
    fn create_ahead_runs_the_state_creates_and_reads_the_ids_of_the_others() {
        for o in [
            op::CREATE_SHADER,
            op::CREATE_INPUT_LAYOUT,
            op::CREATE_BLEND_STATE,
            op::CREATE_RASTERIZER_STATE,
            op::CREATE_DEPTH_STENCIL_STATE,
        ] {
            assert!(runs_ahead(o), "{o:#x}");
            assert!(changes_objects(o), "{o:#x}: walked as a create");
        }
        for o in [
            op::CREATE_BUFFER,
            op::CREATE_TEXTURE2D,
            op::CREATE_VIEW,
            op::CREATE_SAMPLER,
            op::CREATE_UAV,
            op::CREATE_HEAP,
            op::TILE_POOL,
            op::IMPORT_SURFACE,
        ] {
            assert!(!runs_ahead(o), "{o:#x}: data or a resource");
            assert!(
                created_ids(o, [0; 8])[0].is_some(),
                "{o:#x}: its id is tracked"
            );
        }
        assert!(!runs_ahead(op::CREATE_STREAM_OUTPUT) && !runs_ahead(op::DESTROY));
        let shader = Cmd::CreateShader {
            id: 7,
            stage: ShaderStage::Pixel,
            dxbc: vmmate_gpucmd::Data::Inline(&[]),
        };
        assert_eq!(object_id(&shader), Some(7));
        assert_eq!(object_id(&Cmd::Destroy { id: 9 }), Some(9));
        assert_eq!(object_id(&Cmd::EndPass), None);
    }

    #[test]
    fn a_create_run_ahead_is_taken_only_at_its_record() {
        let mut l = Lookahead::new(true, true, Instant::now());
        let shader = |id| {
            Any::Core(Cmd::CreateShader {
                id,
                stage: ShaderStage::Pixel,
                dxbc: vmmate_gpucmd::Data::Inline(&[]),
            })
        };
        let ran = |at, id, result| Ran {
            at,
            opcode: op::CREATE_SHADER,
            id,
            result,
        };
        let dup = ExecError::DuplicateId {
            op: op::CREATE_SHADER,
            id: 8,
        };
        l.ran.push_back(ran(64, 7, Ok(())));
        l.ran.push_back(ran(128, 8, Err(dup.clone())));
        assert_eq!(l.take_ran(64, &shader(7)), Some(Ok(())));
        assert_eq!(
            l.take_ran(128, &shader(8)),
            Some(Err(dup)),
            "its error, in order"
        );
        assert!(l.ran.is_empty());
        for (at, cmd) in [
            (64, shader(8)),
            (72, shader(7)),
            (64, Any::Core(Cmd::Destroy { id: 7 })),
        ] {
            l.ran.push_back(ran(64, 7, Ok(())));
            assert_eq!(
                l.take_ran(at, &cmd),
                None,
                "a changed record breaks the ring"
            );
            assert!(l.ran.is_empty());
        }
    }

    #[test]
    fn a_stop_restarts_at_the_earliest_point() {
        let mut l = Lookahead::new(true, true, Instant::now());
        assert_eq!(l.stop_ahead(480), Step::Stop);
        assert_eq!((l.restart_after, l.ahead_stopped), (Some(480), true));
        l.stop_ahead(960);
        assert_eq!(l.restart_after, Some(480), "an earlier restart point stays");
        l.restart_after = Some(1440);
        l.stop_ahead(960);
        assert_eq!(l.restart_after, Some(960));
        assert_eq!(l.counts.ahead_create_stops, 3);
    }

    #[test]
    fn another_ring_or_one_that_went_back_starts_a_new_window() {
        let mut a = vmmate_gpucmd::OwnedRing::new(4096).unwrap();
        let mut b = vmmate_gpucmd::OwnedRing::new(4096).unwrap();
        // SAFETY: the rings outlive the consumers and their peeks, all on this thread.
        let (ca, cb) = unsafe {
            (
                vmmate_gpucmd::Consumer::attach(a.as_mut_ptr(), a.len()).unwrap(),
                vmmate_gpucmd::Consumer::attach(b.as_mut_ptr(), b.len()).unwrap(),
            )
        };
        // SAFETY: as above
        let peek = |c: &vmmate_gpucmd::Consumer| unsafe { c.peek_ring() };
        let heap = (std::ptr::null(), 0);
        let mut l = Lookahead::new(true, true, Instant::now());
        let stale = |l: &mut Lookahead| {
            l.cursor = Some(480);
            l.walked_to = 480;
            l.done_to = 480;
        };
        let pending = || Ran {
            at: 400,
            opcode: op::CREATE_SHADER,
            id: 7,
            result: Ok(()),
        };
        assert_eq!(l.begin_drain(peek(&ca), heap, 0), Ok(false));
        assert!(l.other_ring, "the first ring");
        l.other_ring = false;
        stale(&mut l);
        l.ran.push_back(pending());
        l.end_drain(480);
        assert_eq!(l.begin_drain(peek(&ca), heap, 480), Ok(false));
        assert_eq!(
            (l.cursor, l.ran.len(), l.other_ring),
            (Some(480), 1, false),
            "the same ring"
        );
        l.end_drain(480);
        for (c, at, what) in [(&ca, 0, "re-initialised"), (&cb, 480, "another ring")] {
            l.ran.push_back(pending());
            assert_eq!(
                l.begin_drain(peek(c), heap, at),
                Err(vmmate_gpucmd::ring::RingError::BadCursor),
                "{what} with a create run ahead not taken: a broken ring"
            );
            l.ran.clear();
            assert_eq!(l.begin_drain(peek(c), heap, at), Ok(false));
            assert_eq!(
                (l.cursor, l.walked_to, l.done_to, l.other_ring),
                (None, at, 0, true),
                "{what}: a new window"
            );
            l.other_ring = false;
            stale(&mut l);
            l.end_drain(480);
        }
    }

    /// Walks \`cmds\` as a scan would after \`patch\` rewrote the opcodes of some of their records
    /// (what a newer or forged producer writes): \`f\` gets the ring and the records ahead.
    fn with_records(
        cmds: &[Cmd<'_>],
        patch: &[(usize, u16)],
        f: impl FnOnce(&PeekRing, &[PeekRecord]),
    ) {
        let mut r = vmmate_gpucmd::OwnedRing::new(1 << 16).unwrap();
        // SAFETY: r outlives both ends and the peek, all on this thread.
        let (mut p, c) = unsafe {
            (
                vmmate_gpucmd::Producer::attach(r.as_mut_ptr(), r.len()).unwrap(),
                vmmate_gpucmd::Consumer::attach(r.as_mut_ptr(), r.len()).unwrap(),
            )
        };
        for cmd in cmds {
            p.try_push(cmd).unwrap();
        }
        p.commit();
        // SAFETY: as above
        let ring = unsafe { c.peek_ring() };
        let frames = |ring: &PeekRing| {
            let (mut at, end) = ring.bounds().unwrap();
            let mut v = Vec::new();
            while let Some(rec) = ring.frame(at, end) {
                at = rec.next;
                v.push(rec);
            }
            v
        };
        for &(i, opcode) in patch {
            let at = frames(&ring)[i].at as usize;
            // SAFETY: the record's header is inside the data area (the ring never wrapped here)
            unsafe {
                let h = r
                    .as_mut_ptr()
                    .add(vmmate_gpucmd::ring::HEADER_SIZE + at + 4);
                std::ptr::copy_nonoverlapping(opcode.to_le_bytes().as_ptr(), h, 2);
            }
        }
        f(&ring, &frames(&ring));
    }

    fn shader(id: u32) -> Cmd<'static> {
        Cmd::CreateShader {
            id,
            stage: ShaderStage::Pixel,
            dxbc: vmmate_gpucmd::Data::Inline(&[1, 2, 3, 4]),
        }
    }

    /// One walk with a fresh budget at position 0 (\`live\`: the ids the executor has).
    fn step(
        l: &mut Lookahead,
        ring: &PeekRing,
        rec: &PeekRecord,
        b: &mut Budget,
        live: &[u32],
    ) -> Option<Step> {
        let mut scratch = Vec::new();
        match l.walk(ring, rec, &mut scratch, b, false, &|id| live.contains(&id)) {
            Walk::Step(s) => Some(s),
            Walk::Run(..) => None,
        }
    }

    /// Records, opcode patches, the step at each record (None: the create runs), what it shows.
    type Case<'a> = (
        &'a [Cmd<'a>],
        &'a [(usize, u16)],
        &'a [Option<Step>],
        &'a str,
    );

    #[test]
    fn create_ahead_stops_at_stream_output_a_bad_record_and_an_id_named_in_the_window() {
        let destroy = Cmd::Destroy { id: 5 };
        let cases: [Case<'_>; 6] = [
            (
                &[destroy],
                &[(0, op::CREATE_STREAM_OUTPUT)],
                &[Some(Step::Stop)],
                "stream output",
            ),
            (
                &[destroy],
                &[(0, op::CREATE_SHADER)],
                &[Some(Step::Stop)],
                "does not decode",
            ),
            (
                &[destroy, shader(5)],
                &[(0, op::CREATE_BUFFER)],
                &[Some(Step::Walked), Some(Step::Stop)],
                "a buffer took the id in the window",
            ),
            (
                &[destroy, shader(5)],
                &[(0, op::CREATE_VIEW)],
                &[Some(Step::Walked), Some(Step::Stop)],
                "a view took the id in the window",
            ),
            (
                &[destroy, shader(5)],
                &[],
                &[Some(Step::Walked), Some(Step::Stop)],
                "the id was destroyed in the window",
            ),
            (&[shader(6)], &[], &[None], "a free id runs"),
        ];
        for (cmds, patch, want, what) in cases {
            with_records(cmds, patch, |ring, recs| {
                let mut l = Lookahead::new(true, true, Instant::now());
                let mut b = Budget::default();
                let got: Vec<Option<Step>> = recs
                    .iter()
                    .map(|r| step(&mut l, ring, r, &mut b, &[]))
                    .collect();
                assert_eq!(got, want, "{what}");
                let stops = want.iter().filter(|s| **s == Some(Step::Stop)).count() as u64;
                assert_eq!(l.counts.ahead_create_stops, stops, "{what}");
            });
        }
        with_records(&[shader(6)], &[], |ring, recs| {
            let mut l = Lookahead::new(true, true, Instant::now());
            let mut b = Budget::default();
            assert_eq!(
                step(&mut l, ring, &recs[0], &mut b, &[6]),
                Some(Step::Stop),
                "a live id"
            );
            let mut l = Lookahead::new(true, true, Instant::now());
            let mut scratch = Vec::new();
            assert!(
                matches!(
                    l.walk(ring, &recs[0], &mut scratch, &mut b, true, &|_| false),
                    Walk::Step(Step::Stop)
                ),
                "startup pipelines on"
            );
            let mut l = Lookahead::new(true, true, Instant::now());
            l.done_to = recs[0].next;
            assert_eq!(
                step(&mut l, ring, &recs[0], &mut b, &[]),
                Some(Step::Ran),
                "ran in an earlier scan"
            );
        });
    }

    #[test]
    fn create_ahead_pauses_at_its_caps() {
        with_records(&[shader(6)], &[], |ring, recs| {
            let rec = &recs[0];
            let mut l = Lookahead::new(true, true, Instant::now());
            let full = || Budget {
                creates: MAX_AHEAD_CREATES,
                ..Budget::default()
            };
            let bytes = || Budget {
                bytes: MAX_AHEAD_BYTES,
                ..Budget::default()
            };
            let late = || Budget {
                first: Instant::now().checked_sub(2 * MAX_AHEAD_TIME),
                ..Budget::default()
            };
            for (mut b, what) in [(full(), "32 creates"), (bytes(), "4 MiB"), (late(), "1 ms")] {
                assert_eq!(
                    step(&mut l, ring, rec, &mut b, &[]),
                    Some(Step::Pause),
                    "{what}"
                );
            }
            for i in 0..MAX_RAN {
                l.ran.push_back(Ran {
                    at: i as u64,
                    opcode: op::CREATE_SHADER,
                    id: 100,
                    result: Ok(()),
                });
            }
            assert_eq!(
                step(&mut l, ring, rec, &mut Budget::default(), &[]),
                Some(Step::Pause),
                "256 queued"
            );
            l.ran.clear();
            let mut b = Budget {
                bytes: MAX_AHEAD_BYTES - rec.payload_len(),
                ..Budget::default()
            };
            assert_eq!(
                step(&mut l, ring, rec, &mut b, &[]),
                None,
                "it fits the last bytes"
            );
            assert_eq!(b.bytes, MAX_AHEAD_BYTES);
            assert_eq!(l.counts.ahead_create_stops, 0, "a pause is not a stop");
        });
    }
}
