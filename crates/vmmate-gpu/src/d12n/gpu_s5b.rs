//! GPU probe for S5b: a COMPUTE queue's native list through the real
//! `Executor` with async lanes on, from a record stream as the front sends it (lane brackets,
//! LaneSignal and LaneWait, ListClosed, Execute12). The direct queue's work is held behind a CPU
//! gate the test encodes into lane 0's buffer. A group behind it blocks the test's thread, so
//! another thread opens the gate ([`open_later`]): a missing wait shows as a run that came back
//! before that or as a copy that read stale data. `#[ignore]`, in a child with validation on:
//!   scripts/with-lock.sh gpu-tests scripts/nocrash.sh cargo test -p vmmate-gpu --lib \
//!     -- --test-threads=1 --include-ignored --nocapture d12n::gpu_s5b::

use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmmate_gpucmd::cmd::{ArenaRange, BufferDesc, ListRef};
use vmmate_gpucmd::cmd12::{self, Cmd12};
use vmmate_gpucmd::{Any, Cmd, Consumer, Data, Ext, List, OwnedRing, Producer, hello_flags};
use vmmate_metal as mtl;

use super::mtl4::gpu::{CHILD, must_pass};
use crate::Executor;

const SRC: u32 = 1;
const DST: u32 = 2;
const OUT: u32 = 3;
const DST2: u32 = 4;
/// The buffer the horizon probe moves to producer memory.
const MV: u32 = 6;
const OUT2: u32 = 5;
const L1: u32 = 100;
const L2: u32 = 101;
const L3: u32 = 102;
const LEN: u64 = 256;
/// D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_UNORDERED_ACCESS: plain GPU buffers.
const BIND: u32 = 0x8 | 0x80;
/// Where readbacks land in the upload heap.
const RB: u64 = 1 << 20;

struct Rig {
    _ring: OwnedRing,
    p: Producer,
    c: Consumer,
    ex: Executor,
    heap: Vec<u8>,
    /// Upload offset of the next CreateBuffer init.
    up: u64,
    errors: Arc<Mutex<Vec<String>>>,
}

impl Rig {
    fn new(dev: &mtl::Device) -> Rig {
        let mut ring = OwnedRing::new(1 << 20).unwrap();
        // SAFETY: the ring's memory outlives both ends (kept in the Rig).
        let p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above.
        let c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        let mut ex = Executor::new(dev.clone()).expect("executor");
        let errors = Arc::new(Mutex::new(Vec::new()));
        let sink = errors.clone();
        ex.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.to_string())));
        Rig {
            _ring: ring,
            p,
            c,
            ex,
            heap: vec![0; 2 << 20],
            up: 0,
            errors,
        }
    }

    fn run(&mut self, cmds: &[Any<'_>]) {
        for c in cmds {
            self.p.try_push(c).expect("ring has room");
        }
        self.p.commit();
        self.ex
            .drain_mut(&mut self.c, &mut self.heap, &mut |_| {})
            .expect("no ring error");
        let e = std::mem::take(&mut *self.errors.lock().unwrap());
        assert!(e.is_empty(), "executor errors: {e:?}");
    }

    fn buffer(&mut self, id: u32, value: u32) -> Any<'static> {
        let at = self.up as usize;
        self.heap[at..at + LEN as usize]
            .copy_from_slice(&[value.to_le_bytes(); LEN as usize / 4].concat());
        self.up += LEN;
        Cmd::CreateBuffer {
            id,
            desc: BufferDesc {
                size: LEN as u32,
                bind_flags: BIND,
                ..Default::default()
            },
            init: Data::Heap {
                offset: at as u64,
                len: LEN,
            },
        }
        .into()
    }

    fn read(&mut self, id: u32) -> Vec<u32> {
        let fence = self.p.completed_fence() + 1;
        self.run(&[
            Ext::Readback {
                resource: id,
                subresource: 0,
                src_box: None,
                offset: RB,
                len: LEN,
                row_pitch: 0,
                depth_pitch: 0,
            }
            .into(),
            Cmd::Fence { value: fence }.into(),
        ]);
        let end = Instant::now() + Duration::from_secs(10);
        while self.p.completed_fence() < fence {
            assert!(Instant::now() < end, "fence {fence} not completed");
            self.run(&[]);
        }
        let at = RB as usize;
        self.heap[at..at + LEN as usize]
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect()
    }

    /// The current lane's next commands wait for the CPU gate (as real work would keep that
    /// queue busy), encoded into the executor's current buffer.
    fn hold(&mut self, gate: &mtl::SharedEvent, value: u64) {
        self.ex.end_encoder();
        assert!(
            self.ex.main_buffer().encode_wait_timeout(
                gate,
                value,
                vmmate_gpucmd::asyncq::WAIT_TIMEOUT_S
            ),
            "the bounded event wait"
        );
    }

    /// Inside a lane-1 bracket: whether everything committed to lane 1 has ended. A native group
    /// there may not start before.
    fn lane1_ended(&self) -> bool {
        let (tail, _) = self.ex.lane_state().expect("lanes");
        let (event, value) = self.ex.mtl4_lane1_wait().expect("work on lane 1");
        assert_eq!(
            value, tail,
            "a group here waits for lane 1's committed tail"
        );
        event.signaled_value() >= tail
    }

    /// Waits (bounded) until MTL4 group `serial` finished.
    fn finished(&self, serial: u64) {
        let end = Instant::now() + Duration::from_secs(5);
        while self.group().1 < serial {
            assert!(Instant::now() < end, "GPU timeout (group {serial})");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The last MTL4 group's serial and the gate event's value (the last group that finished).
    fn group(&self) -> (u64, u64) {
        let s = self
            .ex
            .n12
            .as_ref()
            .expect("native side")
            .native
            .last_mtl4_serial();
        (s, self.ex.n12_lane_waited().expect("native side").1)
    }
}

/// Opens `gate` from another thread a little later. Start it before the run whose native group
/// waits for the held work: that run blocks. Gives the time right before the gate opened.
fn open_later(gate: &mtl::SharedEvent, value: u64) -> std::thread::JoinHandle<Instant> {
    let gate = gate.retained();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let at = Instant::now();
        gate.signal(value);
        at
    })
}

