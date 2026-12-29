//! Model checks (loom) of the native heap's destroy protocol (crates/vmmate-xtajit/src/nheap.rs,
//! docs/designs/native-dlls.md 4.7). The models mirror the protocol, not the code line by line:
//! a heap is a lock-protected state plus a generation word; a thread cache's way holds blocks
//! and the generation it adopted.
//!
//! `RUSTFLAGS="--cfg loom" cargo test -p vmmate-xtajit --release --test loom_heap`
#![cfg(loom)]

use loom::sync::Mutex;
use loom::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};
use loom::thread;
use std::sync::Arc;

/// One heap id: its state (the free blocks, tagged with the incarnation that owns them) and
/// its generation.
struct Heap {
    free: Mutex<Vec<(u32, u32)>>,
    gen_: AtomicU32,
}

/// A thread exits and gives its cached blocks back (`Way::flush`) while another thread
/// destroys the heap and the id serves the handle's next heap (`destroy` + `register`).
/// `under_lock`: the fixed order (generation compared with the heap's lock held); false: the
/// original order (compared before taking the lock).
fn exit_vs_destroy(under_lock: bool) {
    loom::model(move || {
        let h = Arc::new(Heap {
            free: Mutex::new(Vec::new()),
            gen_: AtomicU32::new(0),
        });
        // the exiting thread's way: generation 0, two cached blocks of incarnation 0
        let h1 = h.clone();
        let exiting = thread::spawn(move || {
            let way_gen = 0u32;
            let blocks = [(0u32, 1u32), (0, 2)];
            let ok_before = h1.gen_.load(Ordering::Acquire) == way_gen;
            let mut st = h1.free.lock().unwrap();
            let ok = if under_lock {
                h1.gen_.load(Ordering::Acquire) == way_gen
            } else {
                ok_before
            };
            if ok {
                st.extend_from_slice(&blocks);
            }
        });
        // destroy: take the state, bump the generation (lock held); then the next heap at the
        // id starts empty (register) and frees one block of its own
        {
            let mut st = h.free.lock().unwrap();
            st.clear();
            h.gen_.fetch_add(1, Ordering::Release);
        }
        {
            let mut st = h.free.lock().unwrap();
            if under_lock {
                // register: a reused id starts empty
                st.clear();
            }
            st.push((1, 10));
        }
        exiting.join().unwrap();
        let st = h.free.lock().unwrap();
        assert!(
            st.iter().all(|&(inc, _)| inc == 1),
            "a destroyed incarnation's block reached the next heap: {:?}",
            *st
        );
    });
}

#[test]
fn exit_give_back_vs_destroy() {
    exit_vs_destroy(true);
}

/// The original order is caught by the model.
#[test]
#[should_panic(expected = "destroyed incarnation")]
fn exit_give_back_vs_destroy_original_order_fails() {
    exit_vs_destroy(false);
}

/// Deferred reclamation (store buffering): an inline T0 operation compares the way's
/// generation and then uses the heap's span; the destroy bumps the generation, reads the
/// thread's quiescence counter, and hands the span to another heap only once the counter
/// moved. The thread bumps the counter at its T1 entries, each followed by a full fence; the
/// destroy fences between its bump and its read. `thread_fence` / `destroy_fence`: false drops
/// that side's fence (store buffering needs both: the model must find the reuse of a span
/// still in use when either is missing).
fn t0_vs_reclaim(thread_fence: bool, destroy_fence: bool) {
    loom::model(move || {
        let gen_ = Arc::new(AtomicU32::new(0));
        let quiet = Arc::new(AtomicU64::new(0));
        // 0: the dead heap's span, 1: given to another heap
        let span = Arc::new(AtomicU32::new(0));
        let (g1, q1, s1) = (gen_.clone(), quiet.clone(), span.clone());
        let t = thread::spawn(move || {
            // a T1 entry (quiescent point), then a T0 operation, then the next T1 entry
            q1.store(1, Ordering::Relaxed);
            if thread_fence {
                fence(Ordering::SeqCst);
            }
            if g1.load(Ordering::Relaxed) == 0 {
                // the way is current: the operation uses the heap's span
                assert_eq!(
                    s1.load(Ordering::Acquire),
                    0,
                    "the span was reused under an operation"
                );
            }
            q1.store(2, Ordering::Release);
        });
        // destroy
        gen_.store(1, Ordering::Relaxed);
        if destroy_fence {
            fence(Ordering::SeqCst);
        }
        let q0 = quiet.load(Ordering::Acquire);
        // reclaim (once): the span goes to another heap when the counter moved since
        if quiet.load(Ordering::Acquire) != q0 || q0 == 2 {
            span.store(1, Ordering::Release);
        }
        t.join().unwrap();
    });
}

#[test]
fn t0_operation_vs_reclaim() {
    t0_vs_reclaim(true, true);
}

#[test]
#[should_panic(expected = "reused under an operation")]
fn t0_operation_vs_reclaim_without_fences_fails() {
    t0_vs_reclaim(false, false);
}

/// The thread's fence alone matters: without it (the destroy still fencing) the counter store
/// can sit in the store buffer past the generation load.
#[test]
#[should_panic(expected = "reused under an operation")]
fn t0_operation_vs_reclaim_without_thread_fence_fails() {
    t0_vs_reclaim(false, true);
}
