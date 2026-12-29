//! KA1 (`VMMATE_GPU_KICK_ASYNC`, docs/designs/gpu-kick-async.md): a full ring with an
//! asynchronous executor waits for space, not for the whole drain. These tests run a real
//! consumer thread on the ring (the executor's role) and check that every command arrives once
//! and in order, that no synchronous kick happens while the executor drains, that Presents still
//! bound how far the app runs ahead, and that a stalled executor falls back to synchronous kicks.

use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::{Any, Cmd, ShaderStage};
use vmmate_gpucmd::ring::{Consumer, ring_bytes};

const RING: usize = 16 << 10;

fn small_recorder() -> Recorder {
    let ring = Mapping::host(ring_bytes(RING)).expect("ring");
    let heap = Mapping::host(64 << 10).expect("heap");
    Recorder::new(ring, heap).expect("recorder")
}

/// xorshift64*: deterministic sizes per seed.
fn rng(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed.max(1);
    move || {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}

/// What the consumer saw: (sequence number, length) per SetConstantBytes, in order.
type Seen = Arc<Mutex<Vec<(u32, usize)>>>;

/// Takes everything committed: records SetConstantBytes, signals fences.
fn take_all(c: &mut Consumer, seen: &Seen, done: &AtomicU64, slow: bool) {
    let mut n = 0u32;
    while let Some(r) = c.next_any() {
        match r.expect("valid record") {
            Any::Core(Cmd::SetConstantBytes { slot, bytes, .. }) => {
                let seq = u32::from_le_bytes(bytes[..4].try_into().expect("a sequence number"));
                assert_eq!(slot, seq % limits::CONSTANT_BUFFERS);
                assert!(
                    bytes.chunks(4).all(|w| w == seq.to_le_bytes()),
                    "payload intact"
                );
                seen.lock().unwrap().push((seq, bytes.len()));
            }
            Any::Core(Cmd::Fence { value }) => {
                c.signal_fence(value);
                done.fetch_max(value, Ordering::Release);
            }
            _ => {}
        }
        n += 1;
        if slow && n.is_multiple_of(8) {
            std::thread::sleep(Duration::from_micros(30));
        }
    }
    c.release();
}

/// The executor thread's protocol: a kick counter it drains after, a stop flag.
#[derive(Default)]
struct Wake {
    state: Mutex<(u64, bool)>,
    cv: Condvar,
}

/// A recorder on an executor thread (`backpressure`: the KA1 switch), plus what it saw and how
/// many synchronous kicks the app thread made.
fn on_executor(
    backpressure: bool,
    release_every: u64,
) -> (
    Recorder,
    Seen,
    Arc<AtomicU64>,
    Arc<Wake>,
    std::thread::JoinHandle<()>,
) {
    let mut r = small_recorder();
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the thread (joined before the recorder drops); one consumer.
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.set_release_every(release_every);
    let seen: Seen = Arc::default();
    let done = Arc::new(AtomicU64::new(0));
    let wake = Arc::new(Wake::default());
    let sync_kicks = Arc::new(AtomicU64::new(0));
    let (s, d, w) = (seen.clone(), done.clone(), wake.clone());
    let thread = std::thread::spawn(move || {
        let mut seen_kick = 0;
        loop {
            let stop = {
                let mut st = w.state.lock().unwrap();
                while st.0 == seen_kick && !st.1 {
                    st = w.cv.wait(st).unwrap();
                }
                seen_kick = st.0;
                st.1
            };
            take_all(&mut c, &s, &d, true);
            if stop {
                return;
            }
        }
    });
    let k = sync_kicks.clone();
    r.set_kick(Box::new(move || {
        k.fetch_add(1, Ordering::Relaxed);
    }));
    let (w, d) = (wake.clone(), done.clone());
    r.set_async(Async {
        kick: Box::new(move |_hwnd| {
            w.state.lock().unwrap().0 += 1;
            w.cv.notify_one();
        }),
        wait: Box::new(move |value, ms| {
            let until = Instant::now() + Duration::from_millis(u64::from(ms));
            while d.load(Ordering::Acquire) < value && Instant::now() < until {
                std::thread::sleep(Duration::from_micros(20));
            }
            d.load(Ordering::Acquire)
        }),
    });
    r.set_kick_async(backpressure);
    (r, seen, sync_kicks, wake, thread)
}

fn stop(wake: &Wake, thread: std::thread::JoinHandle<()>) {
    wake.state.lock().unwrap().1 = true;
    wake.cv.notify_one();
    thread.join().expect("executor thread");
}

/// Pushes SetConstantBytes carrying `seq` in every word of its `words` x 4 bytes.
fn push_bytes(r: &mut Recorder, seq: u32, words: usize) {
    let bytes: Vec<u8> = (0..words.max(1)).flat_map(|_| seq.to_le_bytes()).collect();
    r.tx.push(&Cmd::SetConstantBytes {
        stage: ShaderStage::Vertex,
        slot: seq % limits::CONSTANT_BUFFERS,
        bytes: &bytes,
    });
}

/// With the switch, a full ring never runs a synchronous kick while the executor drains: the
/// app waits for space only, every command arrives once and in order (several sizes, seeds and
/// release steps), and Presents still keep at most `frames_in_flight` frames ahead.
#[test]
fn full_ring_waits_for_space_and_keeps_order() {
    for (seed, release_every) in [(1u64, 512u64), (7, 64), (42, 4096)] {
        let (mut r, seen, sync_kicks, wake, thread) = on_executor(true, release_every);
        r.set_frames_in_flight(2);
        let mut next = rng(seed);
        let mut want = Vec::new();
        for i in 0..3000u32 {
            let words = 1 + (next() % 512) as usize;
            push_bytes(&mut r, i, words);
            want.push((i, words * 4));
            if i % 50 == 49 {
                r.tx.commit_kick();
            }
            if i % 400 == 399 {
                r.present(0, 0x77, 0, 0);
                assert!(r.presents.len() <= 2, "frames in flight bounded");
            }
        }
        r.flush();
        let fence = r.stats().fence;
        assert!(r.wait_fence(fence), "everything completes");
        stop(&wake, thread);
        let ks = r.kick_stats();
        assert_eq!(
            *seen.lock().unwrap(),
            want,
            "seed {seed}: order and payloads"
        );
        assert_eq!(sync_kicks.load(Ordering::Relaxed), 0, "no synchronous kick");
        assert_eq!(ks.sync, 0);
        assert!(ks.ring_full > 0, "the ring filled ({ks:?})");
        assert_eq!(ks.ring_full_fallbacks, 0, "{ks:?}");
        assert!(
            ks.async_kicks >= ks.ring_full,
            "each stall woke the executor"
        );
    }
}

/// An executor that stops draining: the space wait gives up after its bound and falls back to
/// synchronous kicks (here an in-process drain), so nothing is lost and nothing hangs; after
/// [`BACKPRESSURE_FALLBACKS`] in a row the recorder stops waiting for space.
#[test]
fn full_ring_falls_back_when_the_executor_stalls() {
    let mut r = small_recorder();
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the hook (owned by the same recorder); one consumer.
    let c = Arc::new(Mutex::new(
        unsafe { Consumer::attach(base, len) }.expect("consumer"),
    ));
    let seen: Seen = Arc::default();
    let done = Arc::new(AtomicU64::new(0));
    let (cc, s, d) = (c.clone(), seen.clone(), done.clone());
    r.set_kick(Box::new(move || {
        take_all(&mut cc.lock().unwrap(), &s, &d, false)
    }));
    let woken = Arc::new(AtomicBool::new(false));
    let w = woken.clone();
    r.set_async(Async {
        kick: Box::new(move |_| w.store(true, Ordering::Relaxed)),
        wait: Box::new(|_, _| 0),
    });
    r.set_kick_async(true);
    r.tx.backpressure_max = Duration::from_millis(20);
    for i in 0..200u32 {
        push_bytes(&mut r, i, 256);
    }
    let ks = r.kick_stats();
    assert!(woken.load(Ordering::Relaxed));
    assert!(ks.sync >= 1, "fell back to a synchronous kick: {ks:?}");
    // the third consecutive fallback turns back-pressure off: later full rings kick at once
    assert_eq!(ks.ring_full, BACKPRESSURE_FALLBACKS as u64, "{ks:?}");
    assert_eq!(
        ks.ring_full_fallbacks, BACKPRESSURE_FALLBACKS as u64,
        "{ks:?}"
    );
    assert!(!r.tx.backpressure);
    assert!(ks.sync > ks.ring_full_fallbacks, "{ks:?}");
    r.tx.commit();
    take_all(&mut c.lock().unwrap(), &seen, &done, false);
    let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(got, (0..200).collect::<Vec<_>>());
}

/// Switch off (the default): a full ring is the synchronous kick, as before.
#[test]
fn switch_off_keeps_the_synchronous_kick() {
    let mut r = small_recorder();
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the hook (owned by the same recorder); one consumer.
    let c = Arc::new(Mutex::new(
        unsafe { Consumer::attach(base, len) }.expect("consumer"),
    ));
    let seen: Seen = Arc::default();
    let done = Arc::new(AtomicU64::new(0));
    let (cc, s, d) = (c.clone(), seen.clone(), done.clone());
    r.set_kick(Box::new(move || {
        take_all(&mut cc.lock().unwrap(), &s, &d, false)
    }));
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(|_, _| 0),
    });
    for i in 0..200u32 {
        push_bytes(&mut r, i, 256);
    }
    let ks = r.kick_stats();
    assert_eq!(ks.ring_full, 0, "{ks:?}");
    assert!(ks.sync >= 1, "{ks:?}");
    r.tx.commit();
    take_all(&mut c.lock().unwrap(), &seen, &done, false);
    let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(got, (0..200).collect::<Vec<_>>());
}

