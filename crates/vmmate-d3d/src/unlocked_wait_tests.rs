//! F3 (`VMMATE_D3D_UNLOCKED_WAIT=1`): fence waits outside the recorder's lock, against a model
//! executor on its own thread (an in-order queue of buffer commands, fences reported when a
//! submission ran). The checks are deterministic where they can be: a gate holds the GPU at
//! a chosen fence, so "another thread takes the lock while the render thread waits" is
//! observed, not timed. The stress test mixes every kind of call on many threads and ends
//! under a deadline (a deadlock fails it instead of hanging).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use vmmate_gpucmd::cmd::{Box3, BufferDesc};
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext};

use crate::recorder::{Async, FenceTicket, Mapping, Recorder, Region, SharedWait};

enum Op {
    Create(u32, Vec<u8>),
    Update(u32, usize, Vec<u8>),
    Destroy(u32),
    Readback {
        res: u32,
        first: usize,
        addr: usize,
        len: usize,
    },
}

struct Model {
    c: Consumer,
    heap: usize,
    heap_len: usize,
    open: Vec<Op>,
    queue: VecDeque<(u64, Vec<Op>)>,
    bufs: HashMap<u32, Vec<u8>>,
    /// Readbacks of a buffer already destroyed (the ring's order makes this impossible).
    dead_reads: u64,
}

impl Model {
    fn collect(&mut self) {
        // SAFETY: test-only: the recorder owns the heap and outlives the executor thread;
        // payloads were written before the commit that published them.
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
                Any::Core(Cmd::Destroy { id }) => Op::Destroy(id),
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
                _ => continue,
            };
            self.open.push(op);
        }
        self.c.release();
    }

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
                    if let Some(b) = self.bufs.get_mut(&id) {
                        b[at..at + d.len()].copy_from_slice(&d);
                    }
                }
                Op::Destroy(id) => {
                    self.bufs.remove(&id);
                }
                Op::Readback {
                    res,
                    first,
                    addr,
                    len,
                } => {
                    let Some(b) = self.bufs.get(&res) else {
                        self.dead_reads += 1;
                        continue;
                    };
                    let src = &b[first..first + len];
                    // SAFETY: the reader keeps the mapping alive and reads it only after
                    // the fence below is reported (or retires it).
                    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, len) };
                }
            }
        }
        self.c.signal_fence(fence);
        true
    }
}

/// The executor thread and what the hooks share with it.
struct Exec {
    m: Mutex<Model>,
    wake: Condvar,
    done: (Mutex<()>, Condvar),
    stop: AtomicBool,
    /// Submissions above this fence are held back (u64::MAX: open).
    gate: AtomicU64,
    /// Time each submission takes on the "GPU".
    delay: Duration,
    /// Calls of the unlocked wait hook (a waiter blocked outside the lock).
    unlocked_waits: AtomicUsize,
    /// Calls of the recorder's own (locked) wait hook.
    locked_waits: AtomicUsize,
}

impl Exec {
    fn run(&self) {
        while !self.stop.load(Ordering::Acquire) {
            let mut m = self.m.lock().unwrap();
            m.collect();
            let ready = m
                .queue
                .front()
                .is_some_and(|&(f, _)| f <= self.gate.load(Ordering::Acquire));
            if ready {
                std::thread::sleep(self.delay);
                m.step();
                drop(m);
                let _g = self.done.0.lock().unwrap();
                self.done.1.notify_all();
            } else {
                let _ = self.wake.wait_timeout(m, Duration::from_millis(1)).unwrap();
            }
        }
    }

    fn kick(&self) {
        self.wake.notify_all();
    }

    fn wait(&self, cell: &vmmate_gpucmd::FenceCell, value: u64, ms: u32) -> u64 {
        let g = self.done.0.lock().unwrap();
        let _ = self
            .done
            .1
            .wait_timeout_while(g, Duration::from_millis(u64::from(ms)), |_| {
                cell.get() < value
            })
            .unwrap();
        cell.get()
    }
}

