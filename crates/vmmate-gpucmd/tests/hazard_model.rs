//! Model check of ER2's batch rules (docs/designs/gpu-hazard-ranges.md): the upload prologue
//! and the tessellation pre-pass hoist, with placed (aliasing) textures, placement sparse
//! textures, descriptor heaps whose records change, and commits inside passes.
//!
//! A ground-truth model gives every texture bytes (placed and sparse ones overlap inside one
//! placement heap) and runs a seeded stream of passes, bindings, heap writes, draws,
//! tessellated draws, uploads and commits twice: in stream order, and in the order the
//! executor runs it (per batch, the work hoisted into its prologue first, in stream order,
//! then the rest). Every read must see the same writer per byte in both orders, and the
//! last writer of every byte must be the same at the end.
//!
//! The rule under test is the executor's (vmmate-gpu passes.rs `Batch`, hazard.rs
//! `upload_hoistable` and `prepass_reads_attachment`, dheap.rs `DescHeap::named`), written
//! here over the same primitives (`Ranges`, `Named`, `Mem::hits`); each of its parts is
//! shown necessary by a variant without it that the checker catches.

use std::collections::{BTreeMap, BTreeSet};
use vmmate_gpucmd::hazard::{Mem, Named, Ranges};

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

/// Which parts of the rule are on.
#[derive(Clone, Copy)]
struct Rule {
    /// Placed and sparse textures may hoist when their bytes overlap nothing the batch
    /// referenced (off: compare them by identity only, the bug ER2 must not have).
    bytes: bool,
    /// Heap draws record their heaps (off: they are ignored, the bug ER2 must not have).
    heaps: bool,
    /// The tessellation attachment check.
    attach: bool,
    /// A commit inside a pass records what the pass still has bound in the new batch.
    midpass: bool,
    /// A pass whose BeginPass committed references its attachments again.
    reopen: bool,
    /// Shader resources are referenced when bound, from the encoder's open on (off: reads
    /// are recorded only once the batch writes something, ER1's write-after-read tracking
    /// before the fix; ER2 must not rely on it).
    bind_reads: bool,
    /// Uploads are checked against what a heap names now (off: what it named when the batch
    /// first recorded it, a per-batch snapshot).
    live_named: bool,
}

const ER2: Rule = Rule {
    bytes: true,
    heaps: true,
    attach: true,
    midpass: true,
    reopen: true,
    bind_reads: true,
    live_named: true,
};

const TEXTURES: u32 = 12;
const HEAP: u32 = 1;
const STAGES: usize = 4; // vertex, pixel, hull, domain
const SLOTS: usize = 2;
const RECORDS: usize = 6;

#[derive(Clone, Copy)]
struct Tex {
    /// The executor's view of its memory.
    mem: Mem<u32>,
    /// Its bytes in the ground truth.
    bytes: (u32, u32),
}

#[derive(Default)]
struct DescHeap {
    uid: u64,
    records: [Option<u32>; RECORDS],
    /// References per texture: live records, and overwritten ones until their batch
    /// completes (the executor's graveyard).
    refs: BTreeMap<u32, u32>,
    graveyard: Vec<u32>,
    named: Named<u32>,
}

impl DescHeap {
    fn add(&mut self, t: u32, texes: &[Tex]) {
        let n = self.refs.entry(t).or_default();
        *n += 1;
        if *n == 1 {
            self.named.add(texes[t as usize].mem);
        }
    }
    fn drop_ref(&mut self, t: u32, texes: &[Tex]) {
        if let Some(n) = self.refs.get_mut(&t) {
            *n -= 1;
            if *n == 0 {
                self.refs.remove(&t);
                self.named.remove(texes[t as usize].mem);
            }
        }
    }
}

#[derive(Default)]
struct Batch {
    touched: BTreeSet<u32>,
    bytes: Ranges<u32>,
    sparse: bool,
    heaps: Vec<(u32, u64)>,
    /// What each of `heaps` named when recorded (the `live_named: false` variant).
    snaps: Vec<Named<u32>>,
    opaque: bool,
    /// A commit inside a pass started it.
    after_midpass: bool,
}

impl Batch {
    fn touch(&mut self, t: u32, tex: &Tex, rule: Rule) {
        if self.opaque {
            return;
        }
        self.touched.insert(t);
        match tex.mem {
            Mem::Placed { heap, start, end } if rule.bytes => self.bytes.insert(heap, start, end),
            Mem::Sparse if rule.bytes => self.sparse = true,
            _ => {}
        }
    }
}