/// An executor busy on one record (a long pipeline compile): the consumer thread takes records
/// only while it holds permits the test grants, and publishes its read cursor every
/// `release_every` bytes as the executor does. A synchronous kick only counts (it drains nothing).
#[derive(Default)]
struct Gate {
    st: Mutex<GateState>,
    cv: Condvar,
}

#[derive(Default)]
struct GateState {
    kicks: u64,
    permits: u64,
    taken: u64,
    stop: bool,
}

impl Gate {
    fn grant(&self, n: u64) {
        let mut st = self.st.lock().unwrap();
        st.permits = st.permits.saturating_add(n);
        self.cv.notify_all();
    }

    fn taken(&self) -> u64 {
        self.st.lock().unwrap().taken
    }

    /// Blocks until `done` holds; panics after a minute (a hang, not a measurement).
    fn wait(&self, done: impl Fn(&GateState) -> bool) {
        let end = Instant::now() + Duration::from_secs(60);
        let mut st = self.st.lock().unwrap();
        while !done(&st) {
            let left = end.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "stuck: taken {}, permits {}",
                st.taken,
                st.permits
            );
            st = self
                .cv
                .wait_timeout(st, left.min(Duration::from_millis(10)))
                .unwrap()
                .0;
        }
    }

    fn stop(&self, thread: std::thread::JoinHandle<()>) {
        self.st.lock().unwrap().stop = true;
        self.cv.notify_all();
        thread.join().expect("executor thread");
    }
}

