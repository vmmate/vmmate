//! `VMMATE_D3D11_DEFERRED_PAR` (docs/designs/d3d11-deferred-par.md): a deferred context's calls
//! also record into a chunk recorder on the calling thread (DP1's chunk mode, D3D11 flavour), and
//! ExecuteCommandList on the immediate context splices the chunk instead of replaying the
//! closures. The closures stay in the list: they are the serial path for a chunk that spoiled or
//! a list with a serial class, and the calls that change CPU-side state at execution (Map/Unmap
//! of anything but an inline constant buffer, UpdateSubresource, copies touching CPU-visible
//! resources, queries) run from them on the immediate context between two spans of the splice
//! (*steps*).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU64};

use crate::recorder::Recorder;
use crate::recorder::chunk::{ChunkMaps, ChunkOut, Write11};

use super::*;

/// 0 off, 1 on, 2 on with a summary line once a second.
pub(crate) fn mode() -> u8 {
    #[cfg(test)]
    if let m @ 1.. = TEST_MODE.load(Ordering::Relaxed) {
        return m - 1;
    }
    env_mode()
}

/// [`mode`] from the environment alone (the tests' override does not change device answers).
pub(crate) fn env_mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| mode_of(std::env::var("VMMATE_D3D11_DEFERRED_PAR").ok().as_deref()))
}

/// `VMMATE_D3D11_DEFERRED_PAR`'s mode: `0` off (the kill switch), `1` mode 1, else mode 2
/// (the all-on build's default, docs/release/all-on-switches.md).
pub(crate) fn mode_of(v: Option<&str>) -> u8 {
    match v {
        Some("0") => 0,
        Some("1") => 1,
        _ => 2,
    }
}

/// Tests: 0 the environment decides, else the mode plus one (and no executor needed).
#[cfg(test)]
pub(crate) static TEST_MODE: AtomicU8 = AtomicU8::new(0);

#[cfg(not(test))]
#[allow(dead_code, reason = "the test override's counterpart")]
static TEST_MODE: AtomicU8 = AtomicU8::new(0);

/// Why a list is replayed from its closures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    Predication = 0,
    NestedList = 1,
    NoChunk = 2,
    /// A pipeline- or stream-output-statistics query (counted on the producer side).
    Counters = 3,
    /// The list binds stream-output targets (they persist past the list on the consumer).
    StreamOutput = 4,
}

const WHY_NAMES: [&str; 5] = [
    "predication",
    "nested list",
    "no chunk recorder",
    "statistics query",
    "stream output",
];

/// Why a step cuts the chunk's pass (counted; queries outside a pass are cut-free marks).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cut {
    /// A copy, resolve or CopyStructureCount touching a CPU-visible resource.
    Copy = 0,
    /// ClearView of a CPU-visible resource.
    ClearView = 1,
    /// A write the immediate context makes (CPU-visible or pooled resources, big uploads).
    Write = 2,
    /// A DISCARD past the regions a splice may add.
    Rename = 3,
    /// A query's Begin/End inside the chunk's pass (outside one it is a mark).
    Query = 4,
}

const CUT_NAMES: [&str; 5] = ["copy", "clear view", "write", "rename", "query"];

/// A deferred context's chunk state (only when the switch is on and the device has a GPU
/// executor).
pub(crate) struct Par {
    /// The device recorder.
    main: Gpu,
    device: ID3D11Device,
    /// The list being recorded (made at its first call).
    live: Option<Live>,
    /// The mappings the last chunk left, for the next.
    maps: Option<ChunkMaps>,
    /// This list replays from its closures.
    serial: Option<Why>,
}

struct Live {
    ctx: ID3D11DeviceContext1,
    gpu: Gpu,
    steps: Vec<Step>,
}

/// Bytes written at an offset.
pub(crate) type Parts = Vec<(u32, Box<[u8]>)>;

