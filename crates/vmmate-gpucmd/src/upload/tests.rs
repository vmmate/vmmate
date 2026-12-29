use super::*;
use std::vec::Vec;

#[test]
fn heap_refs_stay_inside_the_heap() {
    assert_eq!(heap_ref(0, 0, 0), Some(HeapRef { start: 0, len: 0 }));
    assert_eq!(heap_ref(16, 16, 32), Some(HeapRef { start: 16, len: 16 }));
    assert_eq!(heap_ref(16, 17, 32), None);
    assert_eq!(heap_ref(33, 0, 32), None);
    assert_eq!(heap_ref(u64::MAX, 2, 32), None);
    assert_eq!(heap_ref(1, u64::MAX, usize::MAX), None);
    assert_eq!(heap_ref(8, 8, 32).unwrap().range(), 8..16);
}

#[test]
fn allocator_reuses_only_after_the_fence_and_wraps() {
    let mut h = HeapAlloc::new(1024, 256);
    assert_eq!(h.alloc(0), None);
    assert_eq!(h.alloc(1025), None);
    assert_eq!(h.alloc(300), Some(0));
    assert_eq!(h.alloc(300), Some(512));
    h.mark(1);
    // 812 rounds up to 1024, the end: the next allocation wraps to 0, still in use
    assert_eq!(h.alloc(200), None);
    h.retire(0);
    assert_eq!(h.alloc(200), None, "fence 1 not complete");
    h.retire(1);
    assert_eq!(h.oldest_fence(), None);
    assert_eq!(h.alloc(200), Some(0), "wrapped after the fence");
    assert_eq!(
        h.in_use(),
        212 + 200,
        "the skipped tail counts until the next fence"
    );
    let mut h = HeapAlloc::new(1024, 256);
    assert_eq!(h.alloc(768), Some(0));
    h.mark(1);
    assert_eq!(h.oldest_fence(), Some(1));
    h.retire(1);
    assert_eq!(
        h.alloc(512),
        Some(0),
        "768 + 512 straddles the end: starts over"
    );
}

/// `fits` answers what `alloc` would, changing nothing (VMMATE_RING_SPACE_WAIT's heap check
/// before a create waits for room with the recorder unlocked): across wraps, fences and sizes.
#[test]
fn fits_agrees_with_alloc_and_changes_nothing() {
    let mut h = HeapAlloc::new(4096, 256);
    let mut fence = 0;
    let mut x = 7u64;
    for _ in 0..2000 {
        x = x
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let len = (x >> 33) % 1500;
        let before = (h.in_use(), h.oldest_fence());
        let fits = h.fits(len);
        assert_eq!(
            (h.in_use(), h.oldest_fence()),
            before,
            "fits changed the heap"
        );
        assert_eq!(h.alloc(len).is_some(), fits, "len {len}");
        match (x >> 20) % 4 {
            0 => {
                fence += 1;
                h.mark(fence);
            }
            1 => h.retire(fence.saturating_sub(1)),
            _ => {}
        }
    }
    assert!(!h.fits(0) && !h.fits(4097));
}

/// `unfenced`: allocations since the last mark, none after a mark or on an empty heap.
#[test]
fn unfenced_names_allocations_since_the_last_mark() {
    let mut h = HeapAlloc::new(4096, 256);
    assert!(!h.unfenced());
    h.alloc(100).unwrap();
    assert!(h.unfenced());
    h.mark(1);
    assert!(!h.unfenced());
    h.retire(1);
    assert!(!h.unfenced());
    h.alloc(100).unwrap();
    assert!(h.unfenced());
}