/// One piece of GPU work, as the truth sees it.
struct Op {
    batch: usize,
    hoisted: bool,
    reads: Vec<(u32, u32)>,
    writes: Vec<(u32, u32)>,
    /// Descriptor records it reads (heap id, uid, record): the GPU reads them when the batch
    /// runs, so they resolve to textures at its commit (`World::resolve`).
    lazy: Vec<(u32, u64, usize)>,
}

struct World {
    texes: Vec<Tex>,
    heaps: BTreeMap<u32, DescHeap>,
    next_uid: u64,
    srv: [[Option<u32>; SLOTS]; STAGES],
    tables: [u32; STAGES],
    in_pass: bool,
    attach: Vec<u32>,
    batch: Batch,
    batch_index: usize,
    /// The tessellation hoist may run (the batch holds only this pass's draws).
    clean: bool,
    ops: Vec<Op>,
    /// Ops of the open batch with unresolved descriptor reads.
    pending: Vec<usize>,
}

#[derive(Default)]
struct Counts {
    uploads: u64,
    hoisted_uploads: u64,
    hoisted_placed: u64,
    hoisted_after_heaps: u64,
    prepasses: u64,
    hoisted_prepasses: u64,
    hoisted_after_midpass: u64,
}

impl World {
    fn new(rng: &mut Rng) -> World {
        // index 0 unused; 1-4 own, 5-10 placed over bytes of heap 1, 11-12 placement sparse
        let mut texes = vec![
            Tex {
                mem: Mem::Own(0),
                bytes: (0, 0),
            };
            TEXTURES as usize + 1
        ];
        for t in 1..=TEXTURES {
            texes[t as usize] = if t <= 4 {
                let lo = 1000 + 10 * t;
                Tex {
                    mem: Mem::Own(t as usize),
                    bytes: (lo, lo + 10),
                }
            } else {
                let start = rng.below(160) as u32;
                let end = start + 8 + rng.below(40) as u32;
                Tex {
                    mem: if t <= 10 {
                        Mem::Placed {
                            heap: HEAP,
                            start: u64::from(start),
                            end: u64::from(end),
                        }
                    } else {
                        Mem::Sparse
                    },
                    bytes: (start, end),
                }
            };
        }
        World {
            texes,
            heaps: BTreeMap::new(),
            next_uid: 1,
            srv: [[None; SLOTS]; STAGES],
            tables: [0; STAGES],
            in_pass: false,
            attach: Vec::new(),
            batch: Batch::default(),
            batch_index: 0,
            clean: false,
            ops: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn bytes(&self, t: u32) -> (u32, u32) {
        self.texes[t as usize].bytes
    }

    fn create_heap(&mut self, id: u32) {
        // the old instance (if any) goes whole, as the executor's graveyard holds it: its
        // records stay as they are until the batch runs
        self.resolve(Some(id));
        let uid = self.next_uid;
        self.next_uid += 1;
        self.heaps.insert(
            id,
            DescHeap {
                uid,
                ..DescHeap::default()
            },
        );
    }

    /// The GPU runs the open batch's descriptor reads (of heap `only`'s current instance, as
    /// it is replaced): each read sees the record's texture now.
    fn resolve(&mut self, only: Option<u32>) {
        let mut keep = Vec::new();
        for k in std::mem::take(&mut self.pending) {
            let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.ops[k].lazy)
                .into_iter()
                .partition(|&(id, _, _)| only.is_none_or(|o| o == id));
            for (id, uid, r) in now {
                let t = self.heaps.get(&id).filter(|h| h.uid == uid);
                if let Some(t) = t.and_then(|h| h.records[r]) {
                    let b = self.bytes(t);
                    self.ops[k].reads.push(b);
                }
            }
            if !later.is_empty() {
                self.ops[k].lazy = later;
                keep.push(k);
            }
        }
        self.pending = keep;
    }

    /// Whether a draw of the open batch still reads record `r` of heap `id`: D3D12 forbids
    /// rewriting it until that work completes, so the stream never does.
    fn record_pending(&self, id: u32, r: usize) -> bool {
        let Some(h) = self.heaps.get(&id) else {
            return false;
        };
        self.pending
            .iter()
            .any(|&k| self.ops[k].lazy.contains(&(id, h.uid, r)))
    }

    fn commit(&mut self, rule: Rule) {
        self.resolve(None);
        self.batch = Batch::default();
        self.batch_index += 1;
        for h in self.heaps.values_mut() {
            for t in std::mem::take(&mut h.graveyard) {
                h.drop_ref(t, &self.texes);
            }
        }
        if self.in_pass {
            // the next pre-passes hoist ahead of an empty batch (design 12.26 rule 2)
            self.clean = true;
            self.batch.after_midpass = true;
            if rule.midpass {
                let mut bound = self.attach.clone();
                bound.extend(self.srv.iter().flatten().flatten());
                for t in bound {
                    let tex = self.texes[t as usize];
                    self.batch.touch(t, &tex, rule);
                }
            }
        }
    }

    /// Records `window` of the stage's heap (start, count), as (id, uid, record).
    fn heap_reads(&self, stage: usize, (start, n): (usize, usize)) -> Vec<(u32, u64, usize)> {
        let id = self.tables[stage];
        self.heaps
            .get(&id)
            .map(|h| (start..start + n).map(|r| (id, h.uid, r)).collect())
            .unwrap_or_default()
    }

    fn push(
        &mut self,
        hoisted: bool,
        reads: Vec<(u32, u32)>,
        writes: Vec<(u32, u32)>,
        lazy: Vec<(u32, u64, usize)>,
    ) {
        if !lazy.is_empty() {
            self.pending.push(self.ops.len());
        }
        self.ops.push(Op {
            batch: self.batch_index,
            hoisted,
            reads,
            writes,
            lazy,
        });
    }

    fn heap_names(&self, (id, uid): (u32, u64), m: &Mem<u32>) -> bool {
        self.heaps
            .get(&id)
            .filter(|h| h.uid == uid)
            .is_none_or(|h| h.named.names(m))
    }

    fn draw(&mut self, rule: Rule, rng: &mut Rng) {
        let mut reads = Vec::new();
        let mut lazy = Vec::new();
        for s in 0..STAGES {
            for t in self.srv[s].iter().flatten() {
                reads.push(self.bytes(*t));
            }
            let start = rng.below(RECORDS as u64) as usize;
            let n = 1 + rng.below((RECORDS - start) as u64) as usize;
            lazy.extend(self.heap_reads(s, (start, n)));
        }
        if rule.heaps && !self.batch.opaque {
            for s in 0..STAGES {
                if let Some(h) = self.heaps.get(&self.tables[s]) {
                    let r = (self.tables[s], h.uid);
                    if !self.batch.heaps.contains(&r) {
                        if self.batch.heaps.len() >= 8 {
                            self.batch.opaque = true;
                        } else {
                            self.batch.heaps.push(r);
                            self.batch.snaps.push(h.named.clone());
                        }
                    }
                }
            }
        }
        let writes = self.attach.iter().map(|&t| self.bytes(t)).collect();
        self.push(false, reads, writes, lazy);
    }

    fn prepass(&mut self, rule: Rule, c: &mut Counts) {
        c.prepasses += 1;
        let mut reads = Vec::new();
        let mut lazy = Vec::new();
        let mut mems = Vec::new();
        for s in [0, 2] {
            for t in self.srv[s].iter().flatten() {
                reads.push(self.bytes(*t));
                mems.push(self.texes[*t as usize].mem);
            }
            lazy.extend(self.heap_reads(s, (0, RECORDS)));
        }
        let atts: Vec<Mem<u32>> = self
            .attach
            .iter()
            .map(|&t| self.texes[t as usize].mem)
            .collect();
        let feedback = rule.attach
            && (mems.iter().any(|m| atts.iter().any(|a| a.hits(m)))
                || [0, 2].iter().any(|&s| {
                    self.heaps.get(&self.tables[s]).is_some_and(|h| {
                        atts.iter()
                            .any(|a| self.heap_names((self.tables[s], h.uid), a))
                    })
                }));
        let hoist = self.clean && !feedback;
        if hoist {
            c.hoisted_prepasses += 1;
        } else {
            // a split pre-pass goes into the batch (untracked work) and the pass's next
            // encoder opens on a used buffer
            self.batch.opaque = true;
            self.clean = false;
        }
        self.push(hoist, reads, Vec::new(), lazy);
    }

    fn upload(&mut self, t: u32, rule: Rule, c: &mut Counts) {
        c.uploads += 1;
        let tex = self.texes[t as usize];
        let untouched = !self.batch.opaque && !self.batch.touched.contains(&t);
        let placed = !matches!(tex.mem, Mem::Own(_));
        let bytes_free = match tex.mem {
            Mem::Own(_) => true,
            _ if !rule.bytes => true,
            Mem::Placed { heap, start, end } => {
                !self.batch.sparse && !self.batch.bytes.overlaps(heap, start, end)
            }
            Mem::Sparse => false,
        };
        let heaps_free = self.batch.heaps.iter().enumerate().all(|(i, &r)| {
            if rule.live_named {
                return !self.heap_names(r, &tex.mem);
            }
            let same = self.heaps.get(&r.0).is_some_and(|h| h.uid == r.1);
            same && !self.batch.snaps[i].names(&tex.mem)
        });
        let hoist = self.in_pass && untouched && bytes_free && heaps_free;
        if hoist {
            c.hoisted_uploads += 1;
            c.hoisted_placed += u64::from(placed);
            c.hoisted_after_heaps += u64::from(!self.batch.heaps.is_empty());
            c.hoisted_after_midpass += u64::from(self.batch.after_midpass);
        } else {
            self.batch.touch(t, &tex, rule);
            // (a blit in the pass's buffer: later pre-passes split, rule 2)
            self.clean = false;
        }
        self.push(hoist, Vec::new(), vec![tex.bytes], Vec::new());
    }
}

fn run(seed: u64, steps: usize, rule: Rule, c: &mut Counts) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut w = World::new(&mut rng);
    w.create_heap(1);
    w.create_heap(2);
    let pick = |rng: &mut Rng| 1 + rng.below(u64::from(TEXTURES)) as u32;
    for _ in 0..steps {
        match rng.below(100) {
            // a pass: attachments referenced, then maybe a commit (the tessellation history)
            0..=9 => {
                if w.in_pass {
                    continue;
                }
                w.srv = [[None; SLOTS]; STAGES];
                w.attach = (0..1 + rng.below(2)).map(|_| pick(&mut rng)).collect();
                w.attach.sort_unstable();
                w.attach.dedup();
                for i in 0..w.attach.len() {
                    let t = w.attach[i];
                    let tex = w.texes[t as usize];
                    w.batch.touch(t, &tex, rule);
                }
                w.clean = false;
                if rng.chance(50) {
                    w.commit(rule);
                    w.clean = true;
                }
                w.in_pass = true;
                if rule.reopen {
                    for i in 0..w.attach.len() {
                        let t = w.attach[i];
                        let tex = w.texes[t as usize];
                        w.batch.touch(t, &tex, rule);
                    }
                }
            }
            10..=13 => {
                if w.in_pass {
                    w.in_pass = false;
                    w.attach.clear();
                }
            }
            // shader resources (referenced at bind time)
            14..=27 => {
                let s = rng.below(STAGES as u64) as usize;
                let slot = rng.below(SLOTS as u64) as usize;
                let t = (!rng.chance(15)).then(|| pick(&mut rng));
                w.srv[s][slot] = t;
                if let Some(t) = t.filter(|_| rule.bind_reads) {
                    let tex = w.texes[t as usize];
                    w.batch.touch(t, &tex, rule);
                }
            }
            28..=31 => {
                let s = rng.below(STAGES as u64) as usize;
                w.tables[s] = rng.below(3) as u32;
            }
            // descriptor writes (the old record retires with the batch)
            32..=41 => {
                let id = 1 + rng.below(2) as u32;
                let i = rng.below(RECORDS as u64) as usize;
                let t = (!rng.chance(20)).then(|| pick(&mut rng));
                if w.record_pending(id, i) {
                    continue;
                }
                let texes = w.texes.clone();
                let h = w.heaps.get_mut(&id).expect("heap");
                if let Some(t) = t {
                    h.add(t, &texes);
                }
                if let Some(old) = std::mem::replace(&mut h.records[i], t) {
                    h.graveyard.push(old);
                }
            }
            42 => {
                let id = 1 + rng.below(2) as u32;
                w.create_heap(id);
            }
            43..=45 => w.commit(rule),
            46..=63 => {
                if w.in_pass {
                    w.draw(rule, &mut rng);
                }
            }
            64..=73 => {
                if w.in_pass {
                    w.prepass(rule, c);
                    w.draw(rule, &mut rng);
                }
            }
            _ => {
                let t = pick(&mut rng);
                w.upload(t, rule, c);
            }
        }
    }
    w.resolve(None);
    check(seed, &w.ops);
}

