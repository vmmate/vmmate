//! GPU timestamps on the fronts' side (tsq.rs) against a fake executor that answers clock requests
//! and writes GPU timestamps into producer memory, and the D3D11 front's CPU times (the default). Windows
//! target; runs under Wine (no GPU executor needed).

use super::release_tests::device;
use super::*;
use crate::recorder::ts::{Cal, Mode, tests::force_on};
use std::collections::HashMap;
use std::sync::atomic::AtomicU32;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::timestamp::{self, Clock, PENDING};
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext, MINOR_TIMESTAMPS};

/// What the fake executor answers.
#[derive(Default)]
struct Fake {
    /// Clock answers that say "rate pending" before the real one.
    pending: AtomicU32,
    /// Takes clock requests without answering them (a busy or failing executor).
    silent: AtomicBool,
    freq: u64,
    /// Clock requests seen.
    asks: AtomicU32,
    /// The next GPU timestamp value written.
    tick: AtomicU64,
}

fn fake_gpu(f: Arc<Fake>) -> Gpu {
    force_on(true);
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    let heap = heap as usize;
    // SAFETY: the ring outlives the hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.advertise_minor(MINOR_TIMESTAMPS);
    let mut mem: HashMap<u32, u64> = HashMap::new();
    r.set_kick(Box::new(move || {
        let mut fence = None;
        while let Some(x) = c.next_any() {
            match x.expect("valid") {
                Any::Core(Cmd::Fence { value }) => fence = Some(value),
                Any::Ext(Ext::BufferMemory { buffer, addr, .. }) => {
                    mem.insert(buffer, addr);
                }
                Any::Ext(Ext::Timestamp {
                    kind: timestamp::CLOCK,
                    target,
                    offset,
                }) => {
                    f.asks.fetch_add(1, Ordering::Relaxed);
                    if f.silent.load(Ordering::Relaxed) {
                        continue;
                    }
                    let frequency = match f.pending.load(Ordering::Relaxed) {
                        0 => f.freq,
                        n => {
                            f.pending.store(n - 1, Ordering::Relaxed);
                            PENDING
                        }
                    };
                    let host_ns =
                        (u128::from(tsq::qpc()) * 1_000_000_000 / u128::from(tsq::qpf())) as u64;
                    let words = timestamp::clock_words(
                        Clock {
                            gpu: f.tick.load(Ordering::Relaxed),
                            host_ns,
                            frequency,
                        },
                        target,
                    );
                    assert!(offset as usize + 32 <= heap_len);
                    for (i, w) in words.iter().enumerate() {
                        // SAFETY: the answer's place in the heap (checked), 8-aligned.
                        unsafe { ((heap + offset as usize) as *mut u64).add(i).write(*w) };
                    }
                }
                Any::Ext(Ext::Timestamp {
                    kind: timestamp::GPU,
                    target,
                    offset,
                }) => {
                    let addr = mem.get(&target).expect("a timestamp into producer memory");
                    let v = f.tick.fetch_add(1000, Ordering::Relaxed);
                    // SAFETY: the slot's word inside the pool's memory (the GPU's write).
                    unsafe { ((addr + offset) as *const AtomicU64).as_ref().unwrap() }
                        .store(v, Ordering::Release);
                }
                _ => {}
            }
        }
        c.release();
        if let Some(v) = fence {
            c.signal_fence(v);
        }
    }));
    Arc::new(Mutex::new(r))
}

fn fake(pending: u32, silent: bool, freq: u64) -> Arc<Fake> {
    Arc::new(Fake {
        pending: AtomicU32::new(pending),
        silent: AtomicBool::new(silent),
        freq,
        tick: AtomicU64::new(5_000_000),
        ..Default::default()
    })
}