struct Rig {
    gpu: Arc<Mutex<Recorder>>,
    exec: Arc<Exec>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.exec.stop.store(true, Ordering::Release);
        self.exec.kick();
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

/// A recorder on the threaded model executor; `unlocked`: F3's wait hook set.
fn rig(unlocked: bool, delay: Duration) -> Rig {
    rig_with(unlocked, delay, crate::recorder::HEAP_SIZE)
}

/// [`rig`] with an upload heap of `heap_len` bytes.
fn rig_with(unlocked: bool, delay: Duration, heap_len: usize) -> Rig {
    let ring = Mapping::host(vmmate_gpucmd::ring::ring_bytes(
        crate::recorder::RING_CAPACITY,
    ));
    let heap = Mapping::host(heap_len);
    let mut r = Recorder::new(ring.expect("ring"), heap.expect("heap")).expect("recorder");
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    // SAFETY: the ring outlives the executor thread (Rig joins it before the recorder drops).
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let exec = Arc::new(Exec {
        m: Mutex::new(Model {
            c,
            heap: heap as usize,
            heap_len,
            open: Vec::new(),
            queue: VecDeque::new(),
            bufs: HashMap::new(),
            dead_reads: 0,
        }),
        wake: Condvar::new(),
        done: (Mutex::new(()), Condvar::new()),
        stop: AtomicBool::new(false),
        gate: AtomicU64::new(u64::MAX),
        delay,
        unlocked_waits: AtomicUsize::new(0),
        locked_waits: AtomicUsize::new(0),
    });
    let (e1, e2, e3) = (exec.clone(), exec.clone(), exec.clone());
    // the synchronous kick (a full ring) consumes what was committed, as magic_gpu_kick does
    r.set_kick(Box::new(move || e1.m.lock().unwrap().collect()));
    // SAFETY: the cells do not outlive the recorder (the hooks are dropped with it).
    let (c1, c2) = unsafe { (r.completed_cell(), r.completed_cell()) };
    r.set_async(Async {
        kick: Box::new(move |_| e2.kick()),
        wait: Box::new(move |v, ms| {
            e3.locked_waits.fetch_add(1, Ordering::Relaxed);
            e3.wait(&c1, v, ms)
        }),
    });
    r.set_frames_in_flight(2);
    if unlocked {
        let e = exec.clone();
        let w: SharedWait = Arc::new(move |v, ms| {
            e.unlocked_waits.fetch_add(1, Ordering::Relaxed);
            e.wait(&c2, v, ms)
        });
        r.set_unlocked_wait(Some(w));
    }
    assert!(r.supports_readback_memory());
    let e = exec.clone();
    let thread = Some(std::thread::spawn(move || e.run()));
    Rig {
        gpu: Arc::new(Mutex::new(r)),
        exec,
        thread,
    }
}

/// The face's lock scope (com.rs `rec`): `f` under the lock, its deferred wait after it.
fn scope<R>(gpu: &Arc<Mutex<Recorder>>, f: impl FnOnce(&mut Recorder) -> R) -> R {
    let (out, t) = {
        let mut r = gpu.lock().unwrap();
        r.begin_unlocked();
        let out = f(&mut r);
        (out, r.end_unlocked())
    };
    if let Some(t) = t {
        wait(gpu, &t);
    }
    out
}

fn wait(gpu: &Arc<Mutex<Recorder>>, t: &FenceTicket) -> bool {
    let _alive = gpu;
    // SAFETY: `gpu` keeps the issuing recorder alive for the call.
    unsafe { t.wait() }
}

fn create(r: &mut Recorder, bytes: &[u8]) -> u32 {
    r.create_buffer(
        BufferDesc {
            size: bytes.len() as u32,
            ..Default::default()
        },
        Some(bytes),
    )
}

const ALIGN: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;

unsafe fn free_aligned(p: *mut u8, len: usize) {
    // SAFETY: allocated by `host_mem` with exactly this size and alignment.
    unsafe { std::alloc::dealloc(p, std::alloc::Layout::from_size_align_unchecked(len, ALIGN)) }
}

/// Readback memory as the protocol wants it (address and length 16 KB multiples), poisoned:
/// a Map that returned before the GPU wrote it would see 0xEE.
fn host_mem(len: usize) -> Mapping {
    let len = len.next_multiple_of(ALIGN);
    let layout = std::alloc::Layout::from_size_align(len, ALIGN).expect("layout");
    // SAFETY: nonzero size.
    let p = unsafe { std::alloc::alloc(layout) };
    assert!(!p.is_null());
    // SAFETY: `p` is valid for `len` bytes; `free_aligned` releases it with the same layout.
    unsafe {
        std::ptr::write_bytes(p, 0xEE, len);
        Mapping::from_raw(p, len, free_aligned)
    }
}

fn region(id: u32, len: usize) -> Region {
    Region {
        resource: id,
        subresource: 0,
        extent: Box3 {
            right: len as u32,
            bottom: 1,
            back: 1,
            ..Default::default()
        },
        row_bytes: len,
        rows: 1,
        slices: 1,
        block: 1,
    }
}

/// Map(READ) as com.rs `readback_unlocked` does it: ticket under the lock, wait outside.
fn read_unlocked(gpu: &Arc<Mutex<Recorder>>, id: u32, len: usize) -> Option<Vec<u8>> {
    let mem = host_mem(len);
    let t = gpu
        .lock()
        .unwrap()
        .readback_ticket(&region(id, len), true, &mem)
        .ok()?;
    if !wait(gpu, &t) {
        gpu.lock().unwrap().retire_memory(mem);
        return None;
    }
    Some(mem.as_slice()[..len].to_vec())
}

/// A 64 KiB heap holds seven creates of this much initial data (above the 4 KiB inline limit);
/// an eighth does not fit until the GPU completed the fence after them.
const STAGED: usize = 8 << 10;

/// [`rig_with`] a 64 KiB heap and, with `space`, `VMMATE_RING_SPACE_WAIT=1`'s reserve, whose
/// fence waits count as unlocked waits (F3 itself stays off).
fn heap_rig(space: bool) -> Rig {
    let rig = rig_with(false, Duration::ZERO, 64 << 10);
    if space {
        let mut r = rig.gpu.lock().unwrap();
        r.set_ring_space_wait(true);
        let e = rig.exec.clone();
        // SAFETY: the cell does not outlive the recorder (the hook is dropped with it).
        let c = unsafe { r.completed_cell() };
        r.set_ring_reserve(Arc::new(move |v, ms| {
            e.unlocked_waits.fetch_add(1, Ordering::Relaxed);
            e.wait(&c, v, ms)
        }));
    }
    rig
}

/// Seven creates whose initial data fill the 64 KiB heap (none fenced yet).
fn fill_heap(gpu: &Arc<Mutex<Recorder>>) -> Vec<u32> {
    (0..7u8)
        .map(|i| create(&mut gpu.lock().unwrap(), &[i; STAGED]))
        .collect()
}

/// A create as com.rs `rec_staged` makes it: heap room awaited with the lock released.
fn create_with_room(gpu: &Arc<Mutex<Recorder>>, byte: u8) -> Option<u32> {
    crate::recorder::with_heap_room(
        crate::recorder::heap_need([STAGED]),
        |r| create(r, &[byte; STAGED]),
        |f| Some(scope(gpu, |r| f(r))),
        |t| wait(gpu, t),
    )
}

/// Spins until `cond` holds (2 s at most).
fn until(cond: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

/// Main's behaviour (switch off): a Present's frame-latency wait holds the recorder, so
/// another thread's CreateBuffer cannot start until the GPU finished.
#[test]
fn locked_waits_hold_the_recorder() {
    let rig = rig(false, Duration::ZERO);
    rig.exec.gate.store(0, Ordering::Release);
    let g = rig.gpu.clone();
    let render = std::thread::spawn(move || {
        for _ in 0..3 {
            scope(&g, |r| r.present(1, 0, 0, 0));
        }
    });
    assert!(
        until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0),
        "the third Present waits for the first frame"
    );
    assert!(
        matches!(rig.gpu.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
        "holding the lock while the GPU is gated"
    );
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    render.join().unwrap();
}

/// GI1 FFXV (VMMATE_D3D11_GPU_INDIRECT=1): Wine reported app critical sections blocked for 5 s
/// and more and the log had no line of ours. A thread that waits [`crate::stall::STALL`] or
/// more for the recorder lock while its holder sits in a locked fence wait says so: its own
/// wait, the holder's thread and that fence wait, even when the holder took the lock again after
/// the fence wait (std's Mutex lets it barge). Deterministic: the waiter
/// blocks only once the holder is in its fence wait, and the GPU is held until the waiter has
/// waited twice the threshold (100 ms in tests).
#[test]
fn a_stalled_recorder_lock_names_its_holder_and_its_fence_wait() {
    use crate::unlocked_wait::{Which, lock};
    for retakes in [1usize, 3, 2000] {
        crate::stall::reset();
        let rig = rig(false, Duration::ZERO);
        rig.exec.gate.store(0, Ordering::Release);
        let g = rig.gpu.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let render = std::thread::spawn(move || {
            tx.send(crate::stall::tid()).unwrap();
            for _ in 0..3 {
                lock(&g, Which::Recorder).unwrap().present(1, 0, 0, 0);
            }
            for _ in 0..retakes {
                drop(lock(&g, Which::Recorder).unwrap());
            }
        });
        let holder = rx.recv().unwrap();
        assert!(
            until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0),
            "the third Present waits for the first frame under the lock"
        );
        let e = rig.exec.clone();
        let opener = std::thread::spawn(move || {
            std::thread::sleep(crate::stall::STALL * 2);
            e.gate.store(u64::MAX, Ordering::Release);
            e.kick();
        });
        drop(lock(&rig.gpu, Which::Recorder).unwrap());
        opener.join().unwrap();
        render.join().unwrap();
        let l = crate::stall::lines();
        assert_eq!(l.len(), 1, "{retakes} retakes: {l:?}");
        let held = format!("; thread {holder:04x} waited 0.");
        let fence = " s for a GPU fence while holding it, ending inside this wait; contended wait ";
        assert!(
            l[0].contains(" s for the recorder lock (held by thread ")
                && l[0].contains(&held)
                && l[0].contains(fence),
            "{retakes} retakes: {}",
            l[0]
        );
    }
}

/// F3: the frame-latency wait runs after the lock is released; while the GPU is held back,
/// another thread creates and fills buffers.
#[test]
fn present_wait_leaves_the_lock() {
    let rig = rig(true, Duration::ZERO);
    rig.exec.gate.store(0, Ordering::Release);
    let g = rig.gpu.clone();
    let render = std::thread::spawn(move || {
        for _ in 0..3 {
            scope(&g, |r| r.present(1, 0, 0, 0));
        }
    });
    assert!(
        until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0),
        "the render thread waits through the unlocked hook"
    );
    for i in 0..16u8 {
        let mut r = rig
            .gpu
            .try_lock()
            .expect("the recorder is free while the render thread waits");
        create(&mut r, &[i; 64]);
    }
    assert!(
        !render.is_finished(),
        "the render thread still waits for the GPU"
    );
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    render.join().unwrap();
}