/// Runs `ops` in stream order and in executor order and compares what every read saw.
fn check(seed: u64, ops: &[Op]) {
    let order_a: Vec<usize> = (0..ops.len()).collect();
    let mut order_b = Vec::with_capacity(ops.len());
    let mut i = 0;
    while i < ops.len() {
        let b = ops[i].batch;
        let end = (i..ops.len())
            .find(|&j| ops[j].batch != b)
            .unwrap_or(ops.len());
        order_b.extend((i..end).filter(|&j| ops[j].hoisted));
        order_b.extend((i..end).filter(|&j| !ops[j].hoisted));
        i = end;
    }
    let exec = |order: &[usize]| {
        let mut last = vec![usize::MAX; 1200];
        let mut seen: Vec<Vec<usize>> = vec![Vec::new(); ops.len()];
        for &k in order {
            for &(lo, hi) in &ops[k].reads {
                seen[k].extend((lo..hi).map(|b| last[b as usize]));
            }
            for &(lo, hi) in &ops[k].writes {
                for b in lo..hi {
                    last[b as usize] = k;
                }
            }
        }
        (seen, last)
    };
    let (seen_a, last_a) = exec(&order_a);
    let (seen_b, last_b) = exec(&order_b);
    for k in 0..ops.len() {
        assert_eq!(
            seen_a[k], seen_b[k],
            "seed {seed}: op {k} (hoisted {}) reads other writers when hoisted work runs first: \
             reordered",
            ops[k].hoisted
        );
    }
    assert_eq!(
        last_a, last_b,
        "seed {seed}: the final writers differ: reordered"
    );
}

