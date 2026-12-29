// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! loom models of `area.rs`, which is compiled against loom's atomics here: every interleaving and
//! the weak-memory outcomes loom explores, including data races on the node bodies.
//!
//! `RUSTFLAGS="--cfg loom" CARGO_TARGET_DIR=target/loom LOOM_MAX_PREEMPTIONS=3 cargo test -p vmmate-nt --release --lib msgq::loom_tests`
//!
//! Not modelled: `srv_posted`'s gate, `mod.rs` (the private word beside `waiter`, `next_wake`; its statics do
//! not fit a model) and K3's sleep around these calls. Loom's SeqCst accesses are weaker than the real ones
//! (it treats them as AcqRel), so the fences carry the Dekker pairs here.

use super::area::{Area, Deque, Msg, QS_POST, Refused};
use loom::sync::Arc;
use loom::thread;

const GEN: u16 = 3;

fn area() -> Arc<Area> {
    let a: Arc<Area> = Arc::new(Area::new_for_model());
    a.init(GEN, 1, 0, 0);
    a
}

fn m(wparam: u64) -> Msg {
    Msg {
        wparam,
        lparam: !wparam,
        ..Msg::default()
    }
}

/// Two posters and the owner: every message once, whole, FIFO per poster, no node lost.
#[test]
fn two_posters_and_the_owner() {
    loom::model(|| {
        let a = area();
        let mut hs = vec![];
        for p in 0..2u64 {
            let a = a.clone();
            hs.push(thread::spawn(move || {
                let mut msg = m(p);
                msg.poster = p as u32;
                while let Err(e) = a.post(GEN, &msg, false) {
                    assert_eq!(e, Refused::Full);
                    thread::yield_now();
                }
            }));
        }
        let mut q = Deque::new();
        let mut got = [false; 2];
        let mut n = 0;
        while n < 2 {
            q.drain(&a, GEN);
            if let Some(v) = q.at(&a, 0) {
                assert_eq!(v.lparam, !v.wparam, "the fields travel together");
                assert!(!got[v.wparam as usize]);
                got[v.wparam as usize] = true;
                q.remove(&a, GEN, 0);
                n += 1;
            } else {
                thread::yield_now();
            }
        }
        for h in hs {
            h.join().unwrap();
        }
        assert!(a.freeze_audit(GEN, GEN + 1));
    });
}

/// One poster, two messages: FIFO across a drain in the middle. The free stack's reuse of a node
/// (the tag's job) happens when the owner frees one between the two posts.
#[test]
fn fifo_and_node_reuse() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || {
                for i in 0..2 {
                    while a.post(GEN, &m(i), true).is_err() {
                        thread::yield_now();
                    }
                }
            })
        };
        let mut q = Deque::new();
        let mut next = 0;
        while next < 2 {
            q.drain(&a, GEN);
            if let Some(v) = q.at(&a, 0) {
                assert_eq!(v.wparam, next);
                q.remove(&a, GEN, 0);
                next += 1;
            } else {
                thread::yield_now();
            }
        }
        p.join().unwrap();
    });
}

/// The Dekker pair: if the owner goes to sleep, the poster must have seen its waiter.
#[test]
fn no_lost_wake() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || a.post(GEN, &m(1), false).unwrap())
        };
        a.set_waiter(GEN, QS_POST);
        let would_sleep = !a.undrained(GEN);
        let woken = p.join().unwrap();
        if would_sleep {
            assert!(woken, "the owner sleeps and nobody wakes it");
        }
    });
}

/// A concurrent poster and a closing owner: a post is either drained or refused, never stranded.
#[test]
fn close_strands_nothing() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || a.post(GEN, &m(1), true).is_ok())
        };
        a.close(GEN);
        let mut q = Deque::new();
        q.drain(&a, GEN);
        let drained = !q.is_empty();
        let posted = p.join().unwrap();
        assert_eq!(drained, posted);
    });
}

/// The server freezes while a poster stops for good after its pop: the audit is clean exactly when
/// the poster got no node. A pop either lands before the freeze (that node is on neither stack, and
/// nothing marked it) or fails against the new generation.
#[test]
fn a_clean_audit_means_no_poster_holds_a_node() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || a.pop_free(GEN).is_ok())
        };
        let clean = a.freeze_audit(GEN, GEN + 1);
        let holds = p.join().unwrap();
        assert_eq!(clean, !holds);
    });
}