/// Polls the non-blocking mode until it is decided (each call returns at once).
fn settle(gpu: &Gpu) -> Mode {
    let t = Instant::now();
    loop {
        let c = Instant::now();
        let m = tsq::mode(gpu);
        assert!(
            c.elapsed() < Duration::from_millis(20),
            "mode() never waits"
        );
        if m != Mode::Undecided {
            return m;
        }
        assert!(t.elapsed() < Duration::from_secs(3), "never decided");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn gpu_mode_from_the_clock_answer() {
    let f = fake(2, false, 24_000_000);
    let gpu = fake_gpu(f.clone());
    let before = tsq::qpc();
    tsq::start(&gpu);
    assert_eq!(f.asks.load(Ordering::Relaxed), 1, "asked at creation");
    assert_eq!(
        tsq::mode(&gpu),
        Mode::Undecided,
        "rate pending: undecided, no wait"
    );
    let Mode::Gpu(cal) = settle(&gpu) else {
        panic!("GPU mode expected");
    };
    let after = tsq::qpc();
    assert_eq!(
        (cal.freq, cal.gpu, cal.qpf),
        (24_000_000, 5_000_000, tsq::qpf())
    );
    assert!(
        (before..=after).contains(&cal.qpc),
        "the answer's host time is taken"
    );
    assert_eq!(
        f.asks.load(Ordering::Relaxed),
        3,
        "two pending answers, then the rate"
    );
    assert_eq!(tsq::mode(&gpu), Mode::Gpu(cal), "decided once");
    assert_eq!(f.asks.load(Ordering::Relaxed), 3);
    force_on(false);
}

#[test]
fn a_silent_or_refusing_executor_keeps_cpu_times() {
    let f = fake(0, true, 24_000_000);
    let gpu = fake_gpu(f.clone());
    tsq::start(&gpu);
    let t = Instant::now();
    assert_eq!(
        tsq::mode(&gpu),
        Mode::Undecided,
        "no answer yet: undecided, no wait"
    );
    assert!(t.elapsed() < Duration::from_millis(20));
    assert_eq!(tsq::calibration(&gpu), None);
    // GetTimestampFrequency's wait gives up and fixes CPU times
    let t = Instant::now();
    assert_eq!(tsq::decide(&gpu), Mode::Cpu);
    let waited = t.elapsed();
    assert!(
        waited >= Duration::from_millis(450) && waited < Duration::from_secs(3),
        "{waited:?}"
    );
    assert_eq!(tsq::mode(&gpu), Mode::Cpu, "fixed");
    let gpu = fake_gpu(fake(0, false, 0));
    tsq::start(&gpu);
    assert_eq!(
        settle(&gpu),
        Mode::Cpu,
        "rate 0: the executor cannot sample"
    );
    let gpu = fake_gpu(fake(0, false, 24_000_000));
    force_on(false);
    tsq::start(&gpu);
    assert_eq!(tsq::mode(&gpu), Mode::Cpu, "switch off");
}

#[test]
fn a_late_answer_still_turns_gpu_on() {
    let f = fake(0, false, 24_000_000);
    let gpu = fake_gpu(f.clone());
    // the first request is lost (the executor took it without answering)
    f.silent.store(true, Ordering::Relaxed);
    tsq::start(&gpu);
    assert_eq!(tsq::mode(&gpu), Mode::Undecided);
    f.silent.store(false, Ordering::Relaxed);
    assert_eq!(tsq::mode(&gpu), Mode::Undecided, "still in flight");
    // a frame later its fence completed without an answer: asked again, then decided
    rec(&gpu, |r| r.flush());
    assert!(
        matches!(settle(&gpu), Mode::Gpu(_)),
        "GPU after a late answer"
    );
    assert_eq!(f.asks.load(Ordering::Relaxed), 2);
    force_on(false);
}

#[test]
fn calibration_is_refreshed_without_waiting() {
    let f = fake(0, false, 1_000_000_000);
    let gpu = fake_gpu(f.clone());
    tsq::start(&gpu);
    let Mode::Gpu(_) = settle(&gpu) else {
        panic!("GPU mode expected");
    };
    let cal = tsq::calibration(&gpu).expect("cal");
    assert_eq!(tsq::calibration(&gpu), Some(cal), "young: no new request");
    assert_eq!(f.asks.load(Ordering::Relaxed), 1);
    let old = Cal {
        qpc: cal.qpc.saturating_sub(6 * cal.qpf),
        ..cal
    };
    rec(&gpu, |r| r.ts_decide(Mode::Gpu(old)));
    f.tick.store(9_000_000_000, Ordering::Relaxed);
    assert_eq!(
        tsq::calibration(&gpu),
        Some(old),
        "old: extrapolated, a fresh pair asked for"
    );
    assert_eq!(f.asks.load(Ordering::Relaxed), 2);
    let fresh = tsq::calibration(&gpu).expect("cal");
    assert_eq!(
        fresh.gpu, 9_000_000_000,
        "the fresh pair, taken by the next call"
    );
    force_on(false);
}

#[test]
fn pool_slots_read_the_gpu_write() {
    let f = fake(0, false, 24_000_000);
    let gpu = fake_gpu(f.clone());
    tsq::start(&gpu);
    assert!(matches!(settle(&gpu), Mode::Gpu(_)));
    let (s, fence) = rec(&gpu, |r| {
        let s = r.ts_slot(tsq::pool_memory).expect("slot");
        r.ts_end(&s);
        (s, r.work_fence())
    })
    .unwrap();
    assert_eq!(
        s.gpu_time(),
        None,
        "not written before the work is submitted"
    );
    rec(&gpu, |r| r.submit_through(fence));
    assert_eq!(s.gpu_time(), Some(5_000_000), "the GPU's time");
    rec(&gpu, |r| r.ts_end(&s));
    assert_eq!(s.read(), 0, "End zeroes it again");
    rec(&gpu, |r| r.flush());
    assert_eq!(s.gpu_time(), Some(5_001_000));
    force_on(false);
}

/// The default (switch off): D3D11 timestamps are nanoseconds, the disjoint query says 1 GHz, never
/// disjoint.
#[test]
fn d3d11_timestamps_default_to_cpu_nanoseconds() {
    force_on(false);
    let (dev, ctx) = device();
    let q = |ty| {
        let d = D3D11_QUERY_DESC {
            Query: ty,
            MiscFlags: 0,
        };
        let mut q = None;
        // SAFETY: plain COM call.
        unsafe { dev.CreateQuery(&d, Some(&mut q)) }.unwrap();
        q.unwrap()
    };
    let (dj, t0, t1) = (
        q(D3D11_QUERY_TIMESTAMP_DISJOINT),
        q(D3D11_QUERY_TIMESTAMP),
        q(D3D11_QUERY_TIMESTAMP),
    );
    let read = |a: &ID3D11Query, out: &mut [u8]| {
        let t = Instant::now();
        loop {
            // (S_FALSE is a success code here too: done once the result was written)
            out.fill(0);
            // SAFETY: `out` holds the bytes passed.
            unsafe { ctx.GetData(a, Some(out.as_mut_ptr().cast()), out.len() as u32, 0) }
                .expect("GetData");
            if out[..8].iter().any(|&b| b != 0) {
                return;
            }
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "query never completed"
            );
        }
    };
    // SAFETY: plain COM calls.
    unsafe {
        ctx.Begin(&dj);
        ctx.End(&t0);
        std::thread::sleep(Duration::from_millis(2));
        ctx.End(&t1);
        ctx.End(&dj);
        let mut bad = [0u8; 4];
        assert!(
            ctx.GetData(&t0, Some(bad.as_mut_ptr().cast()), 4, 0)
                .is_err(),
            "size 8 only"
        );
    }
    let (mut a, mut b, mut d) = ([0u8; 8], [0u8; 8], [0u8; 16]);
    read(&t0, &mut a);
    read(&t1, &mut b);
    read(&dj, &mut d);
    let (a, b) = (u64::from_le_bytes(a), u64::from_le_bytes(b));
    assert!(b >= a + 1_000_000, "{a} -> {b}: 2 ms apart in nanoseconds");
    assert_eq!(
        u64::from_le_bytes(d[..8].try_into().unwrap()),
        1_000_000_000
    );
    assert_eq!(d[8], 0, "not disjoint");
}
