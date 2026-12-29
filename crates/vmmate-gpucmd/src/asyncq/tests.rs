//! asyncq unit tests and the two-queue model.

use super::*;
use crate::cmd::op;

#[test]
fn switch_and_lanes() {
    assert!(switch_on(Some("1")));
    assert!(switch_on(Some("force")), "the stress arm is on too");
    assert!(!switch_on(Some("0")), "the kill form");
    assert_eq!(Switch::parse(Some("0")), Switch::Off);
    assert_eq!(Switch::parse(Some("1")), Switch::On);
    assert_eq!(Switch::parse(Some("force")), Switch::Force);
    for v in [None, Some(""), Some("true"), Some("2"), Some("FORCE")] {
        assert_eq!(Switch::parse(v), DEFAULT, "{v:?}");
        assert_eq!(switch_on(v), DEFAULT != Switch::Off, "{v:?}");
    }
    assert_eq!(QueueKind::from_d3d12(0), QueueKind::Direct);
    assert_eq!(QueueKind::from_d3d12(2), QueueKind::Compute);
    assert_eq!(QueueKind::from_d3d12(3), QueueKind::Copy);
    assert_eq!(QueueKind::from_d3d12(1), QueueKind::Other);
    assert_eq!(QueueKind::from_d3d12(-1), QueueKind::Other);
    assert_eq!(lane_for(QueueKind::Compute, true), COMPUTE);
    assert_eq!(lane_for(QueueKind::Compute, false), DIRECT);
    for k in [QueueKind::Direct, QueueKind::Copy, QueueKind::Other] {
        assert_eq!(lane_for(k, true), DIRECT, "{k:?}");
    }
    assert!(!eager_priority(0));
    assert!(eager_priority(100));
    assert!(eager_priority(10_000));
    assert_eq!(split_lane_byte(lane_byte(1, true)), Some((1, true)));
    assert_eq!(split_lane_byte(lane_byte(0, false)), Some((0, false)));
    assert_eq!(split_lane_byte(2), None);
    assert_eq!(split_lane_byte(0x7f), None);
}

#[test]
fn fence_map_points_count_per_lane() {
    let mut m = FenceMap::default();
    assert_eq!(m.signal(7, 1, 0), 1);
    assert_eq!(m.signal(7, 2, 1), 1);
    assert_eq!(m.signal(8, 1, 1), 2);
    assert_eq!(m.signal(7, 3, 0), 2);
}

#[test]
fn a_wait_across_lanes_names_the_earliest_signal_that_reaches_the_value() {
    let mut m = FenceMap::default();
    let p1 = m.signal(7, 1, 1);
    let p2 = m.signal(7, 2, 1);
    assert_eq!(m.wait(7, 1, 0), [None, Some(p1)]);
    assert_eq!(m.wait(7, 2, 0), [None, Some(p2)]);
    // not signalled on the GPU (a CPU signal opened the gate, or the limit did): nothing
    assert_eq!(m.wait(7, 3, 0), [None, None]);
    assert_eq!(m.wait(9, 1, 0), [None, None]);
}

#[test]
fn a_wait_on_the_signals_own_lane_needs_nothing() {
    let mut m = FenceMap::default();
    m.signal(7, 1, 1);
    assert_eq!(m.wait(7, 1, 1), [None, None]);
    m.signal(8, 1, 0);
    assert_eq!(m.wait(8, 1, 0), [None, None]);
    assert_eq!(m.wait(8, 1, 1)[0], Some(1));
}

#[test]
fn reached_and_reset_prune() {
    let mut m = FenceMap::default();
    m.signal(7, 1, 1);
    m.signal(7, 2, 1);
    m.reached(7, 1);
    assert_eq!(
        m.wait(7, 1, 0),
        [None, Some(2)],
        "a later signal still reaches 1"
    );
    m.reached(7, 2);
    assert_eq!(m.wait(7, 1, 0), [None, None]);
    assert!(m.is_empty());
    m.signal(8, 5, 1);
    m.reset(8);
    assert_eq!(m.wait(8, 5, 0), [None, None]);
}

