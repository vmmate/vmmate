//! Arena tests: records round-trip through the executor's reader over the list's ranges, page
//! spills, the bounded pool, and the Reset / acknowledgement state machine (H2).

use vmmate_gpucmd::cmd12::{Cmd12, Limits, Reader12};
use vmmate_gpucmd::wire::List;

use std::sync::Mutex;

use super::*;

fn draw(i: u32) -> Cmd12<'static> {
    Cmd12::Draw {
        vertices: 3,
        instances: 1,
        first_vertex: i,
        first_instance: 0,
    }
}

/// Decodes a closed list the way the executor will: each range in place, records in order.
fn read(c: &Closed) -> Vec<u32> {
    let mut out = Vec::new();
    for r in &c.ranges {
        // SAFETY: the ranges are live arena pages (the test holds the arena).
        let mut rd = unsafe {
            Reader12::from_raw(r.addr as usize as *const u8, r.len as usize, Limits::ANY)
        };
        while let Some(rec) = rd.next() {
            match rec.unwrap() {
                Cmd12::Draw { first_vertex, .. } => out.push(first_vertex),
                other => panic!("{other:?}"),
            }
        }
        assert!(rd.done());
    }
    out
}

#[test]
fn records_round_trip_across_pages() {
    let acks = AckTable::new(4);
    let pool = Mutex::new(Pool::new(8));
    let mut a = AllocArena::new();
    // 20-byte draws: 3277 fit a page, so 5000 spill into a second page.
    let mut w = a.writer(&pool, &acks);
    for i in 0..5000 {
        w.push(&draw(i)).unwrap();
    }
    let c = w.finish();
    assert_eq!(c.records, 5000);
    assert!(c.ranges.len() >= 2);
    assert!(c.ranges.iter().all(|r| r.addr % 4 == 0 && r.len % 4 == 0));
    assert_eq!(read(&c), (0..5000).collect::<Vec<_>>());
    // a second list of the same epoch follows the first in the same pages
    let mut w = a.writer(&pool, &acks);
    w.push(&draw(7)).unwrap();
    let c2 = w.finish();
    let end = c.ranges.last().map(|r| r.addr + u64::from(r.len)).unwrap();
    assert_eq!(c2.ranges[0].addr, end);
    assert_eq!(read(&c2), [7]);
    assert_eq!(lock(&pool).live(), 2);
}

#[test]
fn invalid_records_and_spent_pools_fall_back() {
    let acks = AckTable::new(1);
    let pool = Mutex::new(Pool::new(1));
    let mut a = AllocArena::new();
    let mut w = a.writer(&pool, &acks);
    assert_eq!(w.push(&Cmd12::Topology(99)), Err(Cause::Invalid));
    let big = [0u32; 64];
    assert_eq!(
        w.push(&Cmd12::RootConsts {
            bind: vmmate_gpucmd::cmd12::Bind::Graphics,
            param: 0,
            first: 0,
            values: List::Slice(&big),
        }),
        Ok(())
    );
    let mut n = 0;
    let r = loop {
        match w.push(&draw(n)) {
            Ok(()) => n += 1,
            Err(c) => break c,
        }
    };
    assert_eq!(r, Cause::Arena, "one page, then the pool is spent");
    assert!(n > 3000);
}

#[test]
fn reset_waits_for_the_ack_only_after_the_executor_saw_lists() {
    let acks = AckTable::new(2);
    let pool = Mutex::new(Pool::new(3));
    let mut a = AllocArena::new();
    // never sent: Reset frees at once, the page is reused
    a.writer(&pool, &acks).push(&draw(0)).unwrap();
    assert_eq!(a.reset(&acks), None);
    a.writer(&pool, &acks).push(&draw(1)).unwrap();
    assert_eq!(lock(&pool).live(), 1);
    // sent: Reset asks for an ack of epoch 3, and the old page is not reused before it
    let slot = a.note_sent(&acks).unwrap();
    let (epoch, ack) = a.reset(&acks).unwrap();
    assert_eq!((epoch, ack), (3, acks.addr(slot)));
    assert_eq!(ack % 8, 0);
    let mut w = a.writer(&pool, &acks);
    w.push(&draw(2)).unwrap();
    let fresh = w.finish();
    assert_eq!(
        lock(&pool).live(),
        2,
        "a fresh page while epoch 3 is unacknowledged"
    );
    a.note_sent(&acks).unwrap();
    assert_eq!(a.reset(&acks).map(|r| r.0), Some(4));
    // the executor acknowledges epoch 3: that page comes back, not the one of epoch 4
    acks.ack(slot, 3);
    let mut w = a.writer(&pool, &acks);
    w.push(&draw(3)).unwrap();
    let c = w.finish();
    assert_eq!(lock(&pool).live(), 2);
    assert_ne!(c.ranges[0].addr, fresh.ranges[0].addr);
    assert_eq!(read(&c), [3]);
}

#[test]
fn released_allocators_orphan_unacked_pages() {
    let acks = AckTable::new(1);
    let pool = Mutex::new(Pool::new(2));
    let mut a = AllocArena::new();
    a.writer(&pool, &acks).push(&draw(0)).unwrap();
    let slot = a.note_sent(&acks).unwrap();
    let (epoch, _) = a
        .release(&pool, &acks)
        .expect("the sent epoch needs its AllocReset");
    assert_eq!(acks.take(), None, "the slot waits with its orphan");
    // a second allocator gets a new page under the budget, then the pool is spent
    let mut b = AllocArena::new();
    b.writer(&pool, &acks).push(&draw(1)).unwrap();
    assert_eq!(lock(&pool).live(), 2);
    let mut c = AllocArena::new();
    assert_eq!(c.writer(&pool, &acks).push(&draw(2)), Err(Cause::Arena));
    // acknowledged: the orphan page and the slot come back
    acks.ack(slot, epoch);
    c.writer(&pool, &acks).push(&draw(3)).unwrap();
    assert_eq!(lock(&pool).live(), 2);
    assert_eq!(acks.take(), Some(slot));
}

#[test]
fn ack_slots_run_out() {
    let acks = AckTable::new(1);
    let mut a = AllocArena::new();
    let mut b = AllocArena::new();
    assert!(a.note_sent(&acks).is_some());
    assert!(a.note_sent(&acks).is_some(), "the same slot again");
    assert_eq!(b.note_sent(&acks), None);
    assert_eq!(acks.addr(5), 0);
}

#[test]
fn a_device_teardown_leaks_only_the_orphans_the_executor_may_still_read() {
    let acks = AckTable::new(2);
    let pool = Mutex::new(Pool::new(4));
    let mut a = AllocArena::new();
    let mut w = a.writer(&pool, &acks);
    w.push(&draw(7)).unwrap();
    let late = w.finish();
    a.note_sent(&acks).unwrap();
    a.release(&pool, &acks).expect("a sent epoch");
    let mut b = AllocArena::new();
    b.writer(&pool, &acks).push(&draw(8)).unwrap();
    let sb = b.note_sent(&acks).unwrap();
    let (eb, _) = b.release(&pool, &acks).expect("a sent epoch");
    acks.ack(sb, eb);
    assert_eq!(lock(&pool).orphans(), 2);
    lock(&pool).leak(&acks);
    assert_eq!(lock(&pool).orphans(), 0, "the acknowledged one was freed");
    drop(pool);
    assert_eq!(
        read(&late),
        [7],
        "the unacknowledged page outlives the pool"
    );
}
