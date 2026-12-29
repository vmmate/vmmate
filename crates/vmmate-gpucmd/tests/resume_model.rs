//! Model check of the ER1a rule (docs/designs/gpu-resume.md): a draw after a pixel-shader
//! UAV-writing draw stays in the render encoder only when it touches nothing that draw wrote.
//!
//! A ground-truth model mirrors the executor: bindings hold the *object* an id named when it
//! was bound (an `Arc` in the executor), every object has a memory range, placed resources
//! overlap their heap's other resources, views share their resource's memory, a bound UAV keeps
//! the counter it was bound with, destroyed objects stay alive while bound and their ids are
//! reused, heap tables let a draw reach all memory. A seeded xorshift stream of commands runs
//! through `Tracker` and the executor's rule; Metal gives no ordering between draws of one
//! encoder, so the checker asserts that no draw touches memory an earlier UAV or stream-output
//! draw of the same encoder wrote, and that no draw writes memory any earlier draw of the
//! encoder touched (write after read, from the encoder's first draw). One exception, kept from
//! before ER1 and outside the tracker's reach: the first draw of an encoder that writes
//! through descriptor heap tables is not checked against the reads before it (ER2).

use std::collections::{BTreeMap, HashMap};
use vmmate_gpucmd::cmd::{
    ColorAttachment, DepthAttachment, LoadAction, ShaderStage, UavDesc, VertexBuffer, ViewDesc,
    ViewKind,
};
use vmmate_gpucmd::resume::{Pending, Tracker};
use vmmate_gpucmd::{Any, Cmd, Ext, List};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

/// A memory range [lo, hi); `ALL` stands for every byte (heap draws).
type Mem = (u32, u32);
const ALL: Mem = (0, u32::MAX);

fn overlap(a: Mem, b: Mem) -> bool {
    a.0 < b.1 && b.0 < a.1
}

const RESOURCES: u32 = 24;
const VIEWS: u32 = 48;
/// View ids are 100.., resource ids 1..=RESOURCES.
const VIEW_BASE: u32 = 100;

#[derive(Clone, Copy)]
struct Uav {
    mem: Mem,
    counter: Option<Mem>,
}

#[derive(Default)]
struct World {
    /// Live resource id -> memory.
    res: HashMap<u32, Mem>,
    /// Live view id -> (memory, counter buffer id).
    /// Live view id -> (memory, counter buffer id, resource id).
    views: BTreeMap<u32, (Mem, Option<u32>, u32)>,
    next_mem: u32,
    /// Bindings (the objects bound, as the executor holds them).
    srv: HashMap<(u8, u32), Mem>,
    cb: HashMap<(u8, u32), Mem>,
    vb: HashMap<u32, Mem>,
    ib: Option<Mem>,
    uav: HashMap<u32, Uav>,
    so: [Option<Mem>; 4],
    attach: Vec<Mem>,
    heaps: bool,
    heap_stages: u32,
    /// The open render encoder and what its UAV / stream-output draws wrote.
    open: bool,
    written: Vec<Mem>,
    /// What the encoder's draws touched (a later write must not overtake them).
    touched: Vec<Mem>,
    lingering: bool,
    in_pass: bool,
}

impl World {
    fn fresh(&mut self, len: u32) -> Mem {
        let lo = 100_000 + self.next_mem;
        self.next_mem += len + 1;
        (lo, lo + len)
    }

    fn draw_touches(&self, indirect: Option<Mem>) -> Vec<Mem> {
        if self.heaps {
            return vec![ALL];
        }
        let mut m: Vec<Mem> = self
            .srv
            .values()
            .chain(self.cb.values())
            .chain(self.vb.values())
            .chain(self.ib.iter())
            .chain(self.so.iter().flatten())
            .chain(self.attach.iter())
            .chain(indirect.iter())
            .copied()
            .collect();
        for u in self.uav.values() {
            m.push(u.mem);
            m.extend(u.counter);
        }
        m
    }

    fn end_encoder(&mut self, pending: &mut Pending) {
        self.open = false;
        self.lingering = false;
        self.written.clear();
        self.touched.clear();
        pending.clear();
    }
}

fn view_desc(resource: u32) -> ViewDesc {
    ViewDesc {
        resource,
        format: 0,
        dimension: 0,
        mip: 0,
        mip_levels: 1,
        first_slice: 0,
        slices: 1,
    }
}