#[test]
fn a_full_fence_waits_for_more_never_less() {
    let mut m = FenceMap::default();
    for v in 1..=(MAX_SIGNALS_PER_FENCE as u64 + 5) {
        m.signal(7, v, (v % 2) as u8);
    }
    // the first signals were dropped into the floor: a wait for value 1 waits for the newest
    // dropped point of the other lane (and never for nothing)
    let plan = m.wait(7, 1, 0);
    assert!(plan[1].is_some_and(|p| p >= 1), "{plan:?}");
    // from lane 1, the dropped lane-0 signals' newest point
    assert!(m.wait(7, 1, 1)[0].is_some());
}

#[test]
fn forgotten_fences_wait_for_the_global_floor() {
    let mut m = FenceMap::default();
    for f in 0..=(MAX_FENCES as u64) {
        m.signal(f, 1, 1);
    }
    assert_eq!(m.len(), MAX_FENCES);
    let forgotten = (0..=MAX_FENCES as u64)
        .find(|f| !m.fences.contains_key(f))
        .expect("one fence forgotten");
    assert!(m.wait(forgotten, 1, 0)[1].is_some());
}

#[test]
fn lane_points_resolve() {
    let mut p = LanePoints::default();
    assert!(p.record(1, 1, 10));
    assert!(p.record(1, 2, 11));
    assert!(!p.record(1, 2, 12), "points move forward");
    assert!(!p.record(2, 1, 1), "no lane 2");
    assert_eq!(p.resolve(1, 1), Resolve::Wait(10));
    assert_eq!(p.resolve(1, 2), Resolve::Wait(11));
    assert_eq!(p.resolve(1, 3), Resolve::Unknown);
    assert_eq!(p.resolve(0, 1), Resolve::Unknown);
    assert_eq!(p.resolve(1, 0), Resolve::Done);
    assert_eq!(p.resolve(5, 1), Resolve::Unknown);
    p.completed(1, 10);
    assert_eq!(p.resolve(1, 1), Resolve::Done);
    assert_eq!(p.resolve(1, 2), Resolve::Wait(11));
    p.completed(1, 11);
    assert_eq!(p.resolve(1, 2), Resolve::Done);
    assert!(!p.record(1, 2, 13), "a completed point does not come back");
    assert!(p.record(1, 3, 13));
}

#[test]
fn a_dropped_point_waits_for_the_oldest_kept() {
    let mut p = LanePoints::default();
    for n in 1..=(MAX_POINTS as u64 + 3) {
        assert!(p.record(0, n, n * 10));
    }
    assert_eq!(
        p.resolve(0, 1),
        Resolve::Wait(40),
        "point 4 is the oldest kept"
    );
}

/// A deny list: pipeline prewarm, object creation, graphics state and
/// timestamps pushed between a compute queue's records keep the segment on lane 1.
#[test]
fn lane_one_refuses_raster_presents_and_the_cpu_timeline_only() {
    for o in [
        op::DISPATCH,
        op::DISPATCH_INDIRECT,
        op::SET_UAVS,
        op::CLEAR_UAV,
        op::COPY_RESOURCE,
        op::UPDATE_SUBRESOURCE,
        op::CREATE_BUFFER,
        op::DESTROY,
        op::HEAP_TABLES,
        op::LANE_SIGNAL,
        op::PREWARM_PIPELINE,
        op::PREWARM_COMPUTE,
        op::TIMESTAMP,
        op::CREATE_BLEND_STATE,
        op::CREATE_INPUT_LAYOUT,
        op::SET_STATE,
        op::RESERVE_TEXTURE,
        op::TILE_POOL,
    ] {
        assert!(lane1_allows(o), "{o:#x}");
    }
    for o in [
        op::BEGIN_PASS,
        op::END_PASS,
        op::CLEAR_RTV,
        op::DRAW,
        op::DRAW_INDIRECT,
        op::DRAW_INDEXED_INDIRECT,
        op::PRESENT,
        op::PRESENT_REGION,
        op::FENCE,
        op::READBACK,
        op::READBACK_MEMORY,
        op::OCCLUSION,
        op::UPSCALE,
        op::DISPATCH_MESH,
        op::GENERATE_MIPS,
        op::RESOLVE_SUBRESOURCE,
        op::TILE_MAPPINGS,
        op::SHARE_TEXTURE,
    ] {
        assert!(!lane1_allows(o), "{o:#x}");
    }
}

