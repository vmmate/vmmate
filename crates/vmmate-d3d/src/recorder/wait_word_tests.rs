//! G21 (`VMMATE_D3D_WAIT_WORD`): with a consumer that wakes the read cursor's sleepers, a full
//! ring (KA1 back-pressure and `VMMATE_RING_SPACE_WAIT`) and the reserve before the lock sleep on
//! the read cursor in the executor's wait (`vmmate_gpucmd::ring::WAIT_READ`) instead of
//! yielding and sleeping; with the switch off they poll as before. A real consumer thread, the
//! wait protocol of `vmmate_gpucmd::waitword` and an emulated futex (no GPU, any host).

use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use vmmate_gpucmd::WaitWords;
use vmmate_gpucmd::cmd::{Any, Cmd, ShaderStage};
use vmmate_gpucmd::ring::{Consumer, ring_bytes};
use vmmate_gpucmd::waitword::wait_once;

const RING: usize = 16 << 10;
/// Longer than any honest wake takes, short enough that a lost wake fails the test, not hangs it.
const LOST: Duration = Duration::from_secs(5);

/// A futex made of a mutex and a condition variable (the sleep compares the word under the lock).
#[derive(Default)]
struct Futex {
    m: Mutex<()>,
    cv: Condvar,
}

impl Futex {
    fn sleep(&self, word: &AtomicU64, seen: u64, timeout: Duration) {
        let g = self.m.lock().unwrap();
        if word.load(Ordering::SeqCst) != seen {
            return;
        }
        let _ = self.cv.wait_timeout(g, timeout).unwrap();
    }

    fn wake_all(&self) {
        let _g = self.m.lock().unwrap();
        self.cv.notify_all();
    }
}

/// The executor's side: whether it may drain (a gate the test opens), kicks, stop.
#[derive(Default)]
struct Exec {
    state: Mutex<(u64, bool, bool)>,
    cv: Condvar,
}

impl Exec {
    fn kick(&self) {
        self.state.lock().unwrap().0 += 1;
        self.cv.notify_all();
    }
    fn open(&self) {
        self.state.lock().unwrap().2 = true;
        self.cv.notify_all();
    }
    fn stop(&self, t: std::thread::JoinHandle<u32>) -> u32 {
        self.state.lock().unwrap().1 = true;
        self.cv.notify_all();
        t.join().expect("executor thread")
    }
}

/// What the executor's wait saw: read-cursor waits, fence waits, the longest read wait.
#[derive(Default)]
struct Seen {
    read_waits: AtomicU64,
    longest_ns: AtomicU64,
}

struct Rig {
    r: Recorder,
    exec: Arc<Exec>,
    seen: Arc<Seen>,
    words: Arc<WaitWords>,
    futex: Arc<Futex>,
    done: Arc<AtomicU64>,
    thread: std::thread::JoinHandle<u32>,
}