/// The same with a whole post racing the freeze: one that landed left its node on `top`, which the
/// audit counts; one that was cut off in the middle leaves it out, and the audit says so.
#[test]
fn a_post_racing_the_freeze_is_counted_or_quarantined() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || a.post(GEN, &m(1), false).is_ok())
        };
        let clean = a.freeze_audit(GEN, GEN + 1);
        if p.join().unwrap() {
            assert!(clean, "a landed post is on a stack");
        }
    });
}

/// The area changes hands while a stale poster runs. If the audit let it be reused, the stale poster
/// reaches nothing of the next owner: no message of its comes out, and loom's cells see no race
/// between its body write and the new poster's or the new owner's.
#[test]
fn reuse_after_a_clean_audit_keeps_a_stale_poster_out() {
    loom::model(|| {
        const NEXT: u16 = GEN + 2;
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || {
                let _ = a.post(GEN, &m(1), false);
            })
        };
        if a.freeze_audit(GEN, GEN + 1) {
            a.init(NEXT, 2, 0, 0);
            a.post(NEXT, &m(2), true).unwrap();
            let mut q = Deque::new();
            q.drain(&a, NEXT);
            assert_eq!(q.at(&a, 0).map(|v| v.wparam), Some(2));
            assert_eq!(q.len(), 1, "only the new generation's post");
            q.remove(&a, NEXT, 0);
        }
        p.join().unwrap();
    });
}

/// The owner arms, looks, finds nothing, disarms and arms again, around one post: whichever arm it
/// ends up sleeping on, the poster saw it, or it saw the post.
#[test]
fn re_arming_the_waiter_loses_no_wake() {
    loom::model(|| {
        let a = area();
        let p = {
            let a = a.clone();
            thread::spawn(move || a.post(GEN, &m(1), false).unwrap())
        };
        a.set_waiter(GEN, QS_POST);
        let mut seen = a.undrained(GEN);
        if !seen {
            a.clear_waiter(GEN);
            a.set_waiter(GEN, QS_POST);
            seen = a.undrained(GEN);
        }
        let woken = p.join().unwrap();
        assert!(
            seen || woken,
            "the owner sleeps on its second arm and nobody wakes it"
        );
    });
}

/// §5d A9, the reviewers' hang: T1 was reaped but still runs; T2 owns the area and goes to sleep. T1's
/// late calls must not cost T2 its wake.
#[test]
fn a_reaped_owner_cannot_lose_the_next_owners_wake() {
    loom::model(|| {
        const NEXT: u16 = GEN + 2;
        let a = area();
        a.init(NEXT, 2, 0, 0);
        let stale = {
            let a = a.clone();
            thread::spawn(move || {
                a.set_waiter(GEN, QS_POST);
                a.clear_waiter(GEN);
            })
        };
        let p = {
            let a = a.clone();
            thread::spawn(move || a.post(NEXT, &m(1), false).unwrap())
        };
        a.set_waiter(NEXT, QS_POST);
        let would_sleep = !a.undrained(NEXT);
        let woken = p.join().unwrap();
        stale.join().unwrap();
        if would_sleep {
            assert!(woken, "T1's write took T2's waiter");
        }
    });
}

/// The free stack's ABA, the tag's reason to be: A has read head X and its next Y; B takes X and Y and
/// gives X back. Without the tag A's CAS succeeds and makes Y, which B holds, the head.
#[test]
fn the_free_stack_has_no_aba() {
    loom::model(|| {
        let a = area();
        let other = {
            let a = a.clone();
            thread::spawn(move || a.pop_free(GEN).ok())
        };
        let x = a.pop_free(GEN).ok();
        let y = a.pop_free(GEN).ok();
        if let Some(x) = x {
            a.free_node(GEN, x);
        }
        let theirs = other.join().unwrap();
        // what the stack still offers must be free of what is held
        let mut held = [theirs, y];
        let mut left = 0;
        while let Ok(i) = a.pop_free(GEN) {
            assert!(!held.contains(&Some(i)), "node {i} handed out twice");
            left += 1;
            assert!(left <= 2, "a cycle on the free stack");
        }
        held.sort();
        assert!(
            held[0].is_none() || held[0] != held[1],
            "both hold one node"
        );
    });
}