/// A list as the producer's arena holds it.
fn arena(cmds: &[Cmd12]) -> Vec<u32> {
    let mut bytes = Vec::new();
    let mut w = cmd12::Writer::new(&mut bytes);
    for c in cmds {
        w.push(c).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
    }
    bytes
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn copy(dst: u32, src: u32) -> Cmd12<'static> {
    Cmd12::CopyBuffer {
        dst,
        dst_offset: 0,
        src,
        src_offset: 0,
        size: LEN,
    }
}

fn lane(lane: u8) -> Any<'static> {
    Ext::QueueLane { lane }.into()
}

/// ExecuteCommandLists of `list` on a queue of D3D12 type `queue`.
fn exec12(queue: u32, list: u32) -> Any<'static> {
    Ext::Execute12 {
        queue,
        lists: List::Slice(
            Vec::from([ListRef {
                list,
                generation: 1,
            }])
            .leak(),
        ),
    }
    .into()
}

/// Per round: the direct queue's held work and its Signal, the compute queue's Wait on it, the
/// Execute12 of a copy list, its Signal, the direct queue's Wait on that and a direct copy of the
/// group's output (the order the front sends for ExecuteCommandLists on a compute queue between
/// two cross-queue fences). Then a compute segment demoted to lane 0 before its Execute12.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn executor_orders_a_compute_queue_list_with_both_lanes() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5b::executor_orders_a_compute_queue_list_with_both_lanes");
    }
    // SAFETY: this child runs this one test, before any executor exists; nothing reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("VMMATE_D3D12_ASYNC_COMPUTE", "1");
        std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1");
        std::env::set_var("VMMATE_D3D12_MTL4_CQUEUE", "0");
    }
    let dev = mtl::Device::system_default().expect("Metal device");
    if let Some(why) = dev.mtl4_commands_unavailable() {
        println!("FACT d12n-s5b executor: skipped, no Metal 4 command buffers: {why}");
        return;
    }
    let mut rig = Rig::new(&dev);
    let flags = rig.ex.gpu_hello().flags;
    assert!(
        flags & hello_flags::ASYNC_COMPUTE != 0 && flags & hello_flags::D3D12_MTL4 != 0,
        "lanes and native lists offered: {flags:#x}"
    );
    assert_eq!(
        flags & hello_flags::D3D12_MTL4_LANES,
        0,
        "CQUEUE=0: no lane-1 Execute12 offered, so the front replays those lists"
    );
    // SAFETY: as above (one test, one thread).
    unsafe { std::env::set_var("VMMATE_D3D12_MTL4_CQUEUE", "1") };
    assert_ne!(
        rig.ex.gpu_hello().flags & hello_flags::D3D12_MTL4_LANES,
        0,
        "CQUEUE=1 with lanes: offered"
    );
    // the producer's memory: the two lists' arenas and their verdict and device words
    let lists = [
        arena(&[copy(DST, SRC)]),
        arena(&[copy(OUT2, DST2)]),
        arena(&[copy(OUT, DST)]),
    ];
    let words: Vec<AtomicU64> = (0..5).map(|_| AtomicU64::new(0)).collect();
    let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
    let ranges: Vec<ArenaRange> = lists
        .iter()
        .map(|w| ArenaRange {
            addr: w.as_ptr().expose_provenance() as u64,
            len: (w.len() * 4) as u32,
        })
        .collect();
    let mut setup: Vec<Any> = [SRC, DST, OUT, DST2, OUT2]
        .into_iter()
        .map(|id| rig.buffer(id, 0))
        .collect();
    for (i, list) in [L1, L2, L3].into_iter().enumerate() {
        setup.push(
            Ext::ListClosed {
                list,
                generation: 1,
                alloc: 7,
                n_cmds: 1,
                flags: 0,
                word: word(i),
                device: word(4),
                ranges: List::Slice(std::slice::from_ref(&ranges[i])),
            }
            .into(),
        );
    }
    rig.run(&setup);
    let gate = dev.new_shared_event().expect("CPU gate");
    let rounds = 8u32;
    for r in 1..=rounds {
        let value = 1000 + r;
        let held = rig.buffer(10 + r, value);
        rig.run(&[held]);
        assert!(!rig.ex.lane1_active());
        rig.hold(&gate, r.into());
        let before = rig.ex.stats();
        let opener = open_later(&gate, r.into());
        rig.run(&[
            // the direct queue's work, then its Signal (lane 0's point r)
            Ext::CopyResource {
                dst: SRC,
                src: 10 + r,
            }
            .into(),
            Ext::LaneSignal {
                lane: 0,
                point: r.into(),
            }
            .into(),
            // the compute queue: Wait on that point, then the list
            lane(1),
            Ext::LaneWait {
                lane: 1,
                on: 0,
                point: r.into(),
            }
            .into(),
            exec12(2, L1),
        ]);
        let (back, ended) = (Instant::now(), rig.lane1_ended());
        assert!(
            back >= opener.join().expect("opener thread"),
            "round {r}: the group did not wait for the held direct signal"
        );
        assert!(
            ended,
            "round {r}: the group went ahead of lane 1's committed work (M7)"
        );
        let (tail, _) = rig.ex.lane_state().expect("lanes");
        let (group, _) = rig.group();
        rig.run(&[
            Ext::LaneSignal {
                lane: 1,
                point: r.into(),
            }
            .into(),
            lane(0),
            // the direct queue's Wait on the compute queue's Signal, then its native list reads
            // the result
            Ext::LaneWait {
                lane: 0,
                on: 1,
                point: r.into(),
            }
            .into(),
            exec12(0, L3),
        ]);
        let (direct, _) = rig.group();
        let (after, _) = rig.ex.lane_state().expect("lanes");
        // the Signal needs a lane-1 buffer only while the group still runs (owes)
        assert!(
            (tail..=tail + 1).contains(&after),
            "round {r}: lane 1 went from {tail} to {after}"
        );
        rig.finished(direct);
        let out = rig.read(OUT);
        if out != [value; LEN as usize / 4] {
            let (src, dst) = (rig.read(SRC), rig.read(DST));
            panic!(
                "round {r}: the direct copy after the cross-queue wait read {:?}, not the group's output {value} (SRC {:?}, DST {:?}, {})",
                &out[..4],
                &src[..4],
                &dst[..4],
                rig.ex.n12.as_ref().unwrap().native.counters().line()
            );
        }
        let s = rig.ex.stats();
        assert_eq!(s.lane_errors, 0);
        println!(
            "FACT d12n-s5b executor round {r}: group {group} waited for lane 1 at {tail}, held until the release, lane-1 buffers +{}, lane waits +{}, out {:?}",
            s.lane_cbs - before.lane_cbs,
            s.lane_waits - before.lane_waits,
            &out[..4]
        );
    }
    // a compute group, finished: the next direct Signal opens no buffer for it (the
    // gate is shared by both lanes; whether lane 0 still owed it a wait depends on what the
    // executor encoded meanwhile, so it is reported, and ClassicGate::owes_at is unit-tested)
    let next = u64::from(rounds) + 1;
    rig.run(&[
        lane(1),
        exec12(2, L1),
        Ext::LaneSignal {
            lane: 1,
            point: next,
        }
        .into(),
        lane(0),
    ]);
    let (group, _) = rig.group();
    rig.finished(group);
    let owed = !rig.ex.copies.d12n.waited_on(0);
    let cbs = rig.ex.stats().command_buffers;
    rig.run(&[Ext::LaneSignal {
        lane: 0,
        point: next,
    }
    .into()]);
    assert_eq!(
        rig.ex.stats().command_buffers,
        cbs,
        "a direct signal after a finished group opens no buffer"
    );
    println!(
        "FACT d12n-s5b executor: a direct Signal after a finished compute group opened no buffer (lane 0 owed it a wait: {owed})"
    );
    // lane 1 alone is held: its work is committed and open, which the check above must see, and a
    // compute group behind it must not go ahead
    let gate1 = dev.new_shared_event().expect("CPU gate 1");
    let held = rig.buffer(49, 666);
    rig.run(&[held, lane(1)]);
    assert!(rig.ex.lane1_active());
    rig.hold(&gate1, 1);
    rig.run(&[
        Ext::CopyResource { dst: SRC, src: 49 }.into(),
        Ext::LaneSignal {
            lane: 1,
            point: next + 1,
        }
        .into(),
    ]);
    assert!(!rig.lane1_ended(), "lane 1's held work is open");
    let opener = open_later(&gate1, 1);
    rig.run(&[exec12(2, L1)]);
    let (back, ended) = (Instant::now(), rig.lane1_ended());
    assert!(
        back >= opener.join().expect("opener thread"),
        "the group did not wait for lane 1's held work"
    );
    assert!(ended, "the group went ahead of lane 1's held work");
    let (group, _) = rig.group();
    rig.run(&[lane(0)]);
    rig.finished(group);
    assert_eq!(
        rig.read(DST),
        [666; LEN as usize / 4],
        "the group read lane 1's held copy"
    );
    // demotion: the compute segment's lane-1 work is held, a Fence inside it demotes the rest to
    // lane 0 (lane_check: lane 0 waits for lane 1, wait0), and the Execute12 after it runs as a
    // lane-0 group, behind that wait through Serial(S0)
    let gate2 = dev.new_shared_event().expect("CPU gate 2");
    let held = rig.buffer(50, 777);
    rig.run(&[held, lane(1)]);
    assert!(rig.ex.lane1_active());
    rig.hold(&gate2, 1);
    let demotions = rig.ex.stats().lane_demotions;
    let fence = rig.p.completed_fence() + 1;
    rig.p
        .try_push(&Any::from(Ext::CopyResource { dst: DST2, src: 50 }))
        .expect("ring has room");
    rig.p
        .try_push(&Any::from(Cmd::Fence { value: fence }))
        .expect("ring has room");
    rig.p.try_push(&exec12(2, L2)).expect("ring has room");
    rig.p.try_push(&lane(0)).expect("ring has room");
    let opener = open_later(&gate2, 1);
    rig.run(&[]);
    let back = Instant::now();
    assert!(
        back >= opener.join().expect("opener thread"),
        "the demoted group did not wait for lane 1's held work"
    );
    assert_eq!(
        rig.ex.stats().lane_demotions,
        demotions + 1,
        "the Fence demoted the segment"
    );
    let (group, _) = rig.group();
    rig.finished(group);
    let out = rig.read(OUT2);
    assert_eq!(
        out,
        [777; LEN as usize / 4],
        "the demoted group read lane 1's copy"
    );
    assert_eq!(rig.ex.stats().lane_errors, 0);
    println!(
        "FACT d12n-s5b executor: {rounds} of {rounds} compute-queue groups held behind the direct signal and read by the direct queue after its wait; the demoted group held behind lane 1 ({:?}); CQUEUE=0 hides D3D12_MTL4_LANES, =1 offers it",
        &out[..4]
    );
}