#[test]
fn busy_update_plans() {
    let k = 1 << 10;
    let m = 1 << 20;
    let p = plan_busy_update(4 * k, 0, 4 * k, false, false).unwrap();
    assert_eq!(
        p.how,
        Busy::Rename,
        "whole buffer: a rename copies nothing extra"
    );
    assert_eq!(p.untouched_bytes(), 0);
    let p = plan_busy_update(16 * k, 256, 256, false, false).unwrap();
    assert_eq!(
        p.how,
        Busy::Rename,
        "small untouched part: the CPU copy is cheaper"
    );
    assert_eq!(p.untouched, [0..256, 512..16 * k]);
    let p = plan_busy_update(m, 4096, 256, false, false).unwrap();
    assert_eq!(p.how, Busy::Blit);
    assert_eq!(p.untouched_bytes(), m - 256);
    assert_eq!(
        plan_busy_update(m, 4096, 256, true, false).unwrap().how,
        Busy::Rename,
        "pass open"
    );
    assert_eq!(
        plan_busy_update(m, 4096, 256, false, true).unwrap().how,
        Busy::Rename,
        "CPU-read"
    );
    // unaligned offset or size: never a blit (Metal's 4-byte buffer-blit rule; the staging
    // fallback would blit the same unaligned range)
    for (off, n) in [(4097, 256), (4096, 255), (4097, 255), (2, 2), (4096, 6)] {
        let p = plan_busy_update(m, off, n, false, false).unwrap();
        assert_eq!(p.how, Busy::Rename, "offset {off}, size {n}");
        assert_eq!(p.untouched_bytes() + n, m);
    }
    assert_eq!(
        plan_busy_update(m, 4100, 252, false, false).unwrap().how,
        Busy::Blit
    );
    assert_eq!(plan_busy_update(16, 8, 9, false, false), None);
    assert_eq!(plan_busy_update(16, 8, 0, false, false), None);
    assert_eq!(plan_busy_update(16, usize::MAX, 2, false, false), None);
    let edge = plan_busy_update(BLIT_UNTOUCHED_MIN + 4, 0, 4, false, false).unwrap();
    assert_eq!(edge.how, Busy::Blit);
    let below = plan_busy_update(BLIT_UNTOUCHED_MIN + 3, 0, 4, false, false).unwrap();
    assert_eq!(below.how, Busy::Rename);
}

#[test]
fn blit_alignment() {
    assert!(blit_aligned(0, 4, 8));
    assert!(!blit_aligned(0, 4, 0));
    assert!(!blit_aligned(2, 4, 8));
    assert!(!blit_aligned(0, 4, 6));
}

/// xorshift64* (deterministic).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn byte(seq: u64, i: usize) -> u8 {
    (seq.wrapping_mul(0x9e37_79b9).wrapping_add(i as u64 * 31) >> 3) as u8
}

enum Cmd {
    Update { offset: u64, len: u64, seq: u64 },
    Fence(u64),
}

const CAP: usize = 64 << 10;

/// Model of the zero-copy path: a producer stages payloads in the heap with the real
/// allocator (the recorder's), an executor validates each reference once and either copies
/// it now (CPU) or encodes a blit that a model GPU reads when its serial completes; a fence
/// is signalled only after the GPU completed the work before it (lib.rs `Executor::fence`:
/// commit, then signal now only when nothing is outstanding), and the producer recycles by
/// those fences. Every byte a blit reads must still be the producer's.
struct Model {
    rng: Rng,
    heap: Vec<u8>,
    alloc: HeapAlloc,
    queue: VecDeque<Cmd>,
    /// Ranges the executor validated since the last hostile step.
    consumed: Vec<HeapRef>,
    serial: u64,
    completed: u64,
    encoded: bool,
    /// (serial that carries it, range, payload seq)
    blits: VecDeque<(u64, HeapRef, u64)>,
    /// (serial, fence value) waiting for the GPU
    fences: VecDeque<(u64, u64)>,
    signalled: u64,
    next_fence: u64,
    seq: u64,
    gpu_reads: u64,
    bad_refs: u64,
    mismatches: u64,
    backpressure: u64,
}

impl Model {
    fn new(seed: u64) -> Model {
        Model {
            rng: Rng(seed | 1),
            heap: std::vec![0u8; CAP],
            alloc: HeapAlloc::new(CAP as u64, 256),
            queue: VecDeque::new(),
            consumed: Vec::new(),
            serial: 0,
            completed: 0,
            encoded: false,
            blits: VecDeque::new(),
            fences: VecDeque::new(),
            signalled: 0,
            next_fence: 1,
            seq: 0,
            gpu_reads: 0,
            bad_refs: 0,
            mismatches: 0,
            backpressure: 0,
        }
    }

    fn fence(&mut self) {
        self.alloc.mark(self.next_fence);
        self.queue.push_back(Cmd::Fence(self.next_fence));
        self.next_fence += 1;
    }

    fn update(&mut self, hostile: bool) {
        let len = 1 + self.rng.below(12 << 10);
        self.alloc.retire(self.signalled);
        let off = loop {
            if let Some(o) = self.alloc.alloc(len) {
                break o;
            }
            // heap full: a fence, the executor drains, the GPU finishes
            self.backpressure += 1;
            self.fence();
            while self.exec_one() {}
            self.gpu(self.serial);
            self.alloc.retire(self.signalled);
        };
        self.seq += 1;
        let seq = self.seq;
        for (i, b) in self.heap[off as usize..(off + len) as usize]
            .iter_mut()
            .enumerate()
        {
            *b = byte(seq, i);
        }
        let offset = if hostile && self.rng.below(16) == 0 {
            u64::MAX - self.rng.below(4)
        } else {
            off
        };
        self.queue.push_back(Cmd::Update { offset, len, seq });
    }