fn on_gated_executor(
    release_every: u64,
) -> (
    Recorder,
    Arc<Gate>,
    Seen,
    Arc<AtomicU64>,
    std::thread::JoinHandle<()>,
) {
    let mut r = small_recorder();
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the thread (stopped before the recorder drops); one consumer.
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.set_release_every(release_every);
    let seen: Seen = Arc::default();
    let done = Arc::new(AtomicU64::new(0));
    let gate = Arc::new(Gate::default());
    let sync_kicks = Arc::new(AtomicU64::new(0));
    let (s, d, g) = (seen.clone(), done.clone(), gate.clone());
    let thread = std::thread::spawn(move || {
        let mut seen_kick = 0;
        loop {
            {
                let mut st = g.st.lock().unwrap();
                while st.kicks == seen_kick && !st.stop {
                    st = g.cv.wait(st).unwrap();
                }
                if st.stop {
                    return;
                }
                seen_kick = st.kicks;
            }
            loop {
                {
                    let mut st = g.st.lock().unwrap();
                    while st.permits == 0 && !st.stop {
                        st = g.cv.wait(st).unwrap();
                    }
                    if st.stop {
                        return;
                    }
                }
                let Some(rec) = c.next_any() else {
                    break;
                };
                match rec.expect("valid record") {
                    Any::Core(Cmd::SetConstantBytes { bytes, .. }) => {
                        let seq = u32::from_le_bytes(bytes[..4].try_into().expect("a sequence"));
                        s.lock().unwrap().push((seq, bytes.len()));
                    }
                    Any::Core(Cmd::Fence { value }) => {
                        c.signal_fence(value);
                        d.fetch_max(value, Ordering::Release);
                    }
                    _ => {}
                }
                let mut st = g.st.lock().unwrap();
                st.permits -= 1;
                st.taken += 1;
                g.cv.notify_all();
            }
            c.release();
        }
    });
    let k = sync_kicks.clone();
    r.set_kick(Box::new(move || {
        k.fetch_add(1, Ordering::Relaxed);
    }));
    let (g, d) = (gate.clone(), done.clone());
    r.set_async(Async {
        kick: Box::new(move |_hwnd| {
            g.st.lock().unwrap().kicks += 1;
            g.cv.notify_all();
        }),
        wait: Box::new(move |value, ms| {
            let until = Instant::now() + Duration::from_millis(u64::from(ms));
            while d.load(Ordering::Acquire) < value && Instant::now() < until {
                std::thread::sleep(Duration::from_micros(20));
            }
            d.load(Ordering::Acquire)
        }),
    });
    (r, gate, seen, sync_kicks, thread)
}

/// `VMMATE_RING_SPACE_WAIT=1` on the default ring (no KA1): an app thread that filled the ring
/// resumes once the executor consumed about one release step, while that executor is still
/// busy (it stops after each step until the test grants the next), not after the whole ring.
/// Every record arrives once and in order, with no synchronous kick.
#[test]
fn space_wait_resumes_after_one_release_step() {
    const N: u32 = 300;
    // 4 records of 64 words: just over one 1 KiB release step
    const STEP: u64 = 4;
    let (mut r, gate, seen, sync_kicks, thread) = on_gated_executor(1024);
    r.set_ring_space_wait(true);
    let probe = r.tx.space_probe.clone();
    let pushed = Arc::new(AtomicU64::new(0));
    let p = pushed.clone();
    let g = gate.clone();
    let producer = std::thread::spawn(move || {
        for i in 0..N {
            push_bytes(&mut r, i, 64);
            p.store(u64::from(i) + 1, Ordering::Release);
            g.cv.notify_all();
            if i % 10 == 9 {
                r.tx.commit_kick();
            }
        }
        r.tx.commit_kick();
        r
    });
    // one step per space wait: grant only once the app is blocked on a full ring again
    let mut begun = 0;
    loop {
        gate.wait(|_| {
            probe[0].load(Ordering::Acquire) > begun
                || pushed.load(Ordering::Acquire) == u64::from(N)
        });
        if pushed.load(Ordering::Acquire) == u64::from(N) {
            break;
        }
        begun = probe[0].load(Ordering::Acquire);
        gate.grant(STEP);
    }
    let taken_when_done = gate.taken();
    gate.grant(u64::MAX);
    let mut r = producer.join().expect("producer");
    r.flush();
    let fence = r.stats().fence;
    assert!(r.wait_fence(fence), "everything completes");
    gate.stop(thread);
    let (ks, ss) = (r.kick_stats(), r.space_stats());
    let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(got, (0..N).collect::<Vec<_>>(), "order and payloads");
    assert_eq!(sync_kicks.load(Ordering::Relaxed), 0, "no synchronous kick");
    assert_eq!((ks.sync, ks.ring_full_fallbacks), (0, 0), "{ks:?}");
    assert_eq!((ss.fallback_error, ss.fallback_hung), (0, 0), "{ss:?}");
    // a 16 KiB ring holds about 60 of these records: the app finished with the ring still
    // full behind it, so it was let through one step at a time
    assert!(
        taken_when_done <= u64::from(N) - 40,
        "taken {taken_when_done} of {N} when the app finished"
    );
    assert!(ss.waits >= 20 && ss.waits == ks.ring_full, "{ss:?} {ks:?}");
    assert!(r.kick_line().ends_with(&ss.keys()));
}

/// A record the executor takes longer on than the slow-progress bound (here the bound is zero,
/// so every check sees one): with `VMMATE_RING_SPACE_WAIT=1` the app keeps waiting for space, with no
/// synchronous kick and no fallback, and the switch stays on.
#[test]
fn space_wait_outlasts_a_record_slower_than_the_bound() {
    let (mut r, gate, seen, sync_kicks, thread) = on_gated_executor(1024);
    r.set_ring_space_wait(true);
    r.tx.backpressure_max = Duration::ZERO;
    let probe = r.tx.space_probe.clone();
    let producer = std::thread::spawn(move || {
        for i in 0..200u32 {
            push_bytes(&mut r, i, 64);
        }
        r.tx.commit_kick();
        r
    });
    let t = Instant::now();
    while probe[1].load(Ordering::Acquire) < 3 {
        assert!(
            t.elapsed() < Duration::from_secs(60),
            "the app never waited"
        );
        std::thread::yield_now();
    }
    gate.grant(u64::MAX);
    let r = producer.join().expect("producer");
    gate.wait(|st| st.taken >= 200);
    gate.stop(thread);
    let (ks, ss) = (r.kick_stats(), r.space_stats());
    assert_eq!(sync_kicks.load(Ordering::Relaxed), 0, "{ks:?}");
    assert_eq!((ks.sync, ks.ring_full_fallbacks), (0, 0), "{ks:?}");
    assert_eq!((ss.fallback_error, ss.fallback_hung), (0, 0), "{ss:?}");
    assert!(ss.waits >= 1 && r.tx.space_wait, "{ss:?}");
    let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(got, (0..200).collect::<Vec<_>>());
}