/// The classic CPU paths right behind a native group in queue order (a replayed list's copies, a
/// readback), with no wait from the app beyond what D3D12 requires: the group copies SRC into DST
/// after held lane-0 work; in the same drain the classic side copies X into SRC (the group still
/// reads SRC), copies DST into OUT and reads DST back into the heap. Every one must order after the
/// group: without the native write horizon (`bind::Buf::follow_native`) both copies run on the CPU
/// at once and the readback reads DST before the group wrote it. The group itself can't be held
/// once it is committed, so this relies on the CPU getting there before the GPU has run it. A last
/// round moves buffer MV to producer memory (`BufferMemory`) behind a group, has a second group
/// write it and reads it back: the moved buffer follows the horizon too (`n12_buffer_moved`).
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn classic_cpu_paths_order_after_a_native_group() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5b::classic_cpu_paths_order_after_a_native_group");
    }
    // SAFETY: this child runs this one test, before any executor exists; nothing reads the
    // environment concurrently.
    unsafe { std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1") };
    let dev = mtl::Device::system_default().expect("Metal device");
    if let Some(why) = dev.mtl4_commands_unavailable() {
        println!("FACT d12n-s5b horizon: skipped, no Metal 4 command buffers: {why}");
        return;
    }
    let mut rig = Rig::new(&dev);
    assert_ne!(
        rig.ex.gpu_hello().flags & hello_flags::D3D12_MTL4,
        0,
        "native lists offered"
    );
    let list = arena(&[copy(DST, SRC)]);
    let words: Vec<AtomicU64> = (0..3).map(|_| AtomicU64::new(0)).collect();
    let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
    let range = ArenaRange {
        addr: list.as_ptr().expose_provenance() as u64,
        len: (list.len() * 4) as u32,
    };
    let mut setup: Vec<Any> = [SRC, DST, OUT]
        .into_iter()
        .map(|id| rig.buffer(id, 0))
        .collect();
    setup.push(
        Ext::ListClosed {
            list: L1,
            generation: 1,
            alloc: 7,
            n_cmds: 1,
            flags: 0,
            word: word(0),
            device: word(1),
            ranges: List::Slice(std::slice::from_ref(&range)),
        }
        .into(),
    );
    rig.run(&setup);
    let gate = dev.new_shared_event().expect("CPU gate");
    let rounds = 8u32;
    for r in 1..=rounds {
        let (old, new) = (2000 + r, 3000 + r);
        let (x, fill) = (10 + r, 30 + r);
        let bufs = [rig.buffer(x, new), rig.buffer(fill, old)];
        rig.run(&bufs);
        rig.run(&[Ext::CopyResource {
            dst: SRC,
            src: fill,
        }
        .into()]);
        rig.hold(&gate, r.into());
        let syncs = rig.ex.stats().gpu_write_syncs;
        let opener = open_later(&gate, r.into());
        rig.run(&[
            exec12(0, L1),
            Ext::CopyResource { dst: SRC, src: x }.into(),
            Ext::CopyResource { dst: OUT, src: DST }.into(),
            Ext::Readback {
                resource: DST,
                subresource: 0,
                src_box: None,
                offset: RB,
                len: LEN,
                row_pitch: 0,
                depth_pitch: 0,
            }
            .into(),
        ]);
        let back = Instant::now();
        let at = RB as usize;
        let early: Vec<u32> = rig.heap[at..at + 16]
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let syncs = rig.ex.stats().gpu_write_syncs - syncs;
        assert!(
            back >= opener.join().expect("opener thread"),
            "round {r}: the group did not wait for the held work"
        );
        let (group, _) = rig.group();
        rig.finished(group);
        let (dst, out, src) = (rig.read(DST), rig.read(OUT), rig.read(SRC));
        let ok = early == [old; 4]
            && dst == [old; LEN as usize / 4]
            && out == [old; LEN as usize / 4]
            && src == [new; LEN as usize / 4];
        assert!(
            ok,
            "round {r}: a classic CPU path did not order after the native group (want readback, DST and OUT {old}, SRC {new}): readback {early:?}, DST {:?}, OUT {:?}, SRC {:?}, CPU waits +{syncs}",
            &dst[..4],
            &out[..4],
            &src[..4]
        );
        println!(
            "FACT d12n-s5b horizon round {r}: group {group}; the readback behind it read {old} after +{syncs} CPU wait, the copy of its output read {old}, the copy into its source landed after it ({new})"
        );
    }
    // the move: MV goes to producer memory right behind group 1 (L1), then group 2 (L2,
    // SRC -> MV, behind it) writes the new storage, and the readback right behind must wait
    let page = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;
    let layout = std::alloc::Layout::from_size_align(page, page).expect("page layout");
    // SAFETY: a non-zero size. Never freed: the executor wraps it until the child exits.
    let mem = unsafe { std::alloc::alloc_zeroed(layout) };
    assert!(!mem.is_null(), "producer memory");
    let list2 = arena(&[copy(MV, SRC)]);
    let range2 = ArenaRange {
        addr: list2.as_ptr().expose_provenance() as u64,
        len: (list2.len() * 4) as u32,
    };
    let (moved_value, fill) = (4444u32, 40);
    let bufs = [rig.buffer(MV, 1), rig.buffer(fill, moved_value)];
    rig.run(&bufs);
    rig.run(&[
        Ext::CopyResource {
            dst: SRC,
            src: fill,
        }
        .into(),
        Ext::ListClosed {
            list: L2,
            generation: 1,
            alloc: 7,
            n_cmds: 1,
            flags: 0,
            word: word(2),
            device: word(1),
            ranges: List::Slice(std::slice::from_ref(&range2)),
        }
        .into(),
    ]);
    let hold = u64::from(rounds) + 1;
    rig.hold(&gate, hold);
    let switches = rig.ex.stats().memory_switches;
    let syncs = rig.ex.stats().gpu_write_syncs;
    let opener = open_later(&gate, hold);
    rig.run(&[
        exec12(0, L1),
        Ext::BufferMemory {
            buffer: MV,
            addr: mem.expose_provenance() as u64,
            len: page as u64,
        }
        .into(),
        exec12(0, L2),
        Ext::Readback {
            resource: MV,
            subresource: 0,
            src_box: None,
            offset: RB,
            len: LEN,
            row_pitch: 0,
            depth_pitch: 0,
        }
        .into(),
    ]);
    let back = Instant::now();
    let at = RB as usize;
    let early: Vec<u32> = rig.heap[at..at + 16]
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let syncs = rig.ex.stats().gpu_write_syncs - syncs;
    assert!(
        back >= opener.join().expect("opener thread"),
        "the move round's groups did not wait for the held work"
    );
    assert_eq!(
        rig.ex.stats().memory_switches,
        switches + 1,
        "MV moved to producer memory"
    );
    let (group, _) = rig.group();
    rig.finished(group);
    assert_eq!(
        early, [moved_value; 4],
        "the readback of the moved buffer did not wait for the group writing it (CPU waits +{syncs})"
    );
    assert_eq!(rig.ex.stats().lane_errors, 0);
    println!(
        "FACT d12n-s5b horizon: MV moved to producer memory behind a group; the readback behind the group writing it read {moved_value} after +{syncs} CPU wait"
    );
}