const NO_DEPTH: DepthAttachment = DepthAttachment {
    dsv: 0,
    depth_load: 0,
    clear_depth: 0.0,
    stencil_load: 0,
    clear_stencil: 0,
};

struct Run {
    draws: u64,
    pending_draws: u64,
    kept: u64,
}

/// The executor's rule: whether a draw after pending UAV writes starts a new encoder.
type Rule = fn(&Tracker, &Pending, Option<u32>) -> bool;

fn tracker_rule(t: &Tracker, p: &Pending, indirect: Option<u32>) -> bool {
    t.conflict(p, indirect).is_some()
}

/// How the executor feeds the tracker: `Reads::FromOpen` notes every draw (ER1 since the
/// fix); `Reads::FromFirstWrite` only the draws after the encoder's first UAV
/// write, and asks the rule only then (the rule before it, which the checker must reject).
#[derive(Clone, Copy, PartialEq)]
enum Reads {
    FromOpen,
    FromFirstWrite,
}

fn run(seed: u64, steps: usize, rule: Rule, reads: Reads, out: &mut Run) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut t = Tracker::new();
    let mut w = World::default();
    let mut p = Pending::default();
    // heaps 1-2 at fixed memory: placed resources take overlapping ranges of one
    let heap_mem = |h: u32| (h * 1000, h * 1000 + 100);
    let pick_res = |rng: &mut Rng| 1 + rng.below(u64::from(RESOURCES)) as u32;
    // mostly a live view, sometimes any id (unknown or destroyed)
    let pick_view = |rng: &mut Rng, w: &World| {
        if !w.views.is_empty() && rng.chance(98) {
            let n = rng.below(w.views.len() as u64) as usize;
            *w.views.keys().nth(n).expect("in range")
        } else {
            VIEW_BASE + rng.below(u64::from(VIEWS)) as u32
        }
    };
    let pick_stage = |rng: &mut Rng| match rng.below(6) {
        0 => ShaderStage::Vertex,
        1 => ShaderStage::Pixel,
        2 => ShaderStage::Geometry,
        3 => ShaderStage::Hull,
        4 => ShaderStage::Domain,
        _ => ShaderStage::Compute,
    };
    let stage_index = |s: ShaderStage| match s {
        ShaderStage::Vertex => Some(0u8),
        ShaderStage::Pixel => Some(1),
        ShaderStage::Geometry => Some(2),
        ShaderStage::Hull => Some(3),
        ShaderStage::Domain => Some(4),
        _ => None,
    };
    // the object an id names now (None: the executor unbinds an unknown id)
    let view_mem = |w: &World, id: u32| w.views.get(&id).map(|v| v.0);
    let buf_mem = |w: &World, id: u32| w.res.get(&id).copied();
    // most resources exist from the start, each with a view
    for id in 1..=RESOURCES {
        if rng.chance(80) {
            let m = w.fresh(10);
            w.res.insert(id, m);
            let v = VIEW_BASE + (id - 1) * 2;
            t.observe(&Any::Core(Cmd::CreateView {
                id: v,
                kind: ViewKind::ShaderResource,
                desc: view_desc(id),
            }));
            w.views.insert(v, (m, None, id));
        }
    }
    for _ in 0..steps {
        match rng.below(100) {
            // create a resource (placed: Ext::Place first), maybe reusing a destroyed id
            0..=7 => {
                let id = pick_res(&mut rng);
                if w.res.contains_key(&id) {
                    continue;
                }
                let mem = if rng.chance(5) {
                    let h = 1 + rng.below(2) as u32;
                    t.observe(&Any::Ext(Ext::Place {
                        resource: id,
                        heap: h,
                        offset: 0,
                        size: 0,
                    }));
                    let (lo, hi) = heap_mem(h);
                    let a = lo + rng.below(50) as u32;
                    (a, (a + 1 + rng.below(50) as u32).min(hi))
                } else {
                    w.fresh(10)
                };
                w.res.insert(id, mem);
            }
            // a view (SRV / RTV / UAV) of a resource; a second create of a live id fails
            8..=17 => {
                // mostly a free id; sometimes a live one (the executor refuses it)
                let id = if rng.chance(5) {
                    pick_view(&mut rng, &w)
                } else {
                    VIEW_BASE + rng.below(u64::from(VIEWS)) as u32
                };
                let r = pick_res(&mut rng);
                let cmd = if rng.chance(50) {
                    Any::Core(Cmd::CreateView {
                        id,
                        kind: ViewKind::ShaderResource,
                        desc: view_desc(r),
                    })
                } else {
                    Any::Ext(Ext::CreateUnorderedAccessView {
                        id,
                        desc: UavDesc {
                            resource: r,
                            format: 0,
                            dimension: 1,
                            mip: 0,
                            first: 0,
                            count: 1,
                            flags: 0,
                        },
                    })
                };
                t.observe(&cmd);
                if !w.views.contains_key(&id)
                    && let Some(&m) = w.res.get(&r)
                {
                    w.views.insert(id, (m, None, r));
                }
            }
            // destroy a view or a resource (bound objects stay alive in the bindings)
            18..=19 => {
                let id = if rng.chance(50) {
                    pick_view(&mut rng, &w)
                } else {
                    pick_res(&mut rng)
                };
                t.observe(&Any::Core(Cmd::Destroy { id }));
                w.views.remove(&id);
                // (a D3D resource outlives its views: the producer destroys it after them)
                if w.res.remove(&id).is_some() {
                    w.views.retain(|_, v| v.2 != id);
                }
            }
            // a UAV counter (snapshotted into bindings at bind time)
            20..=23 => {
                if rng.chance(50) {
                    continue;
                }
                let view = pick_view(&mut rng, &w);
                let buffer = if rng.chance(20) {
                    0
                } else {
                    pick_res(&mut rng)
                };
                t.observe(&Any::Ext(Ext::UavCounter {
                    view,
                    buffer,
                    offset: 0,
                }));
                if let Some(v) = w.views.get_mut(&view) {
                    v.1 = (buffer != 0).then_some(buffer);
                }
            }
            // shader resources of any stage (compute ones are no graphics footprint)
            24..=33 => {
                let stage = pick_stage(&mut rng);
                let start = rng.below(4) as u32;
                let ids: Vec<u32> = (0..1 + rng.below(3))
                    .map(|_| {
                        if rng.chance(15) {
                            0
                        } else {
                            pick_view(&mut rng, &w)
                        }
                    })
                    .collect();
                t.observe(&Any::Core(Cmd::SetShaderResources {
                    stage,
                    start_slot: start,
                    views: List::Slice(&ids),
                }));
                if let Some(s) = stage_index(stage) {
                    for (i, &id) in ids.iter().enumerate() {
                        let k = (s, start + i as u32);
                        match view_mem(&w, id) {
                            Some(m) => w.srv.insert(k, m),
                            None => w.srv.remove(&k),
                        };
                    }
                }
            }
            34..=37 => {
                let stage = pick_stage(&mut rng);
                let slot = rng.below(3) as u32;
                let buffer = if rng.chance(15) {
                    0
                } else {
                    pick_res(&mut rng)
                };
                let bytes = rng.chance(20);
                if bytes {
                    t.observe(&Any::Core(Cmd::SetConstantBytes {
                        stage,
                        slot,
                        bytes: &[0; 16],
                    }));
                } else {
                    t.observe(&Any::Core(Cmd::SetConstantBuffer {
                        stage,
                        slot,
                        buffer,
                        offset: 0,
                        size: 0,
                    }));
                }
                if let Some(s) = stage_index(stage) {
                    match buf_mem(&w, buffer).filter(|_| !bytes) {
                        Some(m) => w.cb.insert((s, slot), m),
                        None => w.cb.remove(&(s, slot)),
                    };
                }
            }
            38..=41 => {
                let slot = rng.below(3) as u32;
                let buffer = if rng.chance(15) {
                    0
                } else {
                    pick_res(&mut rng)
                };
                if rng.chance(50) {
                    t.observe(&Any::Core(Cmd::SetVertexBuffers {
                        start_slot: slot,
                        buffers: List::Slice(&[VertexBuffer {
                            buffer,
                            stride: 16,
                            offset: 0,
                        }]),
                    }));
                    match buf_mem(&w, buffer) {
                        Some(m) => w.vb.insert(slot, m),
                        None => w.vb.remove(&slot),
                    };
                } else {
                    t.observe(&Any::Core(Cmd::SetIndexBuffer {
                        buffer,
                        format: 57,
                        offset: 0,
                    }));
                    w.ib = buf_mem(&w, buffer);
                }
            }
            // UAVs of the pixel stage (or of compute: no graphics footprint)
            42..=49 => {
                let pixel = rng.chance(80);
                let start = rng.below(3) as u32;
                let ids: Vec<u32> = (0..1 + rng.below(2))
                    .map(|_| {
                        if rng.chance(25) {
                            0
                        } else {
                            pick_view(&mut rng, &w)
                        }
                    })
                    .collect();
                t.observe(&Any::Ext(Ext::SetUnorderedAccessViews {
                    stage: if pixel {
                        ShaderStage::Pixel
                    } else {
                        ShaderStage::Compute
                    },
                    start_slot: start,
                    views: List::Slice(&ids),
                    counts: List::Slice(&[]),
                }));
                if pixel {
                    for (i, &id) in ids.iter().enumerate() {
                        let k = start + i as u32;
                        match w.views.get(&id).copied() {
                            Some((mem, c, _)) => {
                                let counter = c.and_then(|c| buf_mem(&w, c));
                                w.uav.insert(k, Uav { mem, counter })
                            }
                            None => w.uav.remove(&k),
                        };
                    }
                }
            }
            50..=51 => {
                let mut buffers = [0u32; 4];
                for b in &mut buffers {
                    if rng.chance(10) {
                        *b = pick_res(&mut rng);
                    }
                }
                t.observe(&Any::Ext(Ext::SetStreamOutputTargets {
                    buffers,
                    offsets: [0; 4],
                }));
                for (i, &b) in buffers.iter().enumerate() {
                    w.so[i] = buf_mem(&w, b);
                }
            }
            52 => {
                let stage = pick_stage(&mut rng);
                let on = rng.chance(3);
                t.observe(&Any::Ext(Ext::HeapTables {
                    stage,
                    res: u32::from(on),
                    smp: 0,
                    bases: List::Slice(&[]),
                }));
                // (the model keeps one flag: any graphics stage with tables reaches all memory)
                if stage_index(stage).is_some() {
                    w.heap_stages =
                        (w.heap_stages & !(1 << stage as u32)) | (u32::from(on) << stage as u32);
                    w.heaps = w.heap_stages != 0;
                }
            }
            // a pass: merges into the lingering encoder when the executor would (modelled
            // as a coin, the merge rule is not this test's), else a new encoder
            53..=58 => {
                if w.in_pass {
                    continue;
                }
                let colors: Vec<ColorAttachment> = (0..rng.below(3))
                    .map(|_| ColorAttachment {
                        rtv: if rng.chance(10) {
                            0
                        } else {
                            pick_view(&mut rng, &w)
                        },
                        load: LoadAction::Load,
                        clear: [0.0; 4],
                    })
                    .collect();
                let dsv = if rng.chance(30) {
                    pick_view(&mut rng, &w)
                } else {
                    0
                };
                t.observe(&Any::Core(Cmd::BeginPass {
                    colors: List::Slice(&colors),
                    depth: DepthAttachment { dsv, ..NO_DEPTH },
                }));
                w.srv.clear();
                w.cb.clear();
                w.vb.clear();
                w.ib = None;
                w.uav.clear();
                w.attach = colors
                    .iter()
                    .map(|c| c.rtv)
                    .chain(std::iter::once(dsv))
                    .filter_map(|v| view_mem(&w, v))
                    .collect();
                let merge = w.lingering && w.open && rng.chance(70);
                if !merge {
                    w.end_encoder(&mut p);
                }
                w.lingering = false;
                w.in_pass = true;
            }
            59..=62 => {
                if !w.in_pass {
                    continue;
                }
                t.observe(&Any::Core(Cmd::EndPass));
                w.in_pass = false;
                w.lingering = w.open;
            }
            // something that needs another encoder (a blit, a dispatch, a commit)
            63..=66 => w.end_encoder(&mut p),
            // a draw: the executor's rule, then the ground-truth check
            _ => {
                if !w.in_pass {
                    continue;
                }
                let indirect = rng.chance(10).then(|| pick_res(&mut rng));
                out.draws += 1;
                let ask = match reads {
                    Reads::FromOpen => w.open,
                    Reads::FromFirstWrite => w.open && p.active(),
                };
                if ask {
                    let after_write = p.active();
                    let split = rule(&t, &p, indirect);
                    if split {
                        w.end_encoder(&mut p);
                    }
                    if after_write {
                        out.pending_draws += 1;
                        out.kept += u64::from(!split);
                    }
                }
                w.open = true;
                if reads == Reads::FromOpen || p.wrote() {
                    t.note_draw(&mut p, indirect);
                }
                let touches = w.draw_touches(indirect.and_then(|b| buf_mem(&w, b)));
                for a in &touches {
                    for b in &w.written {
                        assert!(
                            !overlap(*a, *b),
                            "seed {seed}: a draw touches {a:?}, written by an earlier UAV draw \
                             of its encoder ({b:?})"
                        );
                    }
                }
                // its writes: pixel UAVs (when the shader writes), stream output, heap UAVs
                let mut writes: Vec<Mem> = Vec::new();
                let mut first_heap_write = false;
                if rng.chance(15) {
                    if w.heaps {
                        first_heap_write = w.written.is_empty();
                        writes.push(ALL);
                        p.add_opaque();
                    } else {
                        for u in w.uav.values() {
                            writes.push(u.mem);
                            writes.extend(u.counter);
                        }
                        t.uav_writes(&mut p);
                    }
                }
                if w.so.iter().any(Option::is_some) && rng.chance(5) {
                    writes.extend(w.so.iter().flatten());
                    p.add_opaque();
                }
                for a in writes.iter().filter(|_| !first_heap_write) {
                    for b in &w.touched {
                        assert!(
                            !overlap(*a, *b),
                            "seed {seed}: a draw writes {a:?}, which an earlier draw of its \
                             encoder touched ({b:?}): write after read"
                        );
                    }
                }
                w.touched.extend(&touches);
                w.written.extend(writes);
            }
        }
    }
}

