//! RB1 ordering model (`VMMATE_D3D11_READBACK2`): an in-order GPU queue that runs one
//! submission each time the producer waits, so what a wait had to run is visible. A
//! readback issued ahead never completes before the copy that feeds it (the bytes are the
//! copy's), and with the switch on a Map waits only for the work recorded up to its copy.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use vmmate_gpucmd::cmd::{Box3, BufferDesc};
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext};

use crate::recorder::{Async, Mapping, Recorder, Region};

/// What the model GPU runs, copied out of the ring when a submission is collected.
enum Op {
    Create(u32, Vec<u8>),
    Update(u32, usize, Vec<u8>),
    Copy(u32, u32),
    Readback {
        res: u32,
        first: usize,
        addr: usize,
        len: usize,
    },
    Work,
}

struct Gpu {
    c: Consumer,
    heap: usize,
    heap_len: usize,
    /// Commands since the last fence (not submitted yet).
    open: Vec<Op>,
    /// Submitted, not run: (fence, commands), oldest first.
    queue: VecDeque<(u64, Vec<Op>)>,
    bufs: HashMap<u32, Vec<u8>>,
    /// Draws and dispatches run so far.
    work_done: u64,
}

impl Gpu {
    /// Collects what the producer committed into submissions (nothing runs).
    fn collect(&mut self) {
        // SAFETY: test-only: the recorder owns the heap and outlives the hooks; payloads were
        // written before the commit that published them.
        let heap = unsafe { std::slice::from_raw_parts(self.heap as *const u8, self.heap_len) };
        while let Some(r) = self.c.next_any() {
            let op = match r.expect("valid command") {
                Any::Core(Cmd::Fence { value }) => {
                    let ops = std::mem::take(&mut self.open);
                    self.queue.push_back((value, ops));
                    continue;
                }
                Any::Core(Cmd::CreateBuffer { id, desc, init }) => {
                    let mut b = init.resolve(heap).expect("in heap").to_vec();
                    b.resize(desc.size as usize, 0);
                    Op::Create(id, b)
                }
                Any::Core(Cmd::UpdateSubresource {
                    id, dst_box, data, ..
                }) => Op::Update(
                    id,
                    dst_box.map_or(0, |b| b.left as usize),
                    data.resolve(heap).expect("in heap").to_vec(),
                ),
                Any::Ext(Ext::CopyResource { dst, src }) => Op::Copy(dst, src),
                Any::Ext(Ext::ReadbackMemory {
                    resource,
                    src_box,
                    addr,
                    len,
                    ..
                }) => {
                    let b = src_box.expect("buffer box");
                    assert!(u64::from(b.right - b.left) <= len);
                    Op::Readback {
                        res: resource,
                        first: b.left as usize,
                        addr: addr as usize,
                        len: (b.right - b.left) as usize,
                    }
                }
                Any::Core(Cmd::Draw { .. }) | Any::Ext(Ext::Dispatch { .. }) => Op::Work,
                _ => continue,
            };
            self.open.push(op);
        }
        self.c.release();
    }

    /// Runs the oldest submission and reports its fence. False: none queued.
    fn step(&mut self) -> bool {
        let Some((fence, ops)) = self.queue.pop_front() else {
            return false;
        };
        for op in ops {
            match op {
                Op::Create(id, b) => {
                    self.bufs.insert(id, b);
                }
                Op::Update(id, at, d) => {
                    let b = self.bufs.get_mut(&id).expect("created");
                    b[at..at + d.len()].copy_from_slice(&d);
                }
                Op::Copy(dst, src) => {
                    let s = self.bufs[&src].clone();
                    self.bufs.insert(dst, s);
                }
                Op::Readback {
                    res,
                    first,
                    addr,
                    len,
                } => {
                    let src = &self.bufs[&res][first..first + len];
                    // SAFETY: the test keeps the mapping alive and does not read it before
                    // the fence below is reported (what the recorder's wait guarantees).
                    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, len) };
                }
                Op::Work => self.work_done += 1,
            }
        }
        self.c.signal_fence(fence);
        true
    }
}

/// A recorder on the model GPU (asynchronous: submissions only queue; each fence wait runs
/// one submission), its READBACK2 arm set.
fn model(readback2: bool) -> (Recorder, Arc<Mutex<Gpu>>) {
    let mut r = Recorder::new_host().expect("recorder");
    r.set_readback2(readback2);
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    // SAFETY: the ring outlives the hooks (owned by the same recorder).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let gpu = Arc::new(Mutex::new(Gpu {
        c,
        heap: heap as usize,
        heap_len,
        open: Vec::new(),
        queue: VecDeque::new(),
        bufs: HashMap::new(),
        work_done: 0,
    }));
    let (g1, g2, g3) = (gpu.clone(), gpu.clone(), gpu.clone());
    r.set_kick(Box::new(move || g1.lock().unwrap().collect()));
    r.set_async(Async {
        kick: Box::new(move |_| g2.lock().unwrap().collect()),
        wait: Box::new(move |_, _| {
            let mut g = g3.lock().unwrap();
            g.collect();
            g.step();
            0
        }),
    });
    r.set_frames_in_flight(64);
    assert!(r.supports_readback_memory());
    (r, gpu)
}