fn totals(rule: Rule, seeds: std::ops::RangeInclusive<u64>) -> Counts {
    let mut c = Counts::default();
    for seed in seeds {
        run(seed, 300, rule, &mut c);
    }
    c
}

#[test]
fn hoisted_work_sees_memory_in_stream_order() {
    let c = totals(ER2, 1..=4000);
    eprintln!(
        "{} uploads, {} hoisted ({} placed, {} after heap draws); {} pre-passes, {} hoisted",
        c.uploads,
        c.hoisted_uploads,
        c.hoisted_placed,
        c.hoisted_after_heaps,
        c.prepasses,
        c.hoisted_prepasses
    );
    eprintln!(
        "{} uploads hoisted in batches a mid-pass commit started",
        c.hoisted_after_midpass
    );
    assert!(
        c.hoisted_after_midpass > 100,
        "{} hoists after mid-pass commits",
        c.hoisted_after_midpass
    );
    // the rule does something: placed uploads and uploads after heap draws hoist (floors
    // only: random streams upload outside passes and reference most textures)
    assert!(
        c.hoisted_uploads * 40 > c.uploads,
        "hoisted {} of {}",
        c.hoisted_uploads,
        c.uploads
    );
    assert!(
        c.hoisted_placed > 1000,
        "{} placed hoists",
        c.hoisted_placed
    );
    assert!(
        c.hoisted_after_heaps > 1000,
        "{} hoists after heap draws",
        c.hoisted_after_heaps
    );
    assert!(
        c.hoisted_prepasses * 20 > c.prepasses,
        "{} of {}",
        c.hoisted_prepasses,
        c.prepasses
    );
}