/// BET-STALL S9 (`VMMATE_D3D12_APP_LATENCY=1`): the queue thread records Presents with no
/// frame-latency wait of its own (latency 16, a backstop) and hands out a ticket per frame; the
/// app's thread waits on a ticket with no recorder lock, so the queue thread keeps recording,
/// with F3 off. Without the hook there are no tickets (today's wait stays).
#[test]
fn present_tickets_move_the_latency_wait_to_the_apps_thread() {
    let rig = rig(false, Duration::ZERO);
    rig.exec.gate.store(0, Ordering::Release);
    {
        let mut r = rig.gpu.lock().unwrap();
        r.present(1, 0, 0, 0);
        assert!(r.present_ticket().is_none(), "no hook, no ticket");
        // SAFETY: the cell does not outlive the recorder (the hook is dropped with it).
        let cell = unsafe { r.completed_cell() };
        let e = rig.exec.clone();
        let w: SharedWait = Arc::new(move |v, ms| {
            e.unlocked_waits.fetch_add(1, Ordering::Relaxed);
            e.wait(&cell, v, ms)
        });
        r.set_app_wait(Some(w));
    }
    // the queue thread: five Presents on a GPU that completes nothing, none of them waits
    let t0 = std::time::Instant::now();
    let mut tickets = Vec::new();
    for _ in 0..5 {
        let mut r = rig.gpu.lock().unwrap();
        r.set_frames_in_flight(16);
        r.present(1, 0, 0, 0);
        tickets.push(r.present_ticket().expect("a ticket per Present"));
    }
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "recording never waited"
    );
    assert_eq!(rig.exec.locked_waits.load(Ordering::Relaxed), 0);
    assert!(tickets.windows(2).all(|w| w[0].value() < w[1].value()));
    assert!(tickets.iter().all(|t| !t.done()));
    // the app's thread waits for the first frame
    let g = rig.gpu.clone();
    let first = tickets.remove(0);
    let app = std::thread::spawn(move || wait(&g, &first));
    assert!(
        until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0),
        "the app's thread waits through the hook"
    );
    for i in 0..8u8 {
        let mut r = rig
            .gpu
            .try_lock()
            .expect("the recorder is free while the app waits");
        create(&mut r, &[i; 64]);
    }
    assert!(!app.is_finished(), "the app still waits for its frame");
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    assert!(app.join().unwrap(), "the frame completed");
}