/// Runs everything submitted so far (test setup).
fn drain(r: &mut Recorder, gpu: &Arc<Mutex<Gpu>>) {
    r.flush();
    let mut g = gpu.lock().unwrap();
    g.collect();
    while g.step() {}
}

const LEN: usize = 64;

const ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;

unsafe fn free_aligned(p: *mut u8, len: usize) {
    // SAFETY: allocated by `readback_memory` with exactly this size and alignment.
    unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN)) }
}

/// Producer memory for one readback issued ahead (protocol alignment), poisoned: a Map that
/// returned before the GPU wrote it would see 0xEE.
fn readback_memory() -> Mapping {
    let layout = std::alloc::Layout::from_size_align(ALIGN, ALIGN).expect("layout");
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc(layout) };
    assert!(!p.is_null());
    // SAFETY: `p` is valid for `ALIGN` bytes; `free_aligned` releases it with the same layout.
    unsafe {
        std::ptr::write_bytes(p, 0xEE, ALIGN);
        Mapping::from_raw(p, ALIGN, free_aligned)
    }
}

fn buffer(r: &mut Recorder, init: &[u8]) -> u32 {
    r.create_buffer(
        BufferDesc {
            size: LEN as u32,
            ..Default::default()
        },
        Some(init),
    )
}

fn region(id: u32) -> Region {
    Region {
        resource: id,
        subresource: 0,
        extent: Box3 {
            right: LEN as u32,
            bottom: 1,
            back: 1,
            ..Default::default()
        },
        row_bytes: LEN,
        rows: 1,
        slices: 1,
        block: 1,
    }
}

/// A copy into a staging buffer, its readback issued ahead, then three dispatches and a
/// draw: the Map's wait runs the copy's submission only with the switch on, and the whole
/// queue (everything recorded before the Map) with it off. The bytes are right in both.
#[test]
fn early_submission_waits_for_the_copy_only() {
    for on in [false, true] {
        let (mut r, gpu) = model(on);
        let src = buffer(&mut r, &[7u8; LEN]);
        let stg = buffer(&mut r, &[0u8; LEN]);
        drain(&mut r, &gpu);
        r.update_buffer(src, 0, &[0x5A; LEN]);
        r.copy_resource(stg, src);
        let mem = readback_memory();
        let fence = r.readback_ahead(&region(stg), true, &mem).expect("issued");
        for _ in 0..3 {
            r.dispatch(1, 1, 1);
        }
        r.draw(3, 1, 0, 0);
        assert!(r.wait_completed(fence));
        let g = gpu.lock().unwrap();
        assert_eq!(&mem.as_slice()[..LEN], &[0x5A; LEN], "on {on}");
        if on {
            assert_eq!(r.readback_flushes(), 1);
            assert_eq!(g.work_done, 0, "nothing recorded after the copy ran first");
            assert_eq!(r.completed_fence(), fence);
            assert!(r.work_fence() > fence, "the later work is not done");
        } else {
            assert_eq!(r.readback_flushes(), 0);
            assert_eq!(
                g.work_done, 4,
                "main: the Map waits for the work recorded after it"
            );
        }
    }
}

/// Back-to-back copies share one early submission; a Present resets the frame's budget,
/// and past the budget a readback rides in the next submission as on main.
#[test]
fn early_submissions_coalesce_and_are_budgeted_per_frame() {
    let (mut r, gpu) = model(true);
    let src = buffer(&mut r, &[1u8; LEN]);
    let stgs: Vec<u32> = (0..3).map(|_| buffer(&mut r, &[0u8; LEN])).collect();
    drain(&mut r, &gpu);
    let mems: Vec<Mapping> = (0..3).map(|_| readback_memory()).collect();
    let fences: Vec<u64> = stgs
        .iter()
        .zip(&mems)
        .map(|(&s, m)| {
            r.copy_resource(s, src);
            r.readback_ahead(&region(s), true, m).expect("issued")
        })
        .collect();
    assert!(
        fences.windows(2).all(|w| w[0] == w[1]),
        "one submission: {fences:?}"
    );
    r.dispatch(1, 1, 1);
    assert_eq!(r.readback_flushes(), 1);
    let budget = crate::readback2::FLUSHES_PER_FRAME as u64;
    for _ in 1..budget + 3 {
        r.copy_resource(stgs[0], src);
        r.readback_ahead(&region(stgs[0]), true, &mems[0]);
        r.dispatch(1, 1, 1);
    }
    assert_eq!(r.readback_flushes(), budget, "capped per frame");
    r.present(0, 0, 0, 0);
    r.copy_resource(stgs[1], src);
    r.readback_ahead(&region(stgs[1]), true, &mems[1]);
    r.dispatch(1, 1, 1);
    assert_eq!(
        r.readback_flushes(),
        budget + 1,
        "a Present starts a new frame's budget"
    );
    drain(&mut r, &gpu);
}