/// The fake GPU process dies mid-wait: the executor's end of its channel closes, and its waits
/// then return u64::MAX as gpuproc.rs's do once it notices (its kicks do nothing). Nothing else
/// tells the recorder: no status word, no hung flag. The space wait falls back
/// (`fallback_gone` 1) and the push stops the stream (`broken`, set with the "GPU command stream
/// stopped" line by `Tx::stopped`), as with the switch unset.
#[test]
fn space_wait_ends_when_the_gpu_process_dies() {
    for space in [true, false] {
        let mut r = small_recorder();
        let (gpu_end, executor_end) = std::sync::mpsc::channel::<()>();
        let sync_kicks = Arc::new(AtomicU64::new(0));
        let k = sync_kicks.clone();
        r.set_kick(Box::new(move || {
            k.fetch_add(1, Ordering::Relaxed);
        }));
        r.set_async(Async {
            kick: Box::new(|_| {}),
            wait: Box::new(move |_, _| match executor_end.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Disconnected) => u64::MAX,
                _ => 0,
            }),
        });
        r.set_ring_space_wait(space);
        let probe = r.tx.space_probe.clone();
        let gpu_process = std::thread::spawn(move || {
            let t = Instant::now();
            while space && probe[1].load(Ordering::Acquire) < 2 {
                assert!(
                    t.elapsed() < Duration::from_secs(60),
                    "the app never waited"
                );
                std::thread::yield_now();
            }
            drop(gpu_end);
        });
        for i in 0..200u32 {
            push_bytes(&mut r, i, 256);
        }
        gpu_process.join().expect("GPU process");
        let (ks, ss) = (r.kick_stats(), r.space_stats());
        assert!(r.tx.broken, "space {space}: the stream stopped ({ks:?})");
        assert!(sync_kicks.load(Ordering::Relaxed) > 0, "{ks:?}");
        assert_eq!(
            (ss.fallback_gone, ss.fallback_error, ss.fallback_hung),
            (u64::from(space), 0, 0),
            "space {space}: {ss:?}"
        );
    }
}

/// ring.rs `OFF_STATUS`: the consumer's status word in the ring header (protocol layout).
const RING_STATUS_OFFSET: usize = 264;

/// With `VMMATE_RING_SPACE_WAIT=1` a full ring still falls back to synchronous kicks when the
/// executor reports an error or its GPU hung (counted by cause), and nothing is lost.
#[test]
fn space_wait_falls_back_on_an_executor_error_or_a_hung_gpu() {
    for hung in [false, true] {
        let mut r = small_recorder();
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives the hook (owned by the same recorder); one consumer.
        let c = Arc::new(Mutex::new(
            unsafe { Consumer::attach(base, len) }.expect("consumer"),
        ));
        if hung {
            c.lock().unwrap().set_gpu_hung(true);
        } else {
            // SAFETY: a 4-aligned u32 inside the ring header of the live mapping.
            unsafe { &*(base.add(RING_STATUS_OFFSET) as *const std::sync::atomic::AtomicU32) }
                .store(1, Ordering::Release);
        }
        let seen: Seen = Arc::default();
        let done = Arc::new(AtomicU64::new(0));
        let (cc, s, d) = (c.clone(), seen.clone(), done.clone());
        r.set_kick(Box::new(move || {
            take_all(&mut cc.lock().unwrap(), &s, &d, false)
        }));
        r.set_async(Async {
            kick: Box::new(|_| {}),
            wait: Box::new(|_, _| 0),
        });
        r.set_ring_space_wait(true);
        for i in 0..200u32 {
            push_bytes(&mut r, i, 256);
        }
        let (ks, ss) = (r.kick_stats(), r.space_stats());
        let (cause, other) = if hung {
            (ss.fallback_hung, ss.fallback_error)
        } else {
            (ss.fallback_error, ss.fallback_hung)
        };
        assert!(cause >= 1 && other == 0, "hung {hung}: {ss:?}");
        assert_eq!(cause, ks.ring_full, "every full ring fell back: {ks:?}");
        assert!(ks.sync >= cause, "{ks:?}");
        assert_eq!(ks.ring_full_fallbacks, 0, "{ks:?}");
        assert!(r.tx.space_wait, "no permanent disable");
        r.tx.commit();
        take_all(&mut c.lock().unwrap(), &seen, &done, false);
        let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
        assert_eq!(got, (0..200).collect::<Vec<_>>(), "hung {hung}");
    }
}