#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_placed_textures_compared_by_identity() {
    totals(
        Rule {
            bytes: false,
            ..ER2
        },
        1..=4000,
    );
}

#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_heap_draws_left_out() {
    totals(
        Rule {
            heaps: false,
            ..ER2
        },
        1..=4000,
    );
}

/// The tessellation hoist without ER2's attachment check (today's default) reorders.
#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_a_prepass_reading_its_attachment() {
    totals(
        Rule {
            attach: false,
            ..ER2
        },
        1..=4000,
    );
}

/// The upload prologue after a commit inside a pass (today's default) reorders.
#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_uploads_after_a_midpass_commit() {
    totals(
        Rule {
            midpass: false,
            ..ER2
        },
        1..=4000,
    );
}

/// Reads recorded only from the batch's first write on (ER1's tracking before the
/// fix) let an upload hoist ahead of a draw that read its texture: ER2 records them at bind.
#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_reads_recorded_only_from_the_first_write() {
    totals(
        Rule {
            bind_reads: false,
            ..ER2
        },
        1..=4000,
    );
}

/// Uploads checked against a heap's records as of the batch's first draw through it miss
/// records written since that later draws read (the GPU reads them when the batch runs).
#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_heap_names_snapshotted_at_the_draw() {
    totals(
        Rule {
            live_named: false,
            ..ER2
        },
        1..=4000,
    );
}

/// The upload prologue after a BeginPass that committed (today's default) reorders.
#[test]
#[should_panic(expected = "reordered")]
fn the_checker_catches_attachments_lost_by_a_beginpass_commit() {
    totals(
        Rule {
            reopen: false,
            ..ER2
        },
        1..=4000,
    );
}