/// A fence the CPU lowers (reused) forgets its old signals, so a wait for the
/// value again waits for the new signal; one the CPU raises keeps the later signals.
#[test]
fn a_cpu_signal_resets_a_lowered_fence_and_prunes_a_raised_one() {
    let mut m = FenceMap::default();
    let old = m.signal(1, 5, COMPUTE);
    m.cpu_set(1, 5, 0);
    let new = m.signal(1, 5, COMPUTE);
    assert_ne!(old, new);
    assert_eq!(m.wait(1, 5, DIRECT), [None, Some(new)]);
    let _q1 = m.signal(2, 3, COMPUTE);
    let q2 = m.signal(2, 9, COMPUTE);
    m.cpu_set(2, 0, 5);
    assert_eq!(m.wait(2, 9, DIRECT), [None, Some(q2)]);
    assert_eq!(
        m.wait(2, 4, DIRECT),
        [None, Some(q2)],
        "covers more, never less"
    );
    m.cpu_set(2, 5, 9);
    assert_eq!(m.wait(2, 9, DIRECT), [None, None]);
    m.reset(1);
    assert!(m.is_empty(), "a released fence leaves nothing");
}

#[test]
fn commit_policy() {
    use CoreClass::*;
    assert_eq!(core_class(0x21), Performance);
    assert_eq!(core_class(0x19), Performance);
    assert_eq!(core_class(0x15), MaybeEfficiency);
    assert_eq!(core_class(0x09), MaybeEfficiency);
    assert_eq!(core_class(0), MaybeEfficiency, "unspecified");
    assert!(!commit_now(true, 0, true, Performance), "nothing to commit");
    assert!(
        commit_now(true, 1, false, MaybeEfficiency),
        "eager goes at once"
    );
    assert!(
        !commit_now(false, 8, false, Performance),
        "no overlap to buy"
    );
    assert!(commit_now(false, 1, true, Performance));
    assert!(!commit_now(false, 3, true, MaybeEfficiency));
    assert!(commit_now(false, 4, true, MaybeEfficiency));
}

#[test]
fn hazards_count_unfenced_cross_lane_access_only() {
    let mut h = Hazards::default();
    // the same lane in order: never a hazard
    assert!(!h.access(1, 4, true));
    assert!(!h.access(1, 4, false));
    assert!(!h.access(1, 4, true));
    // lane 1 writes, lane 0 reads with no wait: unordered
    assert!(!h.access(1, 5, true));
    assert!(h.access(0, 5, false));
    // lane 1 signals point 1 after its writes, lane 0 waits for it: ordered
    let mut h = Hazards::default();
    assert!(!h.access(1, 5, true));
    h.signal(1);
    h.wait(0, 1, 1);
    assert!(!h.access(0, 5, false));
    // a lane-1 write after its signal is not covered by that wait
    assert!(!h.access(1, 6, true));
    assert!(h.access(0, 6, true));
    // and lane 1 never waited for lane 0: its write after lane 0's read is unordered
    assert!(h.access(1, 5, true));
    // reads on both lanes never conflict
    let mut h = Hazards::default();
    assert!(!h.access(0, 9, false));
    assert!(!h.access(1, 9, false));
    // a write after the other lane's unordered read does (write after read)
    assert!(h.access(1, 9, true));
    assert_eq!(h.conflicts, 1);
    // once lane 1 waited for lane 0's point after its read, the write is ordered
    let mut h = Hazards::default();
    assert!(!h.access(0, 9, false));
    h.signal(0);
    h.wait(1, 0, 1);
    assert!(!h.access(1, 9, true));
    assert!(!h.access(2, 9, true), "no lane 2");
}