fn totals(rule: Rule, seeds: std::ops::RangeInclusive<u64>) -> Run {
    totals_with(rule, Reads::FromOpen, seeds)
}

fn totals_with(rule: Rule, reads: Reads, seeds: std::ops::RangeInclusive<u64>) -> Run {
    let mut out = Run {
        draws: 0,
        pending_draws: 0,
        kept: 0,
    };
    for seed in seeds {
        run(seed, 400, rule, reads, &mut out);
    }
    out
}

#[test]
fn no_draw_touches_what_a_uav_draw_of_its_encoder_wrote() {
    let out = totals(tracker_rule, 1..=3000);
    eprintln!(
        "{} draws, {} after UAV writes, {} kept in the encoder",
        out.draws, out.pending_draws, out.kept
    );
    // the rule does something: a share of the draws after UAV writes stays in the encoder (a
    // floor only: random streams keep the writing UAV bound and alias often; the Unity
    // pattern itself is tracker unit test a_draw_away_from_the_written_resource_continues)
    assert!(out.draws > 100_000, "{} draws", out.draws);
    assert!(
        out.kept * 40 > out.pending_draws,
        "kept {} of {} draws after UAV writes",
        out.kept,
        out.pending_draws
    );
}

/// The checker sees a missed write: a rule that never splits fails it.
#[test]
#[should_panic(expected = "of its encoder")]
fn the_checker_catches_a_rule_that_never_splits() {
    totals(|_, _, _| false, 1..=200);
}

/// And a rule that ignores what the tracker cannot name (opaque) fails it too.
#[test]
#[should_panic(expected = "of its encoder")]
fn the_checker_catches_a_rule_that_ignores_opaque_footprints() {
    totals(
        |t, p, i| t.conflict(p, i) == Some(vmmate_gpucmd::resume::Split::Conflict),
        1..=3000,
    );
}

/// The tracker fed only after the encoder's first UAV write (ER1 before the fix:
/// A reads T, B writes U, C writes T stayed in one encoder) fails it on write after read.
#[test]
#[should_panic(expected = "write after read")]
fn the_checker_catches_reads_tracked_only_from_the_first_write() {
    totals_with(tracker_rule, Reads::FromFirstWrite, 1..=3000);
}