/// `VMMATE_RING_SPACE_WAIT` unset: KA1's space wait still falls back for slow progress and turns
/// itself off after [`BACKPRESSURE_FALLBACKS`], without KA1 a full ring is the synchronous kick, and
/// the `kickstats:` line has today's keys only.
#[test]
fn space_wait_off_keeps_todays_full_ring() {
    for kick_async in [true, false] {
        let mut r = small_recorder();
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives the hook (owned by the same recorder); one consumer.
        let c = Arc::new(Mutex::new(
            unsafe { Consumer::attach(base, len) }.expect("consumer"),
        ));
        let seen: Seen = Arc::default();
        let done = Arc::new(AtomicU64::new(0));
        let (cc, s, d) = (c.clone(), seen.clone(), done.clone());
        r.set_kick(Box::new(move || {
            take_all(&mut cc.lock().unwrap(), &s, &d, false)
        }));
        r.set_async(Async {
            kick: Box::new(|_| {}),
            wait: Box::new(|_, _| 0),
        });
        r.set_kick_async(kick_async);
        r.set_ring_space_wait(false);
        r.tx.backpressure_max = Duration::ZERO;
        for i in 0..200u32 {
            push_bytes(&mut r, i, 256);
        }
        let ks = r.kick_stats();
        let full = if kick_async {
            BACKPRESSURE_FALLBACKS as u64
        } else {
            0
        };
        assert_eq!(
            (ks.ring_full, ks.ring_full_fallbacks),
            (full, full),
            "{ks:?}"
        );
        assert!(!r.tx.backpressure, "KA1 {kick_async}: {ks:?}");
        assert!(ks.sync >= 1, "{ks:?}");
        assert_eq!(r.space_stats(), SpaceStats::default());
        assert_eq!(r.kick_line(), ks.line());
        r.tx.commit();
        take_all(&mut c.lock().unwrap(), &seen, &done, false);
        let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
        assert_eq!(got, (0..200).collect::<Vec<_>>());
    }
}

/// [`reserving`]'s recorder, its reserve, the gate, what the executor saw, the synchronous kicks
/// and the executor thread.
type Reserving = (
    Arc<Mutex<Recorder>>,
    Arc<RingReserve>,
    Arc<Gate>,
    Seen,
    Arc<AtomicU64>,
    std::thread::JoinHandle<()>,
);

/// `VMMATE_RING_SPACE_WAIT=1` with its reserve on the gated executor (`gone`: the executor's wait
/// answers u64::MAX, as a dead GPU process's does).
fn reserving(release_every: u64, gone: bool) -> Reserving {
    let (mut r, gate, seen, sync_kicks, thread) = on_gated_executor(release_every);
    r.set_ring_space_wait(true);
    r.set_ring_reserve(Arc::new(move |_, _| if gone { u64::MAX } else { 0 }));
    let res = r
        .ring_reserve()
        .expect("a reserve with the switch and an asynchronous executor");
    assert_eq!(
        res.bytes,
        (RING / 4) as u64,
        "a quarter of the 16 KiB test ring"
    );
    (Arc::new(Mutex::new(r)), res, gate, seen, sync_kicks, thread)
}

/// Pushes 64-word records (no consumer takes any) until less than the reserve is free, short
/// of a full ring: the next call's reserve waits, its push alone would still fit. Returns how
/// many it pushed (sequence numbers 0..n).
fn fill_to_reserve(gpu: &Mutex<Recorder>, res: &RingReserve) -> u32 {
    let mut r = gpu.lock().unwrap();
    let mut n = 0;
    while RING as u64 - r.tx.prod.written() >= res.bytes {
        push_bytes(&mut r, n, 64);
        n += 1;
    }
    assert_eq!(r.kick_stats().ring_full, 0);
    n
}

/// The face's reserve before the lock (com.rs `ring_room`), against `gpu`.
fn reserve(gpu: &Mutex<Recorder>, res: &RingReserve) {
    reserve_ring(res, 0, |need| gpu.lock().unwrap().reserve_target(need));
}

/// Spins until `cond` holds; panics after a minute (a hang, not a measurement).
fn spin_until(what: &str, cond: impl Fn() -> bool) {
    let t = Instant::now();
    while !cond() {
        assert!(t.elapsed() < Duration::from_secs(60), "{what}");
        std::thread::yield_now();
    }
}

/// Everything committed runs: a flush and a wait for its fence.
fn finish(gpu: &Mutex<Recorder>) {
    let mut r = gpu.lock().unwrap();
    r.flush();
    let fence = r.stats().fence;
    assert!(r.wait_fence(fence), "everything completes");
}

/// `VMMATE_RING_SPACE_WAIT=1`'s reserve: with less than the reserve free, the app thread waits
/// for ring room before it takes the recorder lock, so another thread takes the lock and
/// records meanwhile (deterministic: the executor takes nothing until the test grants it). Both
/// ways in: records pushed and not published (the reserve takes the lock once to publish and
/// wake the executor, then waits without it) and everything published (no lock at all). No
/// space wait under the lock and no synchronous kick happen; each thread's records keep its
/// order.
#[test]
fn reserve_waits_for_ring_room_without_the_lock() {
    for publish in [false, true] {
        let (gpu, res, gate, seen, sync_kicks, thread) = reserving(1024, false);
        let n = fill_to_reserve(&gpu, &res);
        if publish {
            gpu.lock().unwrap().tx.commit_kick();
        }
        let (g, rs) = (gpu.clone(), res.clone());
        let app = std::thread::spawn(move || {
            reserve(&g, &rs);
            let mut r = g.lock().unwrap();
            push_bytes(&mut r, n, 64);
            r.tx.commit_kick();
        });
        spin_until("the app thread never waited in its reserve", || {
            res.probe().0 >= 1
        });
        {
            let mut r = gpu
                .try_lock()
                .expect("the recorder is free while the app waits for ring room");
            push_bytes(&mut r, 1000, 1);
            r.tx.commit_kick();
        }
        assert!(!app.is_finished(), "publish {publish}: the app still waits");
        assert_eq!(gate.taken(), 0, "the executor took nothing yet");
        gate.grant(u64::MAX);
        app.join().expect("app thread");
        finish(&gpu);
        gate.stop(thread);
        let r = gpu.lock().unwrap();
        let (ks, ss) = (r.kick_stats(), r.space_stats());
        let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
        let want: Vec<u32> = (0..n).chain([1000, n]).collect();
        assert_eq!(got, want, "publish {publish}");
        assert_eq!(sync_kicks.load(Ordering::Relaxed), 0, "{ks:?}");
        assert_eq!(
            (ks.sync, ks.ring_full),
            (0, 0),
            "no wait under the lock: {ks:?}"
        );
        assert_eq!(ss.reserve_waits, 1, "{ss:?}");
        assert!(
            r.kick_line().contains(" reserve_waits=1 reserve_wait_ms="),
            "{}",
            r.kick_line()
        );
    }
}