#[test]
fn hazards_start_over_when_full() {
    let mut h = Hazards::default();
    for k in 0..=(MAX_HAZARD_KEYS as u64) {
        h.access(0, k, true);
    }
    assert_eq!(h.resets, 1);
    assert!(h.uses.len() <= MAX_HAZARD_KEYS);
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

#[test]
fn overlap_is_exact() {
    // (milliseconds as seconds: inside the horizon)
    let ms = |x: f64| x * 1e-3;
    let mut o = Overlap::default();
    assert!(close(o.add(0, ms(0.0), ms(10.0)), 0.0));
    assert!(close(o.add(1, ms(5.0), ms(15.0)), ms(5.0)));
    // the same lane again over a covered stretch adds nothing twice
    assert!(close(o.add(1, ms(6.0), ms(9.0)), 0.0));
    // lane 0 covers 12..20: overlaps lane 1's 12..15
    assert!(close(o.add(0, ms(12.0), ms(20.0)), ms(3.0)));
    // lane 0 fills its own gap 10..12, all of it under lane 1
    assert!(close(o.add(0, ms(9.0), ms(13.0)), ms(2.0)));
    assert!(close(o.total, ms(10.0)));
    assert!(close(o.add(1, 3.0, 3.0), 0.0), "empty");
    assert!(close(o.add(1, f64::NAN, 3.0), 0.0), "nan");
    assert!(close(o.add(3, 0.0, 1.0), 0.0), "no lane 3");
}

#[test]
fn overlap_merges_and_forgets_old_intervals() {
    let mut u = Vec::new();
    insert(&mut u, 5.0, 6.0);
    insert(&mut u, 1.0, 2.0);
    insert(&mut u, 1.5, 5.5);
    assert_eq!(u, [(1.0, 6.0)]);
    insert(&mut u, 8.0, 9.0);
    assert_eq!(u, [(1.0, 6.0), (8.0, 9.0)]);
    let mut o = Overlap::default();
    o.add(0, 0.0, 1.0);
    o.add(1, 10.0, 11.0);
    assert!(o.u[0].is_empty(), "past the horizon");
    for i in 0..(MAX_INTERVALS as u32 + 10) {
        let s = 20.0 + f64::from(i) * 1e-3;
        o.add(0, s, s + 1e-4);
    }
    assert!(o.u[0].len() <= MAX_INTERVALS);
}

// ------------------------------------------------------------------ the model

/// A queue's step in the model.
#[derive(Clone, Copy, Debug)]
enum Step {
    Exec(u32),
    Signal(u64, u64),
    Wait(u64, u64),
    /// `ID3D12Fence::Signal` on the CPU (it may lower the fence).
    Cpu(u64, u64),
}

/// A record the front end sends, as the executor sees it.
#[derive(Clone, Copy, Debug)]
enum Rec {
    Exec(u8, u32),
    Signal(u8, u64),
    Wait(u8, u8, u64),
}

/// A GPU item on a lane.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Item {
    Exec(u32),
    Point(u64),
}

struct Front {
    map: FenceMap,
    issued: BTreeMap<u64, u64>,
    blocked: Vec<Option<(u64, u64)>>,
    held: Vec<VecDeque<Step>>,
    out: Vec<Rec>,
}

impl Front {
    fn new(queues: usize) -> Self {
        Front {
            map: FenceMap::default(),
            issued: BTreeMap::new(),
            blocked: alloc::vec![None; queues],
            held: (0..queues).map(|_| VecDeque::new()).collect(),
            out: Vec::new(),
        }
    }

    /// The gates' rules: a queue blocked on a wait holds its ops; a signal reaching the stream
    /// opens the waits it meets.
    fn step(&mut self, q: usize, lane: &[u8], s: Step) {
        if self.blocked[q].is_some() {
            self.held[q].push_back(s);
            return;
        }
        self.emit(q, lane, s);
        self.open(lane);
    }

    fn emit(&mut self, q: usize, lane: &[u8], s: Step) {
        let l = lane[q];
        match s {
            Step::Exec(id) => self.out.push(Rec::Exec(l, id)),
            Step::Signal(f, v) => {
                let p = self.map.signal(f, v, l);
                self.out.push(Rec::Signal(l, p));
                let e = self.issued.entry(f).or_insert(0);
                *e = (*e).max(v);
            }
            Step::Wait(f, v) => {
                if self.issued.get(&f).copied().unwrap_or(0) < v {
                    self.blocked[q] = Some((f, v));
                } else {
                    self.emit_wait(l, f, v);
                }
            }
            Step::Cpu(f, v) => {
                let before = self.issued.get(&f).copied().unwrap_or(0);
                self.map.cpu_set(f, before, v);
                self.issued.insert(f, v);
            }
        }
    }

