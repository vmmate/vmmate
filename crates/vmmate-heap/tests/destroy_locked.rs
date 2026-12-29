// HeapDestroy while the destroying thread holds the heap lock (HeapLock across HeapDestroy), racing
// threads whose exit flush waits for that lock: the flush must give up (it sees the heap dying)
// even when it checked just before destroy set dying and fell asleep after destroy's first kick.
// Every wait sleeps a few ms before it blocks so that the lost-wake window is hit on most rounds.

mod common;

use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use vmmate_heap::heap;

#[test]
fn destroy_under_heap_lock_does_not_wait_forever_for_exiting_threads() {
    common::init();
    common::WAIT_DELAY_MS.store(5, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for round in 0..20usize {
            let h = heap::create(0, std::ptr::null_mut(), 0, 0, 0) as usize;
            assert_ne!(h, 0);
            let ready = Arc::new(Barrier::new(3));
            let locked = Arc::new(Barrier::new(3));
            let ts: Vec<_> = (0..2)
                .map(|t| {
                    let (ready, locked) = (ready.clone(), locked.clone());
                    std::thread::spawn(move || {
                        let hp = h as *mut u8;
                        let v: Vec<_> = (0..16)
                            .map(|j| heap::alloc(hp, 0, 16 + j * 8 + t).unwrap())
                            .collect();
                        for p in v {
                            heap::free(hp, 0, p);
                        }
                        ready.wait();
                        locked.wait();
                        // exit: the thread-exit flush waits for the heap lock taken below
                    })
                })
                .collect();
            let hp = h as *mut u8;
            ready.wait();
            assert!(heap::lock(hp));
            locked.wait();
            std::thread::sleep(Duration::from_micros(500 + (round as u64 % 4) * 500));
            assert!(heap::destroy(hp).is_null());
            for t in ts {
                t.join().unwrap();
            }
        }
        tx.send(()).unwrap();
    });
    rx.recv_timeout(Duration::from_secs(60))
        .expect("HeapDestroy with the heap lock held hung on a thread-exit flush");
}
