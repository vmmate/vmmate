//! loom model checks of the encode-ahead claim protocol (test-only, never shipped):
//! RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR=<lane target>/loom cargo test -p vmmate-gpu --release --lib ahead::loom_tests
//!
//! Invariants: a result is delivered (taken, or handed back for dropping) exactly once; a steal
//! and a worker's start never both win; a cancelled claim is settled only after the worker's
//! finish; every run ends TAKEN or DEAD.

use loom::sync::Arc;
use loom::sync::atomic::{AtomicUsize, Ordering};
use loom::thread;

use super::{Claim12, DEAD, TAKEN, Take};

/// Counts its drops: each result must be dropped exactly once.
struct Out(Arc<AtomicUsize>);

impl Drop for Out {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn end_state(c: &Claim12<Out>) -> u32 {
    c.state.load(Ordering::SeqCst)
}

#[test]
fn worker_against_take() {
    loom::model(|| {
        let drops = Arc::new(AtomicUsize::new(0));
        let c = Arc::new(Claim12::<Out>::default());
        let (c2, d2) = (c.clone(), drops.clone());
        let w = thread::spawn(move || {
            if c2.start() {
                drop(c2.finish(Some(Out(d2))));
                true
            } else {
                false
            }
        });
        let t = c.take();
        let started = w.join().unwrap();
        let t2 = c.take();
        let got = matches!(t, Take::Ready(_)) || matches!(t2, Take::Ready(_));
        match t {
            Take::Steal => assert!(!started, "a steal and a start both won"),
            Take::Busy | Take::Ready(_) => assert!(started),
            Take::Gone(_) => unreachable!("nothing cancels"),
        }
        assert_eq!(got, started, "an encoded result is delivered once");
        drop((t, t2));
        assert_eq!(drops.load(Ordering::SeqCst), usize::from(started));
        assert!(matches!(end_state(&c), TAKEN));
    });
}

#[test]
fn worker_against_cancel_and_settled() {
    loom::model(|| {
        let drops = Arc::new(AtomicUsize::new(0));
        // 1 while the worker reads the arena (start to finish), 2 once it left
        let arena = Arc::new(AtomicUsize::new(0));
        let c = Arc::new(Claim12::<Out>::default());
        let (c2, d2, a2) = (c.clone(), drops.clone(), arena.clone());
        let w = thread::spawn(move || {
            if c2.start() {
                a2.store(1, Ordering::SeqCst);
                a2.store(2, Ordering::SeqCst);
                drop(c2.finish(Some(Out(d2))));
            }
        });
        let (back, reading) = c.cancel();
        drop(back);
        if reading {
            // the ack may go only once the worker is out of the arena
            while !c.settled() {
                thread::yield_now();
            }
            assert_eq!(
                arena.load(Ordering::SeqCst),
                2,
                "settled while the worker reads"
            );
        }
        w.join().unwrap();
        // a second cancel (the reset after a re-close) changes nothing
        let (again, _) = c.cancel();
        assert!(again.is_none());
        assert!(c.settled());
        assert!(matches!(end_state(&c), DEAD));
        assert!(drops.load(Ordering::SeqCst) <= 1, "dropped at most once");
        assert!(matches!(c.take(), Take::Gone(false)));
    });
}

#[test]
fn abandon_against_take_and_cancel() {
    loom::model(|| {
        let c = Arc::new(Claim12::<Out>::default());
        let c2 = c.clone();
        let w = thread::spawn(move || {
            if c2.start() {
                assert!(c2.finish(None).is_none());
            }
        });
        let t = c.take();
        let (_, reading) = c.cancel();
        w.join().unwrap();
        assert!(c.settled());
        assert!(!matches!(t, Take::Ready(_)));
        let end = end_state(&c);
        assert!(end == DEAD || end == TAKEN, "end {end}, reading {reading}");
    });
}