    /// The gates' time limit: every queue still blocked goes on with what the map has (its wait
    /// is dropped when nothing in the stream reaches it, as without lanes).
    fn expire(&mut self, lane: &[u8]) {
        for q in 0..self.blocked.len() {
            let Some((f, v)) = self.blocked[q].take() else {
                continue;
            };
            self.emit_wait(lane[q], f, v);
            while self.blocked[q].is_none() {
                let Some(s) = self.held[q].pop_front() else {
                    break;
                };
                self.emit(q, lane, s);
            }
        }
    }

    fn emit_wait(&mut self, l: u8, f: u64, v: u64) {
        for (on, p) in self.map.wait(f, v, l).iter().enumerate() {
            if let Some(p) = p {
                self.out.push(Rec::Wait(l, on as u8, *p));
            }
        }
    }

    fn open(&mut self, lane: &[u8]) {
        loop {
            let mut moved = false;
            for q in 0..self.blocked.len() {
                let Some((f, v)) = self.blocked[q] else {
                    continue;
                };
                if self.issued.get(&f).copied().unwrap_or(0) < v {
                    continue;
                }
                self.blocked[q] = None;
                self.emit_wait(lane[q], f, v);
                while self.blocked[q].is_none() {
                    let Some(s) = self.held[q].pop_front() else {
                        break;
                    };
                    self.emit(q, lane, s);
                }
                moved = true;
            }
            if !moved {
                return;
            }
        }
    }
}

/// The executor's view: lanes of GPU items, and wait edges (signal item -> next item of the
/// waiting lane). Panics if a wait names a point not yet signalled (the invariant).
type Gpu = (Vec<(u8, Item)>, Vec<(usize, usize)>);

/// An exec the model's executor demotes from lane 1 (a record lane 1 refuses inside it).
fn demotes(id: u32) -> bool {
    id % 10 == 9
}

/// The executor's demotion (`lane_check`): a demoted exec runs on lane 0 after lane 1's work so
/// far (`wait0`), and lane 1's next item waits for lane 0 (`owe`, the chain).
fn gpu(recs: &[Rec]) -> Gpu {
    let mut items: Vec<(u8, Item)> = Vec::new();
    let mut edges = Vec::new();
    let mut last: [Option<usize>; LANES] = [None; LANES];
    let mut pending: [Vec<usize>; LANES] = [Vec::new(), Vec::new()];
    let mut points = LanePoints::default();
    let mut owe = false;
    for r in recs {
        let (l, it) = match *r {
            Rec::Exec(l, id) if l == COMPUTE && demotes(id) => (DIRECT, Item::Exec(id)),
            Rec::Exec(l, id) => (l, Item::Exec(id)),
            Rec::Signal(l, p) => (l, Item::Point(p)),
            Rec::Wait(..) => (0, Item::Exec(0)),
        };
        if !matches!(r, Rec::Wait(..)) {
            let n = items.len();
            items.push((l, it));
            let li = usize::from(l);
            if let Some(p) = last[li] {
                edges.push((p, n));
            }
            for s in pending[li].drain(..) {
                edges.push((s, n));
            }
            if matches!(*r, Rec::Exec(COMPUTE, id) if demotes(id)) {
                // lane 1's buffer so far, its waits included, commits and lane 0 waits for it
                if let Some(p) = last[usize::from(COMPUTE)] {
                    edges.push((p, n));
                }
                for s in pending[usize::from(COMPUTE)].drain(..) {
                    edges.push((s, n));
                }
                owe = true;
            } else if l == COMPUTE && owe {
                if let Some(p) = last[usize::from(DIRECT)] {
                    edges.push((p, n));
                }
                owe = false;
            }
            last[li] = Some(n);
        }
        match *r {
            Rec::Exec(..) => {}
            Rec::Signal(l, p) => {
                assert!(points.record(l, p, (items.len() - 1) as u64), "{recs:?}");
            }
            Rec::Wait(l, on, p) => match points.resolve(on, p) {
                Resolve::Wait(n) => pending[usize::from(l)].push(n as usize),
                other => panic!("wait for {on}:{p} resolves to {other:?} in {recs:?}"),
            },
        }
    }
    (items, edges)
}

fn reaches(edges: &[(usize, usize)], from: usize, to: usize) -> bool {
    let mut seen = alloc::vec![from];
    let mut stack = alloc::vec![from];
    while let Some(n) = stack.pop() {
        if n == to {
            return true;
        }
        for &(a, b) in edges {
            if a == n && !seen.contains(&b) {
                seen.push(b);
                stack.push(b);
            }
        }
    }
    false
}