/// Three Presents on a closed gate from a render thread (frames in flight 2: the third waits
/// for frame 1).
fn presenting(rig: &Rig) -> std::thread::JoinHandle<()> {
    let g = rig.gpu.clone();
    std::thread::spawn(move || {
        for _ in 0..3 {
            scope(&g, |r| r.present(1, 0, 0, 0));
        }
    })
}

/// `VMMATE_RING_SPACE_WAIT=1` without F3: the frame-latency wait leaves the lock through the
/// reserve, so another thread records meanwhile. Order: the waiting Present and its fence were
/// submitted before the lock was released (everything recorded meanwhile follows it), and the
/// render thread still returns only after frame 1 completed.
#[test]
fn present_wait_leaves_the_lock_with_the_reserve() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    let render = presenting(&rig);
    assert!(
        until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0),
        "the render thread waits through the reserve"
    );
    for i in 0..16u8 {
        let mut r = rig
            .gpu
            .try_lock()
            .expect("the recorder is free while the render thread waits");
        assert_eq!(r.submitted_fence(), 3, "the third Present is in the ring");
        create(&mut r, &[i; 64]);
    }
    assert!(
        !render.is_finished(),
        "the render thread still waits for frame 1"
    );
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    render.join().unwrap();
    let r = rig.gpu.lock().unwrap();
    assert!(r.completed_fence() >= 1);
    assert_eq!(rig.exec.locked_waits.load(Ordering::Relaxed), 0);
    let ss = r.space_stats();
    assert_eq!(ss.present_waits, 1);
    assert!(ss.present_wait_ns > 0 && ss.present_wait_max_ns == ss.present_wait_ns);
    assert!(r.kick_line().ends_with(&format!(
        "present_waits=1 present_wait_ms={0} present_wait_max_ms={0}",
        ss.present_wait_ns / 1_000_000
    )));
}