/// What happens at byte `at` of the chunk's records during the splice.
pub(crate) enum Step {
    /// Inline constant buffer `id` (of `res`) gets `parts` in the device recorder (the chunk
    /// patches its later sends of it), and in its CPU shadow.
    Write {
        at: usize,
        res: ID3D11Resource,
        id: u32,
        parts: Parts,
    },
    /// Dynamic buffer `res` (mapped in place) is mapped (DISCARD: renamed) and gets `parts`, as
    /// the immediate context's Map and Unmap would, without a wait the stream cannot take.
    Dyn {
        at: usize,
        res: ID3D11Resource,
        discard: bool,
        parts: Parts,
    },
    /// The CPU shadow of `res` gets `parts` (the chunk wrote the inline buffer itself).
    Shadow { res: ID3D11Resource, parts: Parts },
    /// The list's closure `op` on the immediate context: at a cut of the chunk's pass when
    /// `cut`, else at a mark inside it (a query's Begin/End: records that end no pass).
    Op { at: usize, op: usize, cut: bool },
}

/// A finished list's chunk and steps.
pub struct ParOut {
    chunk: ChunkOut,
    steps: Vec<Step>,
}

impl Par {
    /// The chunk state of a new deferred context of `device` (None: the switch is off, or the
    /// device has no GPU executor).
    pub(crate) fn new(device: &ID3D11Device) -> Option<Mutex<Par>> {
        if mode() == 0 {
            return None;
        }
        let (main, executor) = device_gpu(device).ok()?;
        if !executor && TEST_MODE.load(Ordering::Relaxed) == 0 {
            return None;
        }
        Some(Mutex::new(Par {
            main,
            device: device.clone(),
            live: None,
            maps: None,
            serial: None,
        }))
    }

    /// The list being recorded, made now if needed (None: it replays serially, or its chunk
    /// spoiled).
    fn live(&mut self) -> Option<&mut Live> {
        if self.serial.is_some() {
            return None;
        }
        if self.live.is_none() {
            let made = Recorder::chunk_cfg11(&self.main)
                .and_then(|cfg| Recorder::new_chunk(&cfg, self.maps.take()));
            let Some(r) = made else {
                self.serial = Some(Why::NoChunk);
                return None;
            };
            let gpu: Gpu = Arc::new(Mutex::new(r));
            self.live = Some(Live {
                ctx: replay_context(self.device.clone(), gpu.clone()),
                gpu,
                steps: Vec::new(),
            });
        }
        let live = self.live.as_mut()?;
        if rec(&live.gpu, |g| g.chunk_spoiled().is_some()).unwrap_or(true) {
            return None;
        }
        Some(live)
    }

    /// Ends the list being recorded: its chunk (Err: spoiled, why), the steps, and the chunk
    /// context's references released (the list's closures keep every object they bind).
    fn retire(&mut self) -> Option<(std::result::Result<ChunkOut, &'static str>, Vec<Step>)> {
        let live = self.live.take()?;
        let (out, mut held) = rec(&live.gpu, |g| {
            let mut held = std::mem::take(&mut g.holds).ptrs;
            held.extend(g.take_deferred());
            (g.finish_chunk(), held)
        })?;
        drop(live.ctx);
        if let Ok(m) = Arc::try_unwrap(live.gpu) {
            self.maps = m.into_inner().ok().and_then(Recorder::into_chunk_maps);
        }
        held.retain(|&p| p != 0);
        release_held(held);
        Some((out, live.steps))
    }
}

impl Drop for Par {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Deferred_Impl {
    fn par<R>(&self, f: impl FnOnce(&mut Par) -> R) -> Option<R> {
        let p = self.par.as_ref()?;
        let mut p = p.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(f(&mut p))
    }

    /// Runs a recorded call on the chunk's context now.
    pub(super) fn par_run(&self, f: &Op) {
        self.par(|p| {
            if let Some(live) = p.live() {
                f(&live.ctx);
            }
        });
    }

    /// This list replays from its closures.
    pub(super) fn par_serial(&self, why: Why) {
        self.par(|p| {
            if p.serial.is_none() {
                p.serial = Some(why);
                if let Some((Ok(_), _)) = p.retire() {
                    // (the chunk and its steps are dropped: nothing of them is spliced)
                }
            }
        });
    }

