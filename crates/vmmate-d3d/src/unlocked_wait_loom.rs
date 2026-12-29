//! F3 loom model (test-only, never shipped): the lock protocol of `VMMATE_D3D_UNLOCKED_WAIT` with
//! the recorder, D3D12's replay lock, a per-buffer mapping lock and the GPU reduced to their
//! shared state. loom runs every interleaving and checks: no deadlock in the lock order
//! (replay -> recorder, buffer mapping -> recorder; no lock held while waiting for the GPU),
//! a renamed dynamic region is handed out only once the GPU finished with it, and readback
//! memory is read only after its fence (a reader that gives up retires it instead).
//!
//! RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR=target/loom cargo test -p vmmate-d3d --release --lib unlocked_wait_loom

use loom::sync::atomic::{AtomicU64, Ordering};
use loom::sync::{Arc, Mutex};

/// The recorder's state that matters here.
struct Rec {
    /// The fence after which the GPU is done with each region of one dynamic buffer.
    region_fence: [u64; 2],
    cur: usize,
    /// The scope's deferred wait (`Recorder::deferred`).
    deferred: Option<u64>,
    /// Device calls of other threads (CreateBuffer) that got the lock.
    creates: u32,
    /// Retired readback memory: (fence, bytes), freed only once the fence completed.
    retired: Vec<(u64, Arc<AtomicU64>)>,
}

struct Dev {
    rec: Mutex<Rec>,
    replay: Mutex<()>,
    /// One dynamic buffer's mapping lock (DynMem).
    dyn_map: Mutex<()>,
    /// Last fence submitted (published under the recorder lock, read by the executor
    /// without it, as the ring's commit is).
    submitted: AtomicU64,
    completed: AtomicU64,
    /// What the GPU wrote into readback memory, per fence (0: not yet).
    published: Arc<AtomicU64>,
}

impl Dev {
    fn new() -> Arc<Dev> {
        Arc::new(Dev {
            rec: Mutex::new(Rec {
                region_fence: [0; 2],
                cur: 0,
                deferred: None,
                creates: 0,
                retired: Vec::new(),
            }),
            replay: Mutex::new(()),
            dyn_map: Mutex::new(()),
            submitted: AtomicU64::new(0),
            completed: AtomicU64::new(0),
            published: Arc::new(AtomicU64::new(0)),
        })
    }

    /// The executor: completes submitted fences in order, taking no device lock. Before it
    /// reports a fence it writes that fence's readback bytes (the readback rides in it).
    fn gpu(&self, fences: u64) {
        let mut done = 0;
        while done < fences {
            let submitted = self.submitted.load(Ordering::Acquire);
            if done < submitted {
                done += 1;
                self.published.store(done, Ordering::Release);
                self.completed.store(done, Ordering::Release);
            } else {
                loom::thread::yield_now();
            }
        }
    }