/// A hung GPU when the Present is recorded: today's locked wait (no unlocked one first), as a
/// heap ticket does.
#[test]
fn present_on_a_hung_gpu_takes_the_locked_wait() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    rig.exec.m.lock().unwrap().c.set_gpu_hung(true);
    let render = presenting(&rig);
    assert!(until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0));
    assert!(matches!(
        rig.gpu.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    render.join().unwrap();
    assert_eq!(rig.exec.unlocked_waits.load(Ordering::Relaxed), 0);
    assert_eq!(rig.gpu.lock().unwrap().space_stats().present_waits, 0);
}

/// The GPU hangs (or the executor reports an error) during the unlocked frame-latency wait:
/// it ends at its next check, not at 10 s, and nothing waits again under the lock.
#[test]
fn an_unlocked_present_wait_ends_on_a_hung_gpu_or_an_executor_error() {
    for error in [false, true] {
        let rig = heap_rig(true);
        rig.exec.gate.store(0, Ordering::Release);
        let render = presenting(&rig);
        assert!(until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0));
        let t0 = Instant::now();
        if error {
            let base = rig.gpu.lock().unwrap().ring_memory().0;
            // SAFETY: ring.rs OFF_STATUS, a 4-aligned u32 in the live ring's header.
            let status = unsafe { &*(base.add(264) as *const std::sync::atomic::AtomicU32) };
            status.store(1, Ordering::Release);
        } else {
            rig.exec.m.lock().unwrap().c.set_gpu_hung(true);
        }
        render.join().unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "error {error}: not the 10 s bound"
        );
        assert_eq!(
            rig.exec.locked_waits.load(Ordering::Relaxed),
            0,
            "error {error}"
        );
        assert_eq!(rig.gpu.lock().unwrap().space_stats().present_waits, 1);
        rig.exec.gate.store(u64::MAX, Ordering::Release);
        rig.exec.kick();
    }
}

/// The executor is gone: the unlocked frame-latency wait ends at once, with no second wait
/// under the lock.
#[test]
fn present_wait_ends_when_the_executor_is_gone() {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the consumer lives no longer than the recorder (same scope, declared after).
    let _c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let locked = Arc::new(AtomicUsize::new(0));
    let l = locked.clone();
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(move |_, _| {
            l.fetch_add(1, Ordering::Relaxed);
            u64::MAX
        }),
    });
    r.set_frames_in_flight(2);
    r.set_ring_space_wait(true);
    let calls = Arc::new(AtomicUsize::new(0));
    let k = calls.clone();
    r.set_ring_reserve(Arc::new(move |_, _| {
        k.fetch_add(1, Ordering::Relaxed);
        u64::MAX
    }));
    let gpu = Arc::new(Mutex::new(r));
    let t0 = Instant::now();
    for _ in 0..3 {
        scope(&gpu, |r| r.present(1, 0, 0, 0));
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "no 10 s loop");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "one unlocked wait");
    assert_eq!(locked.load(Ordering::Relaxed), 0, "none under the lock");
}

/// F3: a Map(READ)'s wait leaves the lock; a buffer created, written and destroyed by
/// another thread meanwhile does not disturb the bytes, which are the GPU's at the readback.
#[test]
fn readback_wait_leaves_the_lock_and_reads_the_right_bytes() {
    let rig = rig(true, Duration::ZERO);
    let id = create(&mut rig.gpu.lock().unwrap(), &[7; 256]);
    rig.gpu.lock().unwrap().flush();
    let fence = rig.gpu.lock().unwrap().submitted_fence();
    rig.exec.gate.store(fence, Ordering::Release);
    let g = rig.gpu.clone();
    let reader = std::thread::spawn(move || read_unlocked(&g, id, 256));
    assert!(until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0));
    {
        let mut r = rig.gpu.try_lock().expect("free while the reader waits");
        let other = create(&mut r, &[1; 128]);
        r.update_buffer(id, 0, &[9; 16]); // after the readback: not in its bytes
        r.destroy(other);
        r.destroy(id); // Release on another thread while the Map waits
        r.flush();
    }
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    let bytes = reader.join().unwrap().expect("read back");
    assert_eq!(bytes, vec![7; 256]);
    assert_eq!(rig.exec.m.lock().unwrap().dead_reads, 0);
}