fn interleavings(threads: &[Vec<Step>]) -> Vec<Vec<(usize, Step)>> {
    fn rec(
        t: &[Vec<Step>],
        at: &mut Vec<usize>,
        cur: &mut Vec<(usize, Step)>,
        all: &mut Vec<Vec<(usize, Step)>>,
    ) {
        let mut done = true;
        for q in 0..t.len() {
            if at[q] < t[q].len() {
                done = false;
                cur.push((q, t[q][at[q]]));
                at[q] += 1;
                rec(t, at, cur, all);
                at[q] -= 1;
                cur.pop();
            }
        }
        if done {
            all.push(cur.clone());
        }
    }
    let mut all = Vec::new();
    rec(
        threads,
        &mut alloc::vec![0; threads.len()],
        &mut Vec::new(),
        &mut all,
    );
    all
}

/// Every interleaving of a direct queue and two compute queues (lane 1) that fence each other:
/// every GPU wait names an earlier signal (no deadlock), all work is emitted, and every exec after
/// a Wait happens after the work before the Signal it waited for (D3D12's order), through lane
/// order and lane waits alone.
#[test]
fn model_two_lanes_keep_fence_order_and_never_wait_ahead() {
    let threads = alloc::vec![
        alloc::vec![
            Step::Exec(100),
            Step::Signal(1, 1),
            Step::Wait(2, 1),
            Step::Exec(101),
        ],
        alloc::vec![
            Step::Wait(1, 1),
            Step::Exec(200),
            Step::Signal(2, 1),
            Step::Exec(201),
        ],
        alloc::vec![Step::Wait(2, 1), Step::Exec(300), Step::Signal(3, 1)],
    ];
    let lane = [DIRECT, COMPUTE, COMPUTE];
    let all = interleavings(&threads);
    assert!(all.len() > 3000, "{} interleavings", all.len());
    let mut lane_waits = 0;
    for script in all {
        let mut f = Front::new(threads.len());
        for &(q, s) in &script {
            f.step(q, &lane, s);
        }
        assert!(f.blocked.iter().all(Option::is_none), "{script:?}");
        lane_waits += f.out.iter().filter(|r| matches!(r, Rec::Wait(..))).count();
        let (items, edges) = gpu(&f.out);
        let at = |id: u32| {
            items
                .iter()
                .position(|&(_, it)| it == Item::Exec(id))
                .unwrap_or_else(|| panic!("{id} not emitted: {script:?}"))
        };
        for (before, after) in [(100, 200), (100, 201), (200, 101), (200, 300), (100, 300)] {
            assert!(
                reaches(&edges, at(before), at(after)),
                "{before} -> {after}: {script:?} -> {:?}",
                f.out
            );
        }
        // the compute queue's own work and the direct queue's are not ordered by anything else
        assert!(!reaches(&edges, at(101), at(201)) || !reaches(&edges, at(201), at(101)));
    }
    assert!(lane_waits > 0);
}

/// The model with demotion: a compute queue's exec that lane 1 refuses (`demotes`) runs on lane 0,
/// and every D3D12 order still holds, the compute queue's own order included.
#[test]
fn model_demoted_compute_work_keeps_every_order() {
    let threads = alloc::vec![
        alloc::vec![
            Step::Exec(100),
            Step::Signal(1, 1),
            Step::Wait(2, 1),
            Step::Exec(101),
        ],
        alloc::vec![
            Step::Wait(1, 1),
            Step::Exec(200),
            Step::Exec(209),
            Step::Signal(2, 1),
            Step::Exec(201),
        ],
        alloc::vec![Step::Wait(2, 1), Step::Exec(300)],
    ];
    let lane = [DIRECT, COMPUTE, COMPUTE];
    let all = interleavings(&threads);
    assert!(all.len() > 1000, "{} interleavings", all.len());
    for script in all {
        let mut f = Front::new(threads.len());
        for &(q, s) in &script {
            f.step(q, &lane, s);
        }
        assert!(f.blocked.iter().all(Option::is_none), "{script:?}");
        let (items, edges) = gpu(&f.out);
        let at = |id: u32| {
            items
                .iter()
                .position(|&(_, it)| it == Item::Exec(id))
                .unwrap_or_else(|| panic!("{id} not emitted: {script:?}"))
        };
        assert_eq!(items[at(209)].0, DIRECT, "demoted");
        for (before, after) in [
            (100, 200),
            (100, 209),
            (200, 209),
            (209, 201),
            (209, 101),
            (209, 300),
            (200, 300),
        ] {
            assert!(
                reaches(&edges, at(before), at(after)),
                "{before} -> {after}: {script:?} -> {:?}",
                f.out
            );
        }
    }
}