    /// The executor: one command.
    fn exec_one(&mut self) -> bool {
        let Some(c) = self.queue.pop_front() else {
            return false;
        };
        match c {
            Cmd::Update { offset, len, seq } => {
                let Some(r) = heap_ref(offset, len, self.heap.len()) else {
                    self.bad_refs += 1;
                    return true;
                };
                self.consumed.push(r);
                if self.rng.below(2) == 0 {
                    // a CPU copy now: the producer cannot have recycled it yet
                    let ok =
                        (self.heap[r.range()].iter().enumerate()).all(|(i, &b)| b == byte(seq, i));
                    if !ok {
                        self.mismatches += 1;
                    }
                } else {
                    self.blits.push_back((self.serial + 1, r, seq));
                    self.encoded = true;
                }
            }
            Cmd::Fence(v) => {
                if self.encoded {
                    self.serial += 1;
                    self.encoded = false;
                }
                if self.fences.is_empty() && self.completed >= self.serial {
                    self.signalled = v;
                } else {
                    self.fences.push_back((self.serial, v));
                }
            }
        }
        true
    }

    /// The GPU completes serials up to `to` in order: blits read the heap, fences signal.
    fn gpu(&mut self, to: u64) {
        self.completed = self.completed.max(to);
        while self.blits.front().is_some_and(|b| b.0 <= self.completed) {
            let (_, r, seq) = self.blits.pop_front().expect("checked");
            self.gpu_reads += 1;
            if !(self.heap[r.range()].iter().enumerate()).all(|(i, &x)| x == byte(seq, i)) {
                self.mismatches += 1;
            }
        }
        while self.fences.front().is_some_and(|f| f.0 <= self.completed) {
            self.signalled = self.fences.pop_front().expect("checked").1;
        }
    }

    fn run(&mut self, steps: usize, hostile: bool) {
        for _ in 0..steps {
            match self.rng.below(8) {
                0..=2 => self.update(hostile),
                3 => self.fence(),
                4 | 5 => {
                    for _ in 0..1 + self.rng.below(4) {
                        self.exec_one();
                    }
                }
                6 => {
                    if self.completed < self.serial {
                        let to = self.completed + 1 + self.rng.below(self.serial - self.completed);
                        self.gpu(to);
                    }
                }
                _ => {
                    // hostile producer: rewrites ranges the executor already validated
                    if hostile {
                        for r in std::mem::take(&mut self.consumed) {
                            for b in &mut self.heap[r.range()] {
                                *b ^= 0x5a;
                            }
                        }
                    }
                    self.consumed.clear();
                }
            }
            // executor state stays inside the heap whatever the producer does
            assert!(self.blits.iter().all(|b| b.1.start + b.1.len <= CAP));
            assert!(self.alloc.in_use() <= CAP as u64);
        }
    }
}

#[test]
fn model_gpu_reads_only_bytes_the_producer_still_owns() {
    for seed in 1..=12u64 {
        let mut m = Model::new(seed.wrapping_mul(0x1234_5679));
        m.run(20_000, false);
        assert_eq!(
            m.mismatches, 0,
            "seed {seed}: a read saw recycled heap bytes"
        );
        assert_eq!(m.bad_refs, 0);
        assert!(m.gpu_reads > 1000, "seed {seed}: {} GPU reads", m.gpu_reads);
        assert!(
            m.backpressure > 0,
            "seed {seed}: the heap never filled (no wrap-around)"
        );
    }
}

/// The same model with fences signalled early (a consumer that signals at consumption, as
/// the plan's rejected "release by command consumption" would): the check must catch it.
#[test]
fn model_catches_release_before_gpu_completion() {
    let mut caught = 0;
    for seed in 1..=8u64 {
        let mut m = Model::new(seed.wrapping_mul(0x7777_1111));
        for _ in 0..20_000 {
            m.run(1, false);
            // the broken consumer: every queued fence counts as signalled
            if let Some(&(_, v)) = m.fences.back() {
                m.signalled = v;
            }
        }
        caught += m.mismatches;
    }
    assert!(caught > 0, "early release went unnoticed");
}

#[test]
fn model_hostile_producer_cannot_break_the_executor() {
    let mut rewrites_seen = 0;
    for seed in 1..=8u64 {
        let mut m = Model::new(seed.wrapping_mul(0x0bad_cafe));
        m.run(20_000, true);
        assert!(
            m.bad_refs > 0,
            "seed {seed}: references outside the heap were refused"
        );
        rewrites_seen += m.mismatches;
    }
    // rewrites after validation change only the bytes the GPU reads
    assert!(rewrites_seen > 0);
}