/// S6 Execute coalescing through the real `Executor`: two Execute12 records on the direct queue
/// with nothing between them commit as one MTL4 group (d12n_coalesced), and the second list reads
/// what the first wrote (each list opens with its full queue barrier). A ListClosed of another
/// list between them keeps one group; a classic record or a Fence between them makes two. No
/// execution is lost in any case.
#[test]
#[ignore = "GPU probe: run explicitly outside FPS windows (module docs)"]
fn executor_coalesces_executes_until_another_record() {
    vmmate_gpulock::gpu_test_guard!();
    if std::env::var_os(CHILD).is_none() {
        return must_pass("d12n::gpu_s5b::executor_coalesces_executes_until_another_record");
    }
    // SAFETY: this child runs this one test, before any executor exists; nothing reads the
    // environment concurrently.
    unsafe { std::env::set_var("VMMATE_D3D12_MTL4_HELLO", "1") };
    let dev = mtl::Device::system_default().expect("Metal device");
    if let Some(why) = dev.mtl4_commands_unavailable() {
        println!("FACT d12n-s6 coalescing: skipped, no Metal 4 command buffers: {why}");
        return;
    }
    let mut rig = Rig::new(&dev);
    assert_ne!(
        rig.ex.gpu_hello().flags & hello_flags::D3D12_MTL4,
        0,
        "native lists offered with VMMATE_D3D12_MTL4_HELLO=1"
    );
    let lists = [
        arena(&[copy(DST, SRC)]),
        arena(&[copy(DST2, DST)]),
        arena(&[copy(OUT, DST2)]),
    ];
    let words: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
    let word = |i: usize| (&words[i] as *const AtomicU64).expose_provenance() as u64;
    let ranges: Vec<ArenaRange> = lists
        .iter()
        .map(|w| ArenaRange {
            addr: w.as_ptr().expose_provenance() as u64,
            len: (w.len() * 4) as u32,
        })
        .collect();
    let closed = |i: usize, list: u32| -> Any<'_> {
        Ext::ListClosed {
            list,
            generation: 1,
            alloc: 7 + i as u32,
            n_cmds: 1,
            flags: 0,
            word: word(i),
            device: word(3),
            ranges: List::Slice(std::slice::from_ref(&ranges[i])),
        }
        .into()
    };
    let mut setup: Vec<Any> = [SRC, DST, DST2, OUT]
        .into_iter()
        .map(|id| rig.buffer(id, 0))
        .collect();
    setup.push(closed(0, L1));
    setup.push(closed(1, L2));
    rig.run(&setup);
    let counters = |rig: &Rig| {
        let c = rig.ex.n12.as_ref().expect("native side").native.counters();
        (c.groups, c.coalesced, c.lost.values().sum::<u64>())
    };
    // (case, groups and coalesced the record between the two Executes gives)
    let cases = [
        ("nothing", 1, 1),
        ("ListClosed of another list", 1, 1),
        ("a classic copy", 2, 0),
        ("a Fence", 2, 0),
    ];
    for (i, (case, groups, coalesced)) in cases.into_iter().enumerate() {
        let (value, fill) = (4000 + i as u32, 40 + i as u32);
        let b = rig.buffer(fill, value);
        rig.run(&[
            b,
            Ext::CopyResource {
                dst: SRC,
                src: fill,
            }
            .into(),
        ]);
        let (g0, c0, l0) = counters(&rig);
        let mut cmds = vec![exec12(0, L1)];
        match i {
            1 => cmds.push(closed(2, L3)),
            2 => cmds.push(Ext::CopyResource { dst: OUT, src: SRC }.into()),
            3 => cmds.push(
                Cmd::Fence {
                    value: rig.p.completed_fence() + 1,
                }
                .into(),
            ),
            _ => {}
        }
        cmds.push(exec12(0, L2));
        rig.run(&cmds);
        let (g1, c1, l1) = counters(&rig);
        assert_eq!(
            (g1 - g0, c1 - c0, l1 - l0),
            (groups, coalesced, 0),
            "{case}: (groups, coalesced, lost)"
        );
        let (group, _) = rig.group();
        rig.finished(group);
        let dst2 = rig.read(DST2);
        assert_eq!(
            dst2,
            [value; LEN as usize / 4],
            "{case}: the second list read what the first wrote"
        );
    }
    // A held Execute12 that fails at its flush is reported, and the AllocReset
    // that ran it still runs and is acked. Queue 1 is no D3D12 queue type: the wire decoder
    // refuses it, so the records go to exec_ext12 directly.
    let ack = AtomicU64::new(0);
    let addr = (&ack as *const AtomicU64).expose_provenance() as u64;
    let refs = [ListRef {
        list: L1,
        generation: 1,
    }];
    let bad = Ext::Execute12 {
        queue: 1,
        lists: List::Slice(&refs),
    };
    rig.ex
        .exec_ext12(bad.opcode(), bad)
        .expect("held, not run yet");
    let reset = Ext::AllocReset {
        alloc: 99,
        epoch: 1,
        ack: addr,
    };
    rig.ex
        .exec_ext12(reset.opcode(), reset)
        .expect("the AllocReset itself is fine");
    let e = std::mem::take(&mut *rig.errors.lock().unwrap());
    assert!(
        e.len() == 1 && e[0].contains("execute12 queue"),
        "the failed flush is reported once: {e:?}"
    );
    assert_eq!(
        ack.load(std::sync::atomic::Ordering::Acquire),
        1,
        "the AllocReset after the failed flush is acked"
    );
    println!(
        "FACT d12n-s6 coalescing: {}",
        rig.ex.n12.as_ref().unwrap().native.counters().line()
    );
}