/// The model with CPU signals: a fence the CPU sets opens the gates with no GPU wait, and a
/// fence reused (lowered by the CPU) orders a later wait after the new signal, never an old one.
#[test]
fn model_cpu_signals_open_waits_and_reused_fences_wait_for_the_new_signal() {
    let threads = alloc::vec![
        alloc::vec![
            Step::Exec(100),
            Step::Signal(1, 1),
            Step::Wait(4, 1),
            Step::Exec(101),
        ],
        alloc::vec![
            Step::Wait(1, 1),
            Step::Exec(200),
            Step::Wait(4, 1),
            Step::Exec(201),
        ],
        alloc::vec![Step::Cpu(4, 1)],
    ];
    let lane = [DIRECT, COMPUTE, DIRECT];
    for script in interleavings(&threads) {
        let mut f = Front::new(threads.len());
        for &(q, s) in &script {
            f.step(q, &lane, s);
        }
        assert!(f.blocked.iter().all(Option::is_none), "{script:?}");
        let (items, edges) = gpu(&f.out);
        let at = |id: u32| {
            items
                .iter()
                .position(|&(_, it)| it == Item::Exec(id))
                .unwrap_or_else(|| panic!("{id} not emitted: {script:?}"))
        };
        assert!(reaches(&edges, at(100), at(200)), "{script:?}");
        assert!(reaches(&edges, at(100), at(201)), "{script:?}");
    }
    // a fence used, lowered by the CPU and signalled again: the direct queue's wait for it is
    // ordered after the compute work before the new signal
    let script = [
        (1, Step::Exec(200)),
        (1, Step::Signal(1, 5)),
        (2, Step::Cpu(1, 0)),
        (1, Step::Exec(201)),
        (1, Step::Signal(1, 5)),
        (0, Step::Wait(1, 5)),
        (0, Step::Exec(101)),
    ];
    let lane = [DIRECT, COMPUTE, DIRECT];
    let mut f = Front::new(3);
    for &(q, s) in &script {
        f.step(q, &lane, s);
    }
    let (items, edges) = gpu(&f.out);
    let at = |id: u32| {
        items
            .iter()
            .position(|&(_, it)| it == Item::Exec(id))
            .unwrap()
    };
    assert!(
        reaches(&edges, at(201), at(101)),
        "the wait picked the signal from before the reuse: {:?}",
        f.out
    );
}

/// The model with the gates' time limit: a wait nothing signals is dropped when the gate
/// expires, the queue's later work is emitted, and no GPU wait names a point never signalled.
#[test]
fn model_an_expired_gate_drops_the_wait_and_runs_the_rest() {
    let threads = alloc::vec![
        alloc::vec![Step::Wait(9, 1), Step::Exec(101), Step::Signal(2, 1)],
        alloc::vec![Step::Exec(200), Step::Wait(2, 1), Step::Exec(201)],
    ];
    let lane = [DIRECT, COMPUTE];
    for script in interleavings(&threads) {
        let mut f = Front::new(threads.len());
        for &(q, s) in &script {
            f.step(q, &lane, s);
        }
        assert!(f.blocked[0].is_some(), "nothing signals fence 9");
        f.expire(&lane);
        f.open(&lane);
        assert!(f.blocked.iter().all(Option::is_none), "{script:?}");
        let (items, edges) = gpu(&f.out);
        let at = |id: u32| {
            items
                .iter()
                .position(|&(_, it)| it == Item::Exec(id))
                .unwrap_or_else(|| panic!("{id} not emitted: {script:?}"))
        };
        assert!(reaches(&edges, at(101), at(201)), "{script:?}");
    }
}