/// The union-empty Dekker pair (`srv_posted`, `held`): both halves empty concurrently; after the
/// owner's next look absorbs `carry`/`CARRY_CLEAR`, no stale post changed bit remains.
#[test]
fn dekker_union_empty_leaves_no_stale_changed_bit() {
    loom::model(|| {
        let a = area();
        a.post(GEN, &m(1), true).unwrap();
        let mut q = Deque::new();
        q.drain(&a, GEN);
        a.set_srv_posted(1);

        let srv = {
            let a = a.clone();
            thread::spawn(move || {
                a.set_srv_posted(0);
                a.srv_settle(GEN, QS_POST);
            })
        };
        q.remove(&a, GEN, 0);
        q.settle_empty(&a, GEN);
        srv.join().unwrap();

        let carried = q.begin_carry(&a, GEN);
        q.drain(&a, GEN);
        q.finish_carry(&a, GEN, carried);
        assert_eq!(q.changed & QS_POST, 0, "stale changed bit survived");
    });
}

/// A local post racing the server's `CARRY_CLEAR` on an emptying union: if the post lands, the
/// owner's drain keeps its changed bit; if refused (`SrvPosted`), no stale bit remains.
#[test]
fn post_racing_carry_clear_keeps_new_posts_changed() {
    loom::model(|| {
        let a = area();
        a.set_srv_posted(1);
        let mut q = Deque::new();
        q.changed = QS_POST;

        let srv = {
            let a = a.clone();
            thread::spawn(move || {
                a.set_srv_posted(0);
                a.srv_settle(GEN, QS_POST);
            })
        };
        let poster = {
            let a = a.clone();
            thread::spawn(move || a.post(GEN, &m(1), true).is_ok())
        };
        let carried = q.begin_carry(&a, GEN);
        q.drain(&a, GEN);
        q.finish_carry(&a, GEN, carried);

        srv.join().unwrap();
        let posted = poster.join().unwrap();

        let carried = q.begin_carry(&a, GEN);
        q.drain(&a, GEN);
        q.finish_carry(&a, GEN, carried);
        if posted {
            assert_eq!(q.len(), 1);
            assert_eq!(q.changed & QS_POST, QS_POST, "CARRY_CLEAR wiped new post");
        } else {
            assert!(q.is_empty());
            assert_eq!(q.changed & QS_POST, 0, "stale changed bit survived");
        }
    });
}

/// The carry-wake Dekker pair (`carry`, `waiter`): if the owner goes to sleep without seeing the
/// server's carried bits, `srv_settle` must have seen its armed waiter and returned `true`.
#[test]
fn carry_wake_dekker_loses_no_wake() {
    loom::model(|| {
        let a = area();
        a.post(GEN, &m(1), true).unwrap();
        let mut q = Deque::new();
        q.drain(&a, GEN);
        q.changed = 0;
        a.set_srv_posted(1);

        let srv = {
            let a = a.clone();
            thread::spawn(move || {
                a.set_srv_posted(0);
                a.srv_settle(GEN, QS_POST)
            })
        };
        a.set_waiter(GEN, QS_POST);
        let carried = q.begin_carry(&a, GEN);
        q.finish_carry(&a, GEN, carried);
        let would_sleep = q.changed & QS_POST == 0;
        let woken = srv.join().unwrap();
        if would_sleep {
            assert!(
                woken,
                "the owner sleeps with carried bits and nobody wakes it"
            );
        }
    });
}

/// M1 detach gap: owner detaches a live local post (keeping `held = n`) while the server empties
/// and calls `srv_settle`; `srv_detach_changed` then reconciles `changed` and clears `held`.
/// `QS_POST` must survive in every interleaving.
#[test]
fn detach_gap_settle_preserves_post_changed_bits() {
    loom::model(|| {
        let a = area();
        a.post(GEN, &m(1), true).unwrap();
        let mut q = Deque::new();
        q.drain(&a, GEN);
        q.changed = 0;
        a.set_srv_posted(1);

        let srv = {
            let a = a.clone();
            thread::spawn(move || {
                a.set_srv_posted(0);
                a.srv_settle(GEN, QS_POST);
            })
        };
        a.close(GEN);
        let carried = q.begin_carry(&a, GEN);
        q.drain(&a, GEN);
        q.finish_carry(&a, GEN, carried);
        let mut out = [Msg::default(); 2];
        let n = q.detach_into(&a, GEN, &mut out);
        let mut bits = q.changed;
        q.changed = 0;
        super::area::fence(core::sync::atomic::Ordering::SeqCst);
        let late = a.take_carry(GEN);
        let late_bits = (late & QS_POST as u16) as u32;
        if late_bits != 0 && n > 0 {
            bits |= late_bits;
        }
        srv.join().unwrap();

        let final_changed = a.srv_detach_changed(GEN, bits, n as u32, false);
        assert_eq!(n, 1);
        assert_eq!(final_changed & QS_POST, QS_POST, "detach lost QS_POST");
        assert!(!a.local_posts(GEN));
    });
}