/// The ordering property over random call sequences, both arms: a Map (the wait on a
/// read-ahead's fence) never returns before the copy that feeds it has run, so its bytes
/// are what the source held at the copy, never older ones; with the switch on, a Map that
/// had to wait for its early-submitted copy ran no work recorded after that copy.
#[test]
fn maps_never_see_bytes_before_their_copy() {
    let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
    let mut rnd = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    // early-submission checks by the hook that submitted: [-, dispatch, draw]
    let mut strict = [0u32; 3];
    for case in 0..64 {
        let on = case % 2 == 1;
        let (mut r, gpu) = model(on);
        let src = buffer(&mut r, &[0u8; LEN]);
        let stgs: Vec<u32> = (0..4).map(|_| buffer(&mut r, &[0u8; LEN])).collect();
        drain(&mut r, &gpu);
        // CPU-side truth: the source's bytes as recorded so far.
        let mut truth = vec![0u8; LEN];
        // work recorded so far; pending Maps: (fence, memory, expected bytes, work recorded
        // before the copy, submitted early)
        let mut work = 0u64;
        let mut pending: Vec<(u64, Mapping, Vec<u8>, u64, usize)> = Vec::new();
        let mut last_copy: Option<usize> = None;
        let mut fill = 1u8;
        for _ in 0..200 {
            match rnd(8) {
                0 | 1 => {
                    fill = fill.wrapping_add(1).max(1);
                    let at = rnd(LEN as u64 / 2) as usize;
                    let n = 1 + rnd((LEN - at) as u64) as usize;
                    let bytes: Vec<u8> = (0..n).map(|i| fill.wrapping_add(i as u8)).collect();
                    r.update_buffer(src, at as u32, &bytes);
                    truth[at..at + n].copy_from_slice(&bytes);
                }
                2 if pending.len() < 6 => {
                    let s = stgs[rnd(stgs.len() as u64) as usize];
                    r.copy_resource(s, src);
                    let mem = readback_memory();
                    let f = r.readback_ahead(&region(s), true, &mem).expect("issued");
                    pending.push((f, mem, truth.clone(), work, 0));
                    last_copy = Some(pending.len() - 1);
                }
                3 | 4 => {
                    let flushes = r.readback_flushes();
                    let hook = 1 + rnd(2) as usize;
                    if hook == 1 {
                        r.dispatch(1, 1, 1);
                    } else {
                        r.draw(3, 1, 0, 0);
                    }
                    work += 1;
                    if let Some(i) = last_copy.take()
                        && r.readback_flushes() > flushes
                    {
                        // this and every copy sharing its fence went out early
                        let f = pending[i].0;
                        for p in pending.iter_mut().filter(|p| p.0 == f) {
                            p.4 = hook;
                        }
                    }
                }
                5 => {
                    r.present(0, 0, 0, 0);
                    last_copy = None;
                }
                _ if !pending.is_empty() => {
                    let (f, mem, expected, before, early) =
                        pending.remove(rnd(pending.len() as u64) as usize);
                    let waited = r.completed_fence() < f;
                    assert!(r.wait_completed(f), "case {case}");
                    let ran = gpu.lock().unwrap().work_done;
                    assert_eq!(&mem.as_slice()[..LEN], &expected[..], "case {case} on {on}");
                    assert!(ran >= before, "the copy's earlier work ran first");
                    if on && waited && early != 0 {
                        assert!(
                            ran <= before,
                            "case {case}: the wait ran work recorded after the copy \
                             ({ran} > {before})"
                        );
                        strict[early] += 1;
                    }
                    last_copy = None;
                }
                _ => {}
            }
        }
        drain(&mut r, &gpu);
        for (_, mem, expected, _, _) in pending {
            assert_eq!(
                &mem.as_slice()[..LEN],
                &expected[..],
                "case {case} at the end"
            );
        }
    }
    assert!(
        strict[1] > 5 && strict[2] > 5,
        "early-submission checks (dispatch, draw): {:?}",
        &strict[1..]
    );
}