/// Two app threads that each reserve before every call, against an executor that takes 8
/// records only when someone is blocked: each thread's records arrive in its own call order,
/// none is lost, the first block is always a reserve wait, and with every caller reserving
/// (one record per call, far under the 4 KiB reserve) no push ever waits under the lock.
#[test]
fn reserve_keeps_each_threads_call_order() {
    const N: u32 = 200;
    let (gpu, res, gate, seen, sync_kicks, thread) = reserving(1024, false);
    let locked = gpu.lock().unwrap().tx.space_probe.clone();
    let producers: Vec<_> = (0..2u32)
        .map(|t| {
            let (g, rs) = (gpu.clone(), res.clone());
            std::thread::spawn(move || {
                for i in 0..N {
                    reserve(&g, &rs);
                    let mut r = g.lock().unwrap();
                    push_bytes(&mut r, t * 100_000 + i, 64 + (i as usize % 3) * 64);
                    if i % 7 == 6 {
                        r.tx.commit_kick();
                    }
                }
                g.lock().unwrap().tx.commit_kick();
            })
        })
        .collect();
    let done = || producers.iter().all(|p| p.is_finished());
    let polls = || res.probe().1 + locked[1].load(Ordering::Acquire);
    while !done() {
        let before = polls();
        spin_until("no progress", || {
            done() || (gate.st.lock().unwrap().permits == 0 && polls() > before)
        });
        gate.grant(8);
    }
    gate.grant(u64::MAX);
    for p in producers {
        p.join().expect("producer");
    }
    finish(&gpu);
    gate.stop(thread);
    let seen = seen.lock().unwrap();
    for t in 0..2 {
        let mine: Vec<u32> = seen
            .iter()
            .filter(|e| e.0 / 100_000 == t)
            .map(|e| e.0 % 100_000)
            .collect();
        assert_eq!(mine, (0..N).collect::<Vec<_>>(), "thread {t}");
    }
    let r = gpu.lock().unwrap();
    let (ks, ss) = (r.kick_stats(), r.space_stats());
    assert!(ss.reserve_waits >= 1, "{ss:?}");
    assert_eq!((ks.ring_full, ks.sync), (0, 0), "{ks:?}");
    assert_eq!(sync_kicks.load(Ordering::Relaxed), 0);
}