/// `VMMATE_RING_SPACE_WAIT=1`: a create whose initial data finds the upload heap full waits for
/// the oldest heap fence with the recorder lock released (its ticket taken before the create
/// changed anything), so another thread creates and releases buffers meanwhile, including the
/// one whose heap range the waiting create reuses next. That range is handed out only after the
/// fence after its last use completed (the create still waits while the GPU is held), and every
/// buffer ends with its own bytes.
#[test]
fn heap_full_create_waits_without_the_lock() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    let ids = fill_heap(&rig.gpu);
    let g = rig.gpu.clone();
    let creator = std::thread::spawn(move || create_with_room(&g, 0xC5));
    assert!(
        until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0),
        "the create waits for heap room through the unlocked hook"
    );
    {
        let mut r = rig
            .gpu
            .try_lock()
            .expect("the recorder is free while the create waits for heap room");
        let small = create(&mut r, &[1; 64]);
        r.destroy(ids[0]); // the buffer whose heap range the waiting create takes next
        r.destroy(small);
    }
    assert!(
        !creator.is_finished(),
        "the heap is not free before its fence"
    );
    assert_eq!(rig.exec.locked_waits.load(Ordering::Relaxed), 0);
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    let id = creator.join().unwrap().expect("created");
    assert_eq!(
        rig.exec.locked_waits.load(Ordering::Relaxed),
        0,
        "no heap wait under the lock"
    );
    assert_eq!(rig.gpu.lock().unwrap().stats().heap_full_waits, 1);
    assert!(scope(&rig.gpu, |r| {
        r.flush();
        let f = r.submitted_fence();
        r.wait_completed(f)
    }));
    let m = rig.exec.m.lock().unwrap();
    assert_eq!(m.bufs.get(&id), Some(&vec![0xC5; STAGED]));
    assert!(!m.bufs.contains_key(&ids[0]));
    for (i, id) in ids.iter().enumerate().skip(1) {
        assert_eq!(m.bufs.get(id), Some(&vec![i as u8; STAGED]), "buffer {i}");
    }
}

/// Switch off (today): the same create waits for heap room under the recorder lock.
#[test]
fn heap_full_create_holds_the_lock_with_the_switch_off() {
    let rig = heap_rig(false);
    rig.exec.gate.store(0, Ordering::Release);
    fill_heap(&rig.gpu);
    let g = rig.gpu.clone();
    let creator = std::thread::spawn(move || create_with_room(&g, 0xC5));
    assert!(
        until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0),
        "the create waits through the recorder's own (locked) hook"
    );
    assert!(
        matches!(rig.gpu.try_lock(), Err(std::sync::TryLockError::WouldBlock)),
        "holding the lock while the GPU is gated"
    );
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    assert!(creator.join().unwrap().is_some());
    assert_eq!(rig.exec.unlocked_waits.load(Ordering::Relaxed), 0);
}

/// A hung GPU (the consumer's hung word): no unlocked heap wait, the create takes today's locked
/// wait straight away, so its worst case stays that one 10 s wait.
#[test]
fn heap_full_create_on_a_hung_gpu_takes_only_the_locked_wait() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    rig.exec.m.lock().unwrap().c.set_gpu_hung(true);
    fill_heap(&rig.gpu);
    let g = rig.gpu.clone();
    let creator = std::thread::spawn(move || create_with_room(&g, 0xC5));
    assert!(
        until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0),
        "the create waits through the recorder's own (locked) hook"
    );
    assert!(matches!(
        rig.gpu.try_lock(),
        Err(std::sync::TryLockError::WouldBlock)
    ));
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    assert!(creator.join().unwrap().is_some());
    assert_eq!(
        rig.exec.unlocked_waits.load(Ordering::Relaxed),
        0,
        "no unlocked wait before the locked one"
    );
    assert_eq!(rig.gpu.lock().unwrap().stats().heap_full_waits, 1);
}

/// The GPU hangs (or the executor reports an error) while a create waits for heap room
/// unlocked: the wait ends at its next check, not at its 10 s bound, and the create runs
/// under the lock without a second heap wait, while the GPU is still held.
#[test]
fn an_unlocked_heap_wait_ends_on_a_hung_gpu_or_an_executor_error() {
    for error in [false, true] {
        let rig = heap_rig(true);
        rig.exec.gate.store(0, Ordering::Release);
        fill_heap(&rig.gpu);
        let g = rig.gpu.clone();
        let creator = std::thread::spawn(move || create_with_room(&g, 0xC5));
        assert!(until(|| rig.exec.unlocked_waits.load(Ordering::Relaxed) > 0));
        let t0 = Instant::now();
        if error {
            let base = rig.gpu.lock().unwrap().ring_memory().0;
            // SAFETY: ring.rs OFF_STATUS, a 4-aligned u32 in the live ring's header.
            let status = unsafe { &*(base.add(264) as *const std::sync::atomic::AtomicU32) };
            status.store(1, Ordering::Release);
        } else {
            rig.exec.m.lock().unwrap().c.set_gpu_hung(true);
        }
        assert!(creator.join().unwrap().is_some_and(|id| id != 0));
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "error {error}: not the 10 s bound"
        );
        assert_eq!(
            rig.exec.locked_waits.load(Ordering::Relaxed),
            0,
            "error {error}"
        );
        assert_eq!(rig.gpu.lock().unwrap().stats().heap_full_waits, 1);
        rig.exec.gate.store(u64::MAX, Ordering::Release);
        rig.exec.kick();
    }
}