    /// Closure `op` of this list runs on the immediate context at the splice: at a cut of the
    /// chunk's pass (`cut`: why), or at a mark inside it (None).
    pub(super) fn par_step(&self, op: usize, cut: Option<Cut>) {
        self.par(|p| {
            if let Some(live) = p.live() {
                live.steps.push(op_step(&live.gpu, op, cut));
            }
        });
    }

    /// A write of buffer or texture `res` by this list (a deferred Unmap or UpdateSubresource,
    /// closure `op`): `parts` (offset, bytes), and `whole` when they are all of a buffer's
    /// bytes. An inline constant buffer written whole becomes the chunk's own write (its CPU
    /// shadow follows at the splice), written in part it is written by the device recorder at
    /// this point of the splice; a dynamic buffer mapped in place (`map`: a Map, DISCARD or
    /// not) is mapped at this point of the splice; anything else is [`Self::par_step`].
    pub(super) fn par_write(
        &self,
        res: &ID3D11Resource,
        whole: Option<&[u8]>,
        parts: impl FnOnce() -> Parts,
        map: Option<bool>,
        op: usize,
    ) {
        let buf = fastcast::of::<Buffer, _>(res);
        let dynamic = buf.is_some_and(|b| b.dynamic.is_some());
        let pooled = self
            .device
            .cast_object_ref::<Device>()
            .is_ok_and(|d| d.dynpool.is_some());
        let info = resource_info(res);
        let id = info.id;
        let cpu = info.cpu != 0;
        self.par(|p| {
            let Some(live) = p.live() else { return };
            let g = &live.gpu;
            // DISCARDs past the regions a splice may add (`DynMem::map_nowait` cannot wait for
            // unsubmitted work) run as the immediate context's Map at a cut, which waits
            let renames = || {
                live.steps
                    .iter()
                    .filter(|s| matches!(s, Step::Dyn { res: r, discard: true, .. } if r == res))
                    .count()
            };
            let over =
                map == Some(true) && dynamic && renames() >= DYN_VERSIONS_SPLICE - DYN_VERSIONS;
            if buf.is_none() || (dynamic && (pooled || map.is_none())) || over {
                let why = if over { Cut::Rename } else { Cut::Write };
                live.steps.push(op_step(g, op, Some(why)));
                return;
            }
            if let Some(discard) = map.filter(|_| dynamic) {
                let at = rec(g, |g| g.chunk_mark()).unwrap_or(0);
                live.steps.push(Step::Dyn {
                    at,
                    res: res.clone(),
                    discard,
                    parts: parts(),
                });
                return;
            }
            let parts = parts();
            let how = rec(g, |g| g.chunk_write11(id, whole, &parts)).unwrap_or(Write11::NotInline);
            if how == Write11::Own {
                let parts = match whole {
                    Some(b) => vec![(0, b.into())],
                    None => parts,
                };
                live.steps.push(Step::Shadow {
                    res: res.clone(),
                    parts,
                });
                return;
            }
            // an inline buffer whose contents are the device's, or a small write of a GPU-only
            // buffer: the device recorder's update at this point of the splice (no heap, no
            // wait)
            let small = parts
                .iter()
                .all(|(_, b)| b.len() <= crate::recorder::INLINE_MAX);
            if how == Write11::Device || (small && !cpu && !dynamic) {
                let at = rec(g, |g| g.chunk_mark()).unwrap_or(0);
                live.steps.push(Step::Write {
                    at,
                    res: res.clone(),
                    id,
                    parts,
                });
                return;
            }
            live.steps.push(op_step(g, op, Some(Cut::Write)));
        });
    }