/// Another thread fills the ring between a thread's reserve (which found room) and its lock: that
/// thread's push meets `push_backpressure`'s wait under the lock (`ring_full` 1, no synchronous
/// kick), and every record arrives in order.
#[test]
fn a_ring_filled_between_reserve_and_lock_still_waits_under_the_lock() {
    let (gpu, res, gate, seen, sync_kicks, thread) = reserving(1024, false);
    let locked = gpu.lock().unwrap().tx.space_probe.clone();
    let (reserved_tx, reserved_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let (g, rs) = (gpu.clone(), res.clone());
    let app = std::thread::spawn(move || {
        reserve(&g, &rs);
        reserved_tx.send(()).unwrap();
        go_rx.recv().unwrap();
        let mut r = g.lock().unwrap();
        push_bytes(&mut r, 100_000, 512);
        r.tx.commit_kick();
    });
    reserved_rx.recv().unwrap();
    assert_eq!(res.probe().0, 0, "the reserve found room");
    // under 2 KiB free afterwards: the app's 2 KiB record no longer fits
    let n = {
        let mut r = gpu.lock().unwrap();
        let mut n = 0;
        while RING as u64 - r.tx.prod.written() >= 2048 {
            push_bytes(&mut r, n, 64);
            n += 1;
        }
        r.tx.commit_kick();
        n
    };
    go_tx.send(()).unwrap();
    spin_until("the app never waited under the lock", || {
        locked[0].load(Ordering::Acquire) >= 1
    });
    assert_eq!(gate.taken(), 0);
    gate.grant(u64::MAX);
    app.join().expect("app thread");
    finish(&gpu);
    gate.stop(thread);
    let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
    assert_eq!(got, (0..n).chain([100_000]).collect::<Vec<_>>());
    let r = gpu.lock().unwrap();
    let (ks, ss) = (r.kick_stats(), r.space_stats());
    assert_eq!((ks.ring_full, ks.sync), (1, 0), "{ks:?}");
    assert_eq!((ss.waits, ss.reserve_waits), (1, 0), "{ss:?}");
    assert_eq!(sync_kicks.load(Ordering::Relaxed), 0);
}

/// The reserve's wait ends as `push_backpressure`'s does: on an executor error, a hung GPU or
/// an executor that is gone (its wait answers u64::MAX). The call then records under the lock as
/// it would have without the reserve, and nothing is lost.
#[test]
fn reserve_wait_ends_on_an_executor_error_a_hung_gpu_or_a_gone_executor() {
    for case in ["error", "hung", "gone"] {
        let mut r = small_recorder();
        let (base, len) = r.ring_memory();
        // SAFETY: the consumer lives no longer than the recorder (same scope, declared after).
        let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        r.set_async(Async {
            kick: Box::new(|_| {}),
            wait: Box::new(|_, _| 0),
        });
        r.set_ring_space_wait(true);
        let gone = case == "gone";
        r.set_ring_reserve(Arc::new(move |_, _| if gone { u64::MAX } else { 0 }));
        let res = r.ring_reserve().expect("reserve");
        let gpu = Arc::new(Mutex::new(r));
        let n = fill_to_reserve(&gpu, &res);
        gpu.lock().unwrap().tx.commit_kick();
        match case {
            "error" => {
                // SAFETY: a 4-aligned u32 inside the ring header of the live mapping.
                let status = unsafe {
                    &*(base.add(RING_STATUS_OFFSET) as *const std::sync::atomic::AtomicU32)
                };
                status.store(1, Ordering::Release)
            }
            "hung" => c.set_gpu_hung(true),
            _ => {}
        }
        reserve(&gpu, &res);
        let (begun, polls) = res.probe();
        assert_eq!(begun, 1, "{case}: the reserve waited");
        assert!(polls >= 1, "{case}: and checked the executor");
        {
            let mut r = gpu.lock().unwrap();
            push_bytes(&mut r, n, 64);
            r.tx.commit();
            assert_eq!(r.space_stats().reserve_waits, 1, "{case}");
        }
        let (seen, done): (Seen, AtomicU64) = Default::default();
        take_all(&mut c, &seen, &done, false);
        let got: Vec<u32> = seen.lock().unwrap().iter().map(|e| e.0).collect();
        assert_eq!(got, (0..=n).collect::<Vec<_>>(), "{case}");
    }
}

/// `VMMATE_RING_SPACE_WAIT` unset (today's path): no reserve exists, so the faces' `ring_room`
/// does nothing and `rec_staged` is `rec`; `with_heap_room` runs the create in one lock scope
/// without a heap check, `heap_ticket` and `reserve_target` do nothing, pushes store nothing and
/// the `kickstats:` line has today's keys. On without an asynchronous executor: no reserve either.
#[test]
fn reserve_never_runs_with_the_switch_off() {
    for (space, asynchronous) in [(false, true), (false, false), (true, false)] {
        let mut r = small_recorder();
        if asynchronous {
            r.set_async(Async {
                kick: Box::new(|_| {}),
                wait: Box::new(|_, _| 0),
            });
        }
        r.set_ring_space_wait(space);
        r.set_ring_reserve(Arc::new(|_, _| panic!("no wait without the reserve")));
        assert!(r.ring_reserve().is_none(), "{space} {asynchronous}");
        assert_eq!(r.reserve_target(1 << 20), None);
        assert!(r.heap_ticket(HEAP_CHUNK, true).is_none());
        for i in 0..20u32 {
            push_bytes(&mut r, i, 64);
        }
        let st = r.stats();
        assert_eq!((st.fence, st.heap_full_waits), (0, 0), "nothing submitted");
        assert_eq!(r.space_stats(), SpaceStats::default());
        if !space {
            assert_eq!(r.kick_line(), r.kick_stats().line());
        }
        let gpu = Mutex::new(r);
        let mut scopes = 0;
        let id = with_heap_room(
            HEAP_CHUNK,
            |r| r.alloc_id(),
            |f| {
                scopes += 1;
                Some(f(&mut gpu.lock().unwrap()))
            },
            |_| panic!("no heap wait"),
        );
        assert_eq!((id, scopes), (Some(1), 1), "the create ran in one scope");
    }
}

/// The new keys: the reserve's waits, total and longest time (ms), after the locked ones, then
/// the Present waits that left the lock.
#[test]
fn space_keys_name_the_unlocked_twin() {
    let ss = SpaceStats {
        waits: 2,
        wait_ns: 3_000_000,
        wait_max_ns: 2_000_000,
        reserve_waits: 4,
        reserve_wait_ns: 7_500_000,
        reserve_wait_max_ns: 5_000_000,
        present_waits: 6,
        present_wait_ns: 9_900_000,
        present_wait_max_ns: 8_000_000,
        ..Default::default()
    };
    assert_eq!(
        ss.keys(),
        "space_waits=2 space_wait_ms=3 space_wait_max_ms=2 fallback_error=0 fallback_hung=0 \
         fallback_gone=0 reserve_waits=4 reserve_wait_ms=7 reserve_wait_max_ms=5 \
         present_waits=6 present_wait_ms=9 present_wait_max_ms=8"
    );
}

/// The `kickstats:` line: every counter as `key=value`, times in microseconds.
#[test]
fn kickstats_line() {
    let ks = KickStats {
        sync: 1,
        sync_wait_ns: 2500,
        async_kicks: 3,
        ring_full: 4,
        ring_full_wait_ns: 5000,
        ring_full_fallbacks: 0,
    };
    assert_eq!(
        ks.line(),
        "kickstats: sync=1 sync_wait_us=2 async=3 ring_full=4 ring_full_wait_us=5 fallbacks=0"
    );
}

/// An exhaustive interleaving model of the protocol (no loom dependency: every state of a small
/// ring is enumerated): the app thread pushes `n` one-slot records into a ring of `cap` slots,
/// publishing and waking the executor every `batch` records and at the end; on a full ring it
/// publishes, wakes (`kick_first`: wakes before publishing, the wrong order) and blocks until
/// the read cursor gives it space. The executor thread runs `executor_thread`'s loop: it waits
/// for a wake it has not served, then takes records, publishing its read cursor every `every`
/// records and when it finds the ring empty, and sleeps again. Returns the deadlocked states.
fn model(cap: u8, n: u8, batch: u8, every: u8, kick_first: bool) -> usize {
    #[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
    enum P {
        Push,
        /// a commit_kick every `batch` records: publish, then wake
        Mid1,
        Mid2,
        /// full ring: publish, then wake (two steps)
        Full1,
        Full2,
        Wait,
        /// end: publish + wake
        End1,
        End2,
        Done,
    }
    #[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
    struct S {
        p: P,
        write: u8,
        published: u8,
        kicks: u8,
        // executor
        draining: bool,
        seen: u8,
        read: u8,
        read_pub: u8,
        wcache: u8,
    }
    let start = S {
        p: P::Push,
        write: 0,
        published: 0,
        kicks: 0,
        draining: false,
        seen: 0,
        read: 0,
        read_pub: 0,
        wcache: 0,
    };
    let step_producer = |s: S| -> Option<S> {
        let mut t = s;
        let fits = |t: &S| t.write - t.read_pub < cap;
        match s.p {
            P::Push if s.write == n => t.p = P::End1,
            P::Push if !fits(&t) => t.p = P::Full1,
            P::Push => {
                t.write += 1;
                if t.write.is_multiple_of(batch) && t.write < n {
                    t.p = P::Mid1;
                }
            }
            P::Mid1 | P::Full1 | P::End1 => {
                if kick_first {
                    t.kicks += 1;
                } else {
                    t.published = t.write;
                }
                t.p = match s.p {
                    P::Mid1 => P::Mid2,
                    P::Full1 => P::Full2,
                    _ => P::End2,
                };
            }
            P::Mid2 | P::Full2 | P::End2 => {
                if kick_first {
                    t.published = t.write;
                } else {
                    t.kicks += 1;
                }
                t.p = match s.p {
                    P::Mid2 => P::Push,
                    P::Full2 => P::Wait,
                    _ => P::Done,
                };
            }
            P::Wait if fits(&t) => t.p = P::Push,
            P::Wait | P::Done => return None,
        }
        Some(t)
    };
    let step_executor = |s: S| -> Option<S> {
        let mut t = s;
        if !s.draining {
            if s.kicks == s.seen {
                return None;
            }
            t.seen = s.kicks;
            t.draining = true;
            return Some(t);
        }
        if s.read == s.wcache {
            t.read_pub = s.read;
            t.wcache = s.published;
            if t.wcache == s.read {
                t.draining = false;
            }
        } else {
            t.read += 1;
            if t.read - t.read_pub >= every {
                t.read_pub = t.read;
            }
        }
        Some(t)
    };
    let mut seen = std::collections::HashSet::new();
    let mut stack = vec![start];
    let mut deadlocks = 0;
    while let Some(s) = stack.pop() {
        if !seen.insert(s) {
            continue;
        }
        assert!(
            s.write - s.read_pub <= cap,
            "overwrote unread records: {s:?}"
        );
        assert!(
            s.read <= s.published,
            "read past the published cursor: {s:?}"
        );
        let next: Vec<S> = [step_producer(s), step_executor(s)]
            .into_iter()
            .flatten()
            .collect();
        if next.is_empty() && !(s.p == P::Done && s.read == n) {
            deadlocks += 1;
        }
        stack.extend(next);
    }
    deadlocks
}

/// Every interleaving of the space wait and the executor's loop ends with all records taken
/// (small rings, several batch and release steps); waking before publishing deadlocks, which
/// shows the model can find a lost wake.
#[test]
fn space_wait_model_has_no_lost_wake() {
    for cap in 1..=3 {
        for every in 1..=3 {
            for batch in [2u8, 3, 100] {
                assert_eq!(
                    model(cap, 5, batch, every, false),
                    0,
                    "cap {cap} every {every} batch {batch}"
                );
            }
        }
    }
    assert!(
        model(2, 5, 100, 1, true) > 0,
        "the wrong order must deadlock"
    );
}

/// `VMMATE_RING_SPACE_WAIT=1`'s reserve before a draw counts the constants that draw pushes
/// (FFXV's 7.9 s wait under the lock was SET_CONSTANT_BYTES): at the end of a
/// recorder scope the reserve holds each changed slot's inline constants plus a record header,
/// and a slot unbound since counts nothing.
#[test]
fn reserve_draw_need_counts_the_next_draws_constants() {
    let (gpu, res, gate, _seen, _sync_kicks, thread) = reserving(u64::MAX, false);
    assert_eq!(res.draw_need(), 0);
    {
        let mut r = gpu.lock().unwrap();
        r.set_constant_bytes(ShaderStage::Vertex, 0, &[1u8; 4096]);
        r.set_constant_bytes(ShaderStage::Pixel, 3, &[2u8; 1024]);
        r.publish_draw_need();
    }
    assert_eq!(res.draw_need(), 4096 + 1024 + 2 * 32);
    {
        let mut r = gpu.lock().unwrap();
        r.set_constant_bytes(ShaderStage::Vertex, 0, &[]);
        r.publish_draw_need();
    }
    assert_eq!(res.draw_need(), 1024 + 32);
    gate.grant(u64::MAX);
    finish(&gpu);
    gate.stop(thread);
}

/// `VMMATE_D3D_LEAN_CALLS=1`: the published draw need is summed again only after a change to
/// its inputs, and always equals the sum.
#[test]
fn reserve_draw_need_lean_calls_matches_the_sum() {
    super::set_lean_calls_for_test(Some(true));
    let (gpu, res, gate, _seen, _sync_kicks, thread) = reserving(u64::MAX, false);
    {
        let mut r = gpu.lock().unwrap();
        r.set_constant_bytes(ShaderStage::Vertex, 0, &[1u8; 4096]);
        r.publish_draw_need();
        assert_eq!(res.draw_need(), 4096 + 32);
        let memo = r.need_memo;
        r.set_shader_resources(ShaderStage::Pixel, 0, &[7, 8]);
        r.publish_draw_need();
        assert_eq!(
            r.need_memo, memo,
            "no constant buffer change: not summed again"
        );
        assert_eq!(res.draw_need(), r.draw_push_bytes());
        r.set_constant_bytes(ShaderStage::Pixel, 3, &[2u8; 1024]);
        r.publish_draw_need();
        assert_eq!(res.draw_need(), 4096 + 1024 + 2 * 32);
        r.set_constant_bytes(ShaderStage::Vertex, 0, &[]);
        r.publish_draw_need();
        assert_eq!(res.draw_need(), 1024 + 32);
        r.clear_state();
        r.publish_draw_need();
        assert_eq!(res.draw_need(), r.draw_push_bytes());
    }
    super::set_lean_calls_for_test(None);
    gate.grant(u64::MAX);
    finish(&gpu);
    gate.stop(thread);
}