/// A retry scope whose check gives no ticket while the heap is still full (here: the GPU hung
/// after a wait that ended): the create takes the locked wait without counting the full heap
/// a second time or fencing it again.
#[test]
fn a_retry_without_a_ticket_does_not_count_the_full_heap_again() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    fill_heap(&rig.gpu);
    let (g, exec) = (rig.gpu.clone(), rig.exec.clone());
    let creator = std::thread::spawn(move || {
        let mut scopes = 0;
        crate::recorder::with_heap_room(
            crate::recorder::heap_need([STAGED]),
            |r| create(r, &[0xC5; STAGED]),
            |f| {
                scopes += 1;
                if scopes == 2 {
                    exec.m.lock().unwrap().c.set_gpu_hung(true);
                }
                Some(scope(&g, |r| f(r)))
            },
            |_| true,
        )
    });
    assert!(until(|| rig.exec.locked_waits.load(Ordering::Relaxed) > 0));
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    assert!(creator.join().unwrap().is_some_and(|id| id != 0));
    assert_eq!(rig.gpu.lock().unwrap().stats().heap_full_waits, 1);
}

/// An unlocked heap wait that gives up (its 10 s bound, here answered at once): the create runs
/// under the lock without a second heap wait, so it never waits twice; the full heap is
/// counted once and fenced once.
#[test]
fn a_heap_wait_that_gave_up_is_not_waited_again_under_the_lock() {
    let rig = heap_rig(true);
    rig.exec.gate.store(0, Ordering::Release);
    fill_heap(&rig.gpu);
    let t0 = Instant::now();
    let id = crate::recorder::with_heap_room(
        crate::recorder::heap_need([STAGED]),
        |r| create(r, &[0xC5; STAGED]),
        |f| Some(scope(&rig.gpu, |r| f(r))),
        |_| false,
    );
    assert!(id.is_some_and(|id| id != 0));
    assert!(t0.elapsed() < Duration::from_secs(2), "no second wait");
    assert_eq!(rig.exec.locked_waits.load(Ordering::Relaxed), 0);
    let st = rig.gpu.lock().unwrap().stats();
    assert_eq!((st.heap_full_waits, st.fence), (1, 1));
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
}

/// The executor is gone: the heap-room wait ends at once, and the create runs under the lock
/// as it would have without the switch (whose heap wait also ends at once), in two scopes.
#[test]
fn heap_room_wait_ends_when_the_executor_is_gone() {
    let ring = Mapping::host(vmmate_gpucmd::ring::ring_bytes(
        crate::recorder::RING_CAPACITY,
    ));
    let mut r = Recorder::new(ring.expect("ring"), host_mem(64 << 10)).expect("recorder");
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(|_, _| u64::MAX),
    });
    r.set_ring_space_wait(true);
    let calls = Arc::new(AtomicUsize::new(0));
    let k = calls.clone();
    r.set_ring_reserve(Arc::new(move |_, _| {
        k.fetch_add(1, Ordering::Relaxed);
        u64::MAX
    }));
    let gpu = Arc::new(Mutex::new(r));
    fill_heap(&gpu);
    let t0 = Instant::now();
    let scopes = AtomicUsize::new(0);
    let id = crate::recorder::with_heap_room(
        crate::recorder::heap_need([STAGED]),
        |r| create(r, &[0xC5; STAGED]),
        |f| {
            scopes.fetch_add(1, Ordering::Relaxed);
            Some(scope(&gpu, |r| f(r)))
        },
        |t| wait(&gpu, t),
    );
    assert!(id.is_some_and(|id| id != 0));
    assert!(t0.elapsed() < Duration::from_secs(2), "no 10 s loop");
    assert_eq!(scopes.load(Ordering::Relaxed), 2, "ticket, then the create");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "one unlocked wait");
    let st = gpu.lock().unwrap().stats();
    assert_eq!(
        (st.heap_full_waits, st.fence),
        (1, 1),
        "the fallback neither counts the full heap nor fences it again"
    );
}

/// The executor is gone: the unlocked wait ends at once with false, and the memory is
/// handed to the recorder (retired) instead of being freed under a GPU that may write it.
#[test]
fn unlocked_wait_gives_up_when_the_executor_is_gone() {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the consumer lives no longer than the recorder (same scope, declared after).
    let _c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let calls = Arc::new(AtomicUsize::new(0));
    let k = calls.clone();
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(|_, _| u64::MAX),
    });
    r.set_unlocked_wait(Some(Arc::new(move |_, _| {
        k.fetch_add(1, Ordering::Relaxed);
        u64::MAX
    })));
    let id = create(&mut r, &[1; 64]);
    let gpu = Arc::new(Mutex::new(r));
    let t0 = Instant::now();
    assert_eq!(read_unlocked(&gpu, id, 64), None);
    assert!(t0.elapsed() < Duration::from_secs(2), "no 10 s loop");
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