    /// FinishCommandList: the chunk to splice (None: the list replays from its closures).
    pub(super) fn par_finish(&self) -> Option<ParOut> {
        let out = self
            .par(|p| {
                add(LISTS, 1);
                if let Some(why) = p.serial.take() {
                    add(SERIAL0 + why as usize, 1);
                    p.retire();
                    return None;
                }
                match p.retire()? {
                    (Ok(chunk), steps) => {
                        add(CHUNKED, 1);
                        Some(ParOut { chunk, steps })
                    }
                    (Err(why), _) => {
                        add(SPOILED, 1);
                        once(why);
                        None
                    }
                }
            })
            .flatten();
        summary();
        out
    }
}

/// ExecuteCommandList on the immediate context `me` (recorder `gpu`) of a list with a chunk:
/// the chunk's records go into the stream in spans, with the steps between them; the
/// immediate context's own state is untouched (RestoreContextState TRUE) or cleared after.
/// False (nothing done): the list replays from its closures (D3D11 stream-output targets are
/// bound on the immediate context: the consumer keeps them across passes, and the list's draws
/// must not write them).
/// An Op step of closure `op` at a cut of the chunk recorder `g`'s pass (`cut`: why, counted),
/// or (None: a query) at a mark where the chunk is outside a pass, else at a cut too.
fn op_step(g: &Gpu, op: usize, cut: Option<Cut>) -> Step {
    let (at, cuts) = rec(g, |g| match cut {
        Some(_) => (g.chunk_cut(), true),
        None => g.chunk_mark_outside_pass(),
    })
    .unwrap_or((0, true));
    match (cut, cuts) {
        (Some(c), _) => add(CUT0 + c as usize, 1),
        (None, true) => add(CUT0 + Cut::Query as usize, 1),
        (None, false) => add(MARKS, 1),
    }
    Step::Op { at, op, cut: cuts }
}

pub(crate) fn execute(
    gpu: &Gpu,
    me: &ID3D11DeviceContext1,
    list: &CommandList,
    p: &ParOut,
    restore: bool,
) -> bool {
    let t = std::time::Instant::now();
    let lock = || {
        gpu.lock_counted(crate::bstats::Lock::Recorder)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    };
    // the first contents of in-place buffers a NO_OVERWRITE step starts, read before the
    // recorder's lock (the immediate context's order: mapping, data, recorder)
    let initials: Vec<Vec<u8>> = p
        .steps
        .iter()
        .map(|s| match s {
            Step::Dyn {
                res,
                discard: false,
                ..
            } => fastcast::of::<Buffer, _>(res)
                .and_then(|b| {
                    let dm = b.dynamic.as_ref()?.lock().ok()?;
                    if dm.started() {
                        return None;
                    }
                    b.data.lock().ok().map(|d| d.clone())
                })
                .unwrap_or_default(),
            _ => Vec::new(),
        })
        .collect();
    // the DISCARDs of each in-place buffer: a splice cannot wait for unsubmitted work, so when
    // they would take a buffer past DYN_VERSIONS_SPLICE regions what is recorded goes out first
    // (`DynMem::map_nowait` then waits for submitted work instead of adding regions)
    let mut renames: Vec<(&Buffer_Impl, usize)> = Vec::new();
    for s in &p.steps {
        if let Step::Dyn {
            res, discard: true, ..
        } = s
            && let Some(b) = fastcast::of::<Buffer, _>(res)
        {
            match renames.iter_mut().find(|(x, _)| std::ptr::eq(*x, b)) {
                Some(e) => e.1 += 1,
                None => renames.push((b, 1)),
            }
        }
    }
    let submit = renames.iter().any(|(b, n)| {
        b.dynamic
            .as_ref()
            .and_then(|d| d.lock().ok())
            .is_some_and(|d| d.versions.len() + n > DYN_VERSIONS_SPLICE)
    });
    let mut g = lock();
    if g.so_bound() {
        return false;
    }
    if submit {
        g.flush();
        add(SUBMITS, 1);
    }
    g.splice_begin();
    let mut from = 0;
    let (mut writes, mut ops, mut cuts) = (0u64, 0u64, 0u64);
    // CPU shadow writes, made whenever the recorder's lock is not held (the immediate
    // context's own order: a resource's data lock is never taken under the recorder's)
    let mut shadows: Vec<(&ID3D11Resource, &Parts)> = Vec::new();
    for (step, initial) in p.steps.iter().zip(&initials) {
        match step {
            Step::Write { at, res, id, parts } => {
                g.splice_span(&p.chunk, from, *at);
                for (off, bytes) in parts {
                    g.update_buffer(*id, *off, bytes);
                }
                shadows.push((res, parts));
                from = *at;
                writes += 1;
            }
            Step::Dyn {
                at,
                res,
                discard,
                parts,
            } => {
                g.splice_span(&p.chunk, from, *at);
                if let Some(b) = fastcast::of::<Buffer, _>(res)
                    && let Some(dm) = &b.dynamic
                {
                    let mut m = match dm.try_lock() {
                        Ok(m) => m,
                        Err(_) => {
                            // another thread maps it (app misuse): take its lock first, as Map does
                            drop(g);
                            let m = dm.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                            g = lock();
                            g.splice_resume();
                            m
                        }
                    };
                    dyn_write(&mut g, &mut m, b.id, *discard, initial, parts);
                }
                from = *at;
                writes += 1;
            }
            Step::Shadow { res, parts } => shadows.push((res, parts)),
            Step::Op { at, op, cut } => {
                g.splice_span(&p.chunk, from, *at);
                drop(g);
                write_shadows(&mut shadows);
                if let Some(f) = list.ops.0.get(*op) {
                    f(me);
                }
                g = lock();
                if *cut {
                    // (a mark is outside the chunk's passes: nothing pending to resume)
                    g.splice_resume();
                    cuts += 1;
                }
                from = *at;
                ops += 1;
            }
        }
    }
    g.splice_span(&p.chunk, from, p.chunk.bytes());
    g.splice_end(&p.chunk);
    drop(g);
    write_shadows(&mut shadows);
    if !restore {
        // SAFETY: the live immediate context.
        unsafe { me.ClearState() };
    }
    let bytes = p.chunk.bytes() as u64;
    crate::bstats::add(crate::bstats::col::D11DL_PAR, 1);
    crate::bstats::add(crate::bstats::col::D11DL_SPLICE_BYTES, bytes);
    add(EXECS, 1);
    add(SPANS, 1 + cuts);
    add(STEP_WRITES, writes);
    add(STEP_OPS, ops);
    add(PATCHES, p.chunk.patches() as u64);
    add(CHUNK_BYTES, bytes);
    add(SPLICE_NS, t.elapsed().as_nanos() as u64);
    summary();
    true
}

fn write_shadows(shadows: &mut Vec<(&ID3D11Resource, &Parts)>) {
    for (res, parts) in shadows.drain(..) {
        with_resource(res, |d, _, _, _| {
            for (off, bytes) in parts {
                let lo = (*off as usize).min(d.len());
                let n = bytes.len().min(d.len() - lo);
                d[lo..lo + n].copy_from_slice(&bytes[..n]);
            }
        });
    }
}

/// A Dyn step: dynamic buffer `res`'s in-place memory mapped as the immediate context's Map
/// would (`discard`: renamed to a region no queued work reads), `parts` copied in, and the
/// executor told when it moved, under the device recorder's lock `g` and the buffer's mapping
/// lock `dm` (`initial`: its contents if this map starts the buffer, read before both).
fn dyn_write(
    g: &mut Recorder,
    dm: &mut DynMem,
    id: u32,
    discard: bool,
    initial: &[u8],
    parts: &Parts,
) {
    let initial = if dm.started() { &[][..] } else { initial };
    let Some(p) = dm.map_nowait(g, discard, initial) else {
        add(DROPPED, 1);
        once("a dynamic buffer's map at the splice found no memory");
        return;
    };
    let len = dm.len;
    for (off, bytes) in parts {
        let lo = (*off as usize).min(len);
        let n = bytes.len().min(len - lo);
        // SAFETY: `p` is a region of `len` bytes; the range is clamped into it.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), p.add(lo), n) };
    }
    dm.unmap(g, id);
}

/// ExecuteCommandList of a list that replays from its calls: bstats `d11dl_ser` in every mode
/// (so a counters run shows deferred use with the switch off too), the summary's count while the
/// switch is on.
pub(crate) fn executed_serially() {
    crate::bstats::add(crate::bstats::col::D11DL_SER, 1);
    if mode() != 0 {
        add(EXECS_SERIAL, 1);
        summary();
    }
}

static C: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
const LISTS: usize = 0;
const CHUNKED: usize = 1;
const SPOILED: usize = 2;
const EXECS: usize = 3;
const EXECS_SERIAL: usize = 4;
const SPANS: usize = 5;
const STEP_WRITES: usize = 6;
const STEP_OPS: usize = 7;
const PATCHES: usize = 8;
const CHUNK_BYTES: usize = 9;
const SPLICE_NS: usize = 10;
const MARKS: usize = 11;
const SUBMITS: usize = 12;
const DROPPED: usize = 13;
const CUT0: usize = 14;
const SERIAL0: usize = CUT0 + CUT_NAMES.len();
const N: usize = SERIAL0 + WHY_NAMES.len();

#[cfg(test)]
pub(crate) fn test_counts() -> (u64, u64, u64) {
    (
        C[EXECS].load(Ordering::Relaxed),
        C[EXECS_SERIAL].load(Ordering::Relaxed),
        C[STEP_OPS].load(Ordering::Relaxed),
    )
}

/// Tests: (cut-free marks recorded, cuts recorded, submits before a splice).
#[cfg(test)]
pub(crate) fn test_cuts() -> (u64, u64, u64) {
    let cuts = (CUT0..SERIAL0).map(|i| C[i].load(Ordering::Relaxed)).sum();
    (
        C[MARKS].load(Ordering::Relaxed),
        cuts,
        C[SUBMITS].load(Ordering::Relaxed),
    )
}

fn add(k: usize, v: u64) {
    if v != 0 && (mode() == 2 || cfg!(test)) {
        C[k].fetch_add(v, Ordering::Relaxed);
    }
}

/// Logs a spoil cause the first time it is seen.
fn once(why: &'static str) {
    static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    if let Ok(mut s) = SEEN.lock()
        && !s.contains(&why)
    {
        s.push(why);
        log_line(&format!(
            "d3d11 deferred: a command list replays from its calls ({why})"
        ));
    }
}

fn summary() {
    if mode() != 2 {
        return;
    }
    static ORIGIN: OnceLock<std::time::Instant> = OnceLock::new();
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = ORIGIN
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis() as u64;
    let last = LAST_MS.load(Ordering::Relaxed);
    if now < last + 1000
        || LAST_MS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let v: Vec<u64> = C.iter().map(|c| c.swap(0, Ordering::Relaxed)).collect();
    log_line(&summary_line((now - last) as f64 / 1000.0, &v));
}

fn summary_line(secs: f64, v: &[u64]) -> String {
    let reasons: Vec<String> = WHY_NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} {}", v[SERIAL0 + i]))
        .collect();
    let cuts: Vec<String> = CUT_NAMES
        .iter()
        .enumerate()
        .map(|(i, n)| format!("{n} {}", v[CUT0 + i]))
        .collect();
    format!(
        "d3d11 deferred: {secs:.1} s; lists finished {} ({} chunked, {} spoiled; serial: {}); Executes {} spliced, {} serial; {} spans, {} inline writes, {} steps on the immediate context ({} at marks; cuts recorded: {}), {} patches, {} submits before a splice, {} dynamic writes dropped (no memory); {:.1} KiB spliced, {:.0} us splicing",
        v[LISTS],
        v[CHUNKED],
        v[SPOILED],
        reasons.join(", "),
        v[EXECS],
        v[EXECS_SERIAL],
        v[SPANS],
        v[STEP_WRITES],
        v[STEP_OPS],
        v[MARKS],
        cuts.join(", "),
        v[PATCHES],
        v[SUBMITS],
        v[DROPPED],
        v[CHUNK_BYTES] as f64 / 1024.0,
        v[SPLICE_NS] as f64 / 1000.0,
    )
}