    /// Submits the next fence (call under the recorder lock).
    fn submit(&self) -> u64 {
        self.submitted.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// FenceTicket::wait: no lock held.
    fn wait(&self, value: u64) {
        while self.completed.load(Ordering::Acquire) < value {
            loom::thread::yield_now();
        }
    }

    /// Map(WRITE_DISCARD) of the dynamic buffer: rename to the other region; if the GPU still
    /// reads it, the wait is left to the scope's end (after the recorder lock), with the
    /// buffer's mapping lock held throughout. Returns the region handed to the app.
    fn map_discard(&self) -> usize {
        let _m = self.dyn_map.lock().unwrap();
        let (next, wait) = {
            let mut r = self.rec.lock().unwrap();
            let cur = r.cur;
            // the work recorded so far reads the current region: submitted now
            let f = self.submit();
            r.region_fence[cur] = f;
            let next = 1 - cur;
            let busy = r.region_fence[next];
            if self.completed.load(Ordering::Acquire) < busy {
                r.deferred = Some(busy);
            }
            r.cur = next;
            (next, r.deferred.take())
        };
        if let Some(f) = wait {
            self.wait(f);
        }
        let f = self.rec.lock().unwrap().region_fence[next];
        assert!(
            self.completed.load(Ordering::Acquire) >= f,
            "a region handed out while the GPU still reads it"
        );
        next
    }

    /// Map(READ) through a ticket: readback submitted under the lock, waited for outside,
    /// bytes read after. `give_up`: the waiter gives up (executor gone) and retires the memory.
    fn readback(&self, give_up: bool) {
        let mem = self.published.clone();
        let fence = {
            let _r = self.rec.lock().unwrap();
            self.submit()
        };
        if give_up {
            self.rec.lock().unwrap().retired.push((fence, mem));
            return;
        }
        self.wait(fence);
        assert!(
            mem.load(Ordering::Acquire) >= fence,
            "read before the GPU wrote it"
        );
    }

    /// Frees retired memory whose fence completed (the recorder does it at a submission).
    fn free_retired(&self) {
        let done = self.completed.load(Ordering::Acquire);
        let mut r = self.rec.lock().unwrap();
        r.retired.retain(|(f, _)| *f > done);
    }

    /// D3D12's queued Present: frame-latency wait after both the recorder and the replay
    /// lock are released.
    fn d3d12_present(&self) {
        let ticket = {
            let _order = self.replay.lock().unwrap();
            let _r = self.rec.lock().unwrap();
            Some(self.submit())
        };
        if let Some(f) = ticket {
            self.wait(f);
        }
    }

    /// ExecuteCommandLists: replay lock, then the recorder (the one order).
    fn d3d12_execute(&self) {
        let _order = self.replay.lock().unwrap();
        let mut r = self.rec.lock().unwrap();
        r.creates += 1;
    }

    /// CreateBuffer on a loader thread: the recorder only, briefly.
    fn create(&self) {
        self.rec.lock().unwrap().creates += 1;
    }
}

/// loom with a preemption bound (the usual 2-3 finds ordering bugs; unbounded, the GPU's
/// spin makes the state space explode).
fn model(f: impl Fn() + Sync + Send + 'static) {
    let mut b = loom::model::Builder::new();
    b.preemption_bound = Some(3);
    b.check(f);
}

#[test]
fn unlocked_wait_loom_dynamic_map_and_create() {
    model(|| {
        let d = Dev::new();
        let (d1, d2) = (d.clone(), d.clone());
        let render = loom::thread::spawn(move || {
            d1.map_discard();
            d1.map_discard();
        });
        let loader = loom::thread::spawn(move || d2.create());
        d.gpu(2);
        render.join().unwrap();
        loader.join().unwrap();
        assert_eq!(d.rec.lock().unwrap().creates, 1);
    });
}

#[test]
fn unlocked_wait_loom_readback_and_retire() {
    model(|| {
        let d = Dev::new();
        let (d1, d2) = (d.clone(), d.clone());
        let reader = loom::thread::spawn(move || d1.readback(false));
        let quitter = loom::thread::spawn(move || {
            d2.readback(true);
            d2.free_retired();
        });
        d.gpu(2);
        reader.join().unwrap();
        quitter.join().unwrap();
        d.free_retired();
        assert!(
            d.rec.lock().unwrap().retired.is_empty(),
            "freed once complete"
        );
    });
}

#[test]
fn unlocked_wait_loom_d3d12_present_and_execute() {
    model(|| {
        let d = Dev::new();
        let (d1, d2) = (d.clone(), d.clone());
        let queue = loom::thread::spawn(move || d1.d3d12_present());
        let other = loom::thread::spawn(move || {
            d2.d3d12_execute();
            d2.create();
        });
        d.gpu(1);
        queue.join().unwrap();
        other.join().unwrap();
        assert_eq!(d.rec.lock().unwrap().creates, 2);
    });
}