/// The scope's bookkeeping: outside a scope, or without the hook, a deferred wait is an
/// ordinary locked wait; inside, the latest fence is the one left for the end, and a fence
/// already complete leaves nothing.
#[test]
fn deferred_waits_keep_the_latest_fence() {
    let rig = rig(true, Duration::ZERO);
    rig.exec.gate.store(0, Ordering::Release);
    let (a, b) = {
        let mut r = rig.gpu.lock().unwrap();
        create(&mut r, &[1; 64]);
        r.flush();
        let a = r.submitted_fence();
        create(&mut r, &[2; 64]);
        r.flush();
        (a, r.submitted_fence())
    };
    let t = {
        let mut r = rig.gpu.lock().unwrap();
        r.begin_unlocked();
        assert!(r.wait_completed_after(b, 0));
        assert!(r.wait_completed_after(a, 0));
        r.end_unlocked().expect("a ticket")
    };
    assert_eq!(t.value(), b, "the latest fence covers the earlier one");
    assert!(!t.done());
    assert!(
        rig.gpu.lock().unwrap().end_unlocked().is_none(),
        "taken once"
    );
    rig.exec.gate.store(u64::MAX, Ordering::Release);
    rig.exec.kick();
    assert!(wait(&rig.gpu, &t));
    let mut r = rig.gpu.lock().unwrap();
    r.begin_unlocked();
    assert!(r.wait_completed_after(a, 0));
    assert!(
        r.end_unlocked().is_none(),
        "already complete: nothing to wait for"
    );
    let id = create(&mut r, &[3; 64]);
    let f = r.work_fence();
    assert!(r.wait_completed_after(f, 0), "outside a scope: waits here");
    assert!(r.completed_fence() >= f);
    let _ = id;
}

/// Many threads at once: a render thread presenting with frame-latency waits and reading
/// back, threads creating, writing and destroying buffers, and readers mapping buffers of
/// their own, on an executor that takes time per submission. Every readback returns the
/// bytes the GPU had; the run ends under a deadline (no deadlock).
#[test]
fn stress_many_threads_no_deadlock_and_right_bytes() {
    for unlocked in [true, false] {
        let rig = rig(unlocked, Duration::from_micros(50));
        let stop = Arc::new(AtomicBool::new(false));
        let errors = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let mut threads = Vec::new();
        for t in 0..9u8 {
            let (g, stop, errors, reads) =
                (rig.gpu.clone(), stop.clone(), errors.clone(), reads.clone());
            threads.push(std::thread::spawn(move || {
                let mut n = 0u32;
                while !stop.load(Ordering::Relaxed) && n < 1000 {
                    n += 1;
                    let v = t.wrapping_mul(31).wrapping_add(n as u8);
                    match t % 3 {
                        // render thread: frame-latency waits and a readback of its own buffer
                        0 => {
                            let id = scope(&g, |r| {
                                let id = create(r, &[v; 96]);
                                r.present(1, 0, 0, 0);
                                id
                            });
                            match read_unlocked(&g, id, 96) {
                                Some(b) => {
                                    reads.fetch_add(1, Ordering::Relaxed);
                                    if b != vec![v; 96] {
                                        errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                None if unlocked => {
                                    errors.fetch_add(1, Ordering::Relaxed);
                                }
                                None => {}
                            }
                            scope(&g, |r| r.destroy(id));
                        }
                        // creators: create, write, destroy (D3D11 device calls on loader threads)
                        1 => scope(&g, |r| {
                            let id = create(r, &[v; 4096]);
                            r.update_buffer(id, 0, &[v; 32]);
                            r.destroy(id);
                        }),
                        // readers that release the buffer right after the Map
                        _ => {
                            let id = scope(&g, |r| create(r, &[v; 200]));
                            let got = read_unlocked(&g, id, 200);
                            scope(&g, |r| r.destroy(id));
                            if let Some(b) = got {
                                reads.fetch_add(1, Ordering::Relaxed);
                                if b != vec![v; 200] {
                                    errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                    }
                }
            }));
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        for h in threads {
            while !h.is_finished() {
                assert!(
                    Instant::now() < deadline,
                    "deadlock: a thread did not finish (unlocked {unlocked})"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            h.join().unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        assert_eq!(errors.load(Ordering::Relaxed), 0, "unlocked {unlocked}");
        if unlocked {
            assert!(
                reads.load(Ordering::Relaxed) >= 6000,
                "every readback ran: {}",
                reads.load(Ordering::Relaxed)
            );
        }
        assert_eq!(rig.exec.m.lock().unwrap().dead_reads, 0);
    }
}