/// The executor's wait (`vmm_gpu_wait`'s contract): a [`ring::WAIT_READ`] request sleeps on the
/// read cursor once (registered, so the consumer wakes it) and answers the read cursor; any other
/// value polls the completed fence.
fn executor_wait(
    words: &WaitWords,
    futex: &Futex,
    seen: &Seen,
    done: &AtomicU64,
    value: u64,
    ms: u32,
) -> u64 {
    if value & ring::WAIT_READ != 0 {
        seen.read_waits.fetch_add(1, Ordering::Relaxed);
        let t = Instant::now();
        let v = wait_once(
            words.read(),
            words.read_waiters(),
            value & !ring::WAIT_READ,
            |s| futex.sleep(words.read(), s, LOST),
        );
        seen.longest_ns
            .fetch_max(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
        return v;
    }
    let until = Instant::now() + Duration::from_millis(u64::from(ms));
    while done.load(Ordering::Acquire) < value && Instant::now() < until {
        std::thread::sleep(Duration::from_micros(20));
    }
    done.load(Ordering::Acquire)
}

/// A recorder on an executor thread that drains on each kick once `gate` is open (open at once
/// unless `gated`), publishing its read cursor every `release_every` bytes and, with `wake`,
/// waking the read cursor's sleepers; `word` is the recorder's switch.
fn rig(word: bool, wake: bool, gated: bool, release_every: u64) -> Rig {
    let ring = Mapping::host(ring_bytes(RING)).expect("ring");
    let heap = Mapping::host(64 << 10).expect("heap");
    let mut r = Recorder::new(ring, heap).expect("recorder");
    r.set_wait_word(word);
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the thread (joined before the recorder drops); one consumer.
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    c.set_release_every(release_every);
    // SAFETY: the ring outlives every user of the words (the rig holds the recorder).
    let words = Arc::new(unsafe { WaitWords::new(base) });
    let futex = Arc::new(Futex::default());
    let f = futex.clone();
    if wake {
        c.set_read_wake(Some(Arc::new(move || f.wake_all())));
    }
    let exec = Arc::new(Exec::default());
    if !gated {
        exec.open();
    }
    let done = Arc::new(AtomicU64::new(0));
    let (e, d) = (exec.clone(), done.clone());
    let thread = std::thread::spawn(move || {
        let (mut kicks, mut n) = (0, 0u32);
        loop {
            let stop = {
                let mut st = e.state.lock().unwrap();
                while !st.1 && (st.0 == kicks || !st.2) {
                    st = e.cv.wait(st).unwrap();
                }
                kicks = st.0;
                st.1
            };
            let mut taken = 0u32;
            while let Some(rec) = c.next_any() {
                match rec.expect("valid record") {
                    Any::Core(Cmd::SetConstantBytes { bytes, .. }) => {
                        let seq = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                        assert_eq!(seq, n, "in order");
                        n += 1;
                    }
                    Any::Core(Cmd::Fence { value }) => {
                        c.signal_fence(value);
                        d.fetch_max(value, Ordering::Release);
                    }
                    _ => {}
                }
                taken += 1;
                if taken.is_multiple_of(8) {
                    std::thread::sleep(Duration::from_micros(30));
                }
            }
            c.release();
            if stop {
                return n;
            }
        }
    });
    r.set_kick(Box::new(|| {}));
    let seen = Arc::new(Seen::default());
    let (w, k, s, f2, d2) = (
        words.clone(),
        exec.clone(),
        seen.clone(),
        futex.clone(),
        done.clone(),
    );
    r.set_async(Async {
        kick: Box::new(move |_| k.kick()),
        wait: Box::new(move |value, ms| executor_wait(&w, &f2, &s, &d2, value, ms)),
    });
    Rig {
        r,
        exec,
        seen,
        words,
        futex,
        done,
        thread,
    }
}

fn push_seq(r: &mut Recorder, seq: u32, words: usize) {
    let bytes: Vec<u8> = (0..words.max(1)).flat_map(|_| seq.to_le_bytes()).collect();
    r.tx.push(&Cmd::SetConstantBytes {
        stage: ShaderStage::Vertex,
        slot: seq % limits::CONSTANT_BUFFERS,
        bytes: &bytes,
    });
}

/// Both arms of a full ring (KA1 back-pressure, then `VMMATE_RING_SPACE_WAIT`): every record
/// arrives once and in order, no synchronous kick, and the wait sleeps on the read cursor only
/// with the switch on. Small release steps make thousands of publish/sleep races: no sleep gets
/// near the lost-wake bound.
#[test]
fn full_ring_sleeps_on_the_read_cursor_both_arms() {
    for space_wait in [false, true] {
        for word in [true, false] {
            let mut g = rig(word, true, false, 64);
            g.r.set_kick_async(!space_wait);
            g.r.set_ring_space_wait(space_wait);
            const N: u32 = 4000;
            for i in 0..N {
                push_seq(&mut g.r, i, 1 + (i as usize * 37) % 300);
                if i % 64 == 63 {
                    g.r.tx.commit_kick();
                }
            }
            g.r.flush();
            let fence = g.r.stats().fence;
            assert!(g.r.wait_fence(fence), "everything completes");
            let ks = g.r.kick_stats();
            let n = g.exec.stop(g.thread);
            let what = format!("space_wait {space_wait} word {word}: {ks:?}");
            assert_eq!(n, N, "{what}");
            assert!(ks.ring_full > 0, "the ring filled: {what}");
            assert_eq!((ks.sync, ks.ring_full_fallbacks), (0, 0), "{what}");
            let reads = g.seen.read_waits.load(Ordering::Relaxed);
            if word {
                assert!(reads > 0, "slept on the read cursor: {what}");
                let longest = Duration::from_nanos(g.seen.longest_ns.load(Ordering::Relaxed));
                assert!(longest < LOST / 2, "a lost wake ({longest:?}): {what}");
            } else {
                assert_eq!(reads, 0, "the kill switch polls as before: {what}");
            }
            assert_eq!(g.words.read_waiters().load(Ordering::Relaxed), 0, "{what}");
        }
    }
}

/// A consumer without the wake (an executor before G21, or its own switch off) is never asked
/// for a read-cursor wait, whatever the recorder's switch says.
#[test]
fn no_read_wait_without_the_consumers_wake() {
    let mut g = rig(true, false, false, 64);
    assert!(!g.r.tx.prod.read_wake());
    g.r.set_kick_async(true);
    for i in 0..2000 {
        push_seq(&mut g.r, i, 64);
    }
    g.r.flush();
    let fence = g.r.stats().fence;
    assert!(g.r.wait_fence(fence));
    assert_eq!(g.exec.stop(g.thread), 2000);
    assert_eq!(g.seen.read_waits.load(Ordering::Relaxed), 0);
}

/// `VMMATE_RING_SPACE_WAIT`'s reserve before the lock, both arms: the app thread waits for ring
/// room without the lock while the executor is held back; once it drains, the wait ends on the
/// consumer's wake (switch on: a read-cursor sleep; off: polling).
#[test]
fn reserve_sleeps_on_the_read_cursor_both_arms() {
    for word in [true, false] {
        let mut g = rig(word, true, true, 1024);
        g.r.set_ring_space_wait(true);
        let (w, f, s, d) = (
            g.words.clone(),
            g.futex.clone(),
            g.seen.clone(),
            g.done.clone(),
        );
        g.r.set_ring_reserve(Arc::new(move |value, ms| {
            if value == 0 && ms == 0 {
                return 0;
            }
            executor_wait(&w, &f, &s, &d, value, ms)
        }));
        let res = g.r.ring_reserve().expect("a reserve");
        let mut n = 0;
        while RING as u64 - g.r.tx.prod.written() >= res.bytes {
            push_seq(&mut g.r, n, 64);
            n += 1;
        }
        let gpu = Arc::new(Mutex::new(g.r));
        let (g2, r2) = (gpu.clone(), res.clone());
        let finished = Arc::new(AtomicBool::new(false));
        let fin = finished.clone();
        let app = std::thread::spawn(move || {
            reserve_ring(&r2, 0, |need| g2.lock().unwrap().reserve_target(need));
            let mut r = g2.lock().unwrap();
            push_seq(&mut r, n, 64);
            r.tx.commit_kick();
            fin.store(true, Ordering::Release);
        });
        let t = Instant::now();
        while res.probe().0 < 1 || (word && g.seen.read_waits.load(Ordering::Relaxed) < 1) {
            assert!(
                t.elapsed() < Duration::from_secs(60),
                "word {word}: no wait began"
            );
            std::thread::yield_now();
        }
        assert!(
            !finished.load(Ordering::Acquire),
            "word {word}: still waiting"
        );
        g.exec.open();
        app.join().expect("app thread");
        {
            let mut r = gpu.lock().unwrap();
            r.flush();
            let fence = r.stats().fence;
            assert!(r.wait_fence(fence), "everything completes");
        }
        assert_eq!(g.exec.stop(g.thread), n + 1, "word {word}");
        let reads = g.seen.read_waits.load(Ordering::Relaxed);
        if word {
            assert!(reads >= 1, "slept on the read cursor");
            let longest = Duration::from_nanos(g.seen.longest_ns.load(Ordering::Relaxed));
            assert!(longest < LOST / 2, "a lost wake ({longest:?})");
        } else {
            assert_eq!(reads, 0, "the kill switch polls as before");
        }
        let r = gpu.lock().unwrap();
        assert_eq!(r.space_stats().reserve_waits, 1, "word {word}");
        assert_eq!(r.kick_stats().sync, 0, "word {word}");
    }
}
