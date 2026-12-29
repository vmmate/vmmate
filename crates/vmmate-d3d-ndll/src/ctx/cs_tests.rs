//! Off-thread queue tests: the immediate context's calls, queued (batch mode: replayed by
//! the next lock take; worker mode: by the device's worker), record the same stream as the inline
//! path, and every lock take sees the calls made before it.

use std::sync::atomic::Ordering;

use super::cs::{self, MODE_TEST, Mode, Plain};
use super::deferred_tests::{ARGS, OUT, Rig, bufs};
use crate::table::TABLE;

/// Runs f with the queue mode of devices this thread creates.
fn with_mode<R>(m: Mode, f: impl FnOnce() -> R) -> R {
    MODE_TEST.with(|c| c.set(Some(m)));
    let r = f();
    MODE_TEST.with(|c| c.set(None));
    r
}

fn queue_of(r: &Rig) -> Option<&'static cs::Queue> {
    cs::queue(TABLE.peek(r.handle(r.imm())).unwrap().domain)
}

/// A frame of state, an update and draws on the immediate context, captured.
fn frame_stream(m: Mode) -> (Vec<String>, Option<(u64, u64, u64)>) {
    with_mode(m, || {
        let r = Rig::new();
        let b = bufs(&r);
        let i = r.imm();
        r.capture();
        for k in 0..3u32 {
            r.words(ARGS, &[b.vb, 16, 4 * k]);
            r.call(i, "IASetVertexBuffers", &[0, 1, ARGS, ARGS + 4, ARGS + 8]);
            r.call(i, "IASetIndexBuffer", &[b.ib, 57, 0]);
            r.call(i, "IASetPrimitiveTopology", &[4]);
            r.words(ARGS + 0x20, &[b.cb]);
            r.call(i, "VSSetConstantBuffers", &[1, 1, ARGS + 0x20]);
            let cb: Vec<u32> = (0..64).map(|x| x * 3 + k).collect();
            r.words(ARGS + 0x100, &cb);
            r.call(i, "UpdateSubresource", &[b.cb, 0, 0, ARGS + 0x100, 0, 0]);
            r.call(i, "DrawIndexed", &[6, 0, 0]);
            r.call(i, "Draw", &[3, k]);
        }
        let s = r.stream();
        let q = queue_of(&r).map(|q| {
            let l = |a: &std::sync::atomic::AtomicU64| a.load(Ordering::Relaxed);
            (
                l(&q.stats.queued),
                l(&q.stats.worker_ops) + l(&q.stats.inline_ops),
                l(&q.stats.full),
            )
        });
        (s, q)
    })
}

#[test]
fn a_queued_frame_records_the_inline_stream() {
    let (off, q) = frame_stream(Mode::Off);
    assert!(q.is_none(), "no queue when off");
    assert!(off.iter().any(|l| l.contains("DrawIndexed")), "{off:?}");
    for m in [Mode::Batch, Mode::Worker] {
        let (got, q) = frame_stream(m);
        assert_eq!(got, off, "{m:?}");
        let (queued, ran, _) = q.expect("a queue");
        assert!(queued >= 21, "{m:?}: {queued} queued");
        assert_eq!(queued, ran, "{m:?}: everything queued ran once");
    }
}

#[test]
fn a_getter_sees_the_setters_queued_before_it() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let i = r.imm();
        r.call(i, "IASetPrimitiveTopology", &[5]);
        assert!(queue_of(&r).unwrap().pending(), "the setter is queued");
        r.call(i, "IAGetPrimitiveTopology", &[OUT]);
        assert_eq!(r.g.peek_u32(OUT), 5);
        assert!(!queue_of(&r).unwrap().pending());
    });
}

#[test]
fn a_release_to_zero_finds_the_hold_of_a_queued_bind() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let b = bufs(&r);
        r.words(ARGS, &[b.vb, 16, 0]);
        r.call(
            r.imm(),
            "IASetVertexBuffers",
            &[0, 1, ARGS, ARGS + 4, ARGS + 8],
        );
        assert!(queue_of(&r).unwrap().pending());
        assert_eq!(r.release(b.vb), 0);
        assert!(r.live(b.vb), "the queued bind holds it");
        r.call(r.imm(), "ClearState", &[]);
        r.flush();
        assert!(!r.live(b.vb), "unbound: gone");
    });
}

#[test]
fn a_rebound_object_in_one_batch_is_not_freed_while_bound() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let b = bufs(&r);
        let i = r.imm();
        r.words(ARGS, &[b.vb, 16, 0]);
        r.words(ARGS + 0x10, &[0, 0, 0]);
        r.call(i, "IASetVertexBuffers", &[0, 1, ARGS, ARGS + 4, ARGS + 8]);
        r.call(
            i,
            "IASetVertexBuffers",
            &[0, 1, ARGS + 0x10, ARGS + 0x14, ARGS + 0x18],
        );
        r.call(i, "IASetVertexBuffers", &[0, 1, ARGS, ARGS + 4, ARGS + 8]);
        let q = queue_of(&r).unwrap();
        assert!(q.pending());
        assert_eq!(q.stats.queued.load(Ordering::Relaxed), 3);
        assert_eq!(q.stats.inline_ops.load(Ordering::Relaxed), 0);
        assert_eq!(r.release(b.vb), 0);
        assert_eq!(q.stats.catch_ups.load(Ordering::Relaxed), 1);
        assert_eq!(q.stats.inline_ops.load(Ordering::Relaxed), 3);
        assert!(r.live(b.vb));
        r.call(i, "IAGetVertexBuffers", &[0, 1, OUT, OUT + 4, OUT + 8]);
        assert_eq!(r.g.peek_u32(OUT), b.vb);
        assert_eq!(r.release(b.vb), 0);
        assert!(r.live(b.vb));
        r.call(i, "ClearState", &[]);
        r.flush();
        assert!(!r.live(b.vb));
    });
}

/// The app's Release takes the public count to 0 and waits for the lock while the worker is between
/// B's unbind and the queued call that binds it again.
#[test]
fn an_object_whose_release_is_pending_outlives_a_stopped_batch() {
    with_mode(Mode::Batch, || {
        for rebind in [true, false] {
            let r = Rig::new();
            let device = r.count(r.dev.device_face);
            let b = r.buffer(256, 0x1);
            let i = r.imm();
            r.words(ARGS, &[b, 16, 0]);
            r.words(ARGS + 0x10, &[0, 0, 0]);
            let bind = |at: u32| {
                r.call(i, "IASetVertexBuffers", &[0, 1, at, at + 4, at + 8]);
            };
            bind(ARGS);
            bind(ARGS + 0x10);
            if rebind {
                bind(ARGS);
            }
            r.release_and(b, || {
                cs::replay_some(r.handle(i), 2);
                assert!(r.live(b), "the pending Release destroys it, not the batch");
            });
            assert_eq!(r.live(b), rebind);
            assert_eq!(r.count(r.dev.device_face), device);
            if rebind {
                r.call(i, "IAGetVertexBuffers", &[0, 1, OUT, OUT + 4, OUT + 8]);
                assert_eq!(r.g.peek_u32(OUT), b, "still bound");
                assert_eq!(r.release(b), 0);
                r.call(i, "ClearState", &[]);
                r.flush();
                assert!(!r.live(b));
                assert_eq!(r.count(r.dev.device_face), device);
            }
        }
    });
}

#[test]
fn a_full_queue_runs_the_call_inline_in_order() {
    let run = |m: Mode| {
        with_mode(m, || {
            let r = Rig::new();
            let i = r.imm();
            r.capture();
            for k in 0..20_000u32 {
                r.call(i, "IASetPrimitiveTopology", &[1 + k % 5]);
                if k % 997 == 0 {
                    r.call(i, "Draw", &[3, k]);
                }
            }
            let full = queue_of(&r).map_or(0, |q| q.stats.full.load(Ordering::Relaxed));
            (r.stream(), full)
        })
    };
    let (off, _) = run(Mode::Off);
    let (batch, full) = run(Mode::Batch);
    assert!(full > 0, "the queue filled");
    assert_eq!(batch, off);
}

#[test]
fn a_deferred_contexts_calls_never_queue() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let d = r.deferred();
        r.call(d, "IASetPrimitiveTopology", &[5]);
        r.call(d, "Draw", &[3, 0]);
        assert!(queue_of(&r).is_none_or(|q| !q.pending()));
    });
}

#[test]
fn a_second_producer_is_refused_while_the_first_records() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let q = cs::queue(TABLE.peek(r.handle(r.imm())).unwrap().domain).unwrap();
        let mut p = q.producer(0).expect("free");
        assert!(q.producer(0).is_none(), "busy");
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = ran.clone();
        let op = Plain(
            move |_: &mut super::imm::Imm, _: &mut super::world::World<'_>| {
                seen.store(true, Ordering::SeqCst);
            },
        );
        assert!(matches!(p.push(0, |_| Ok::<(), ()>(()), op), Ok(Ok(()))));
        drop(p);
        assert!(q.producer(0).is_some(), "free again");
        r.flush();
        assert!(ran.load(Ordering::SeqCst), "replayed by the lock take");
    });
}

#[test]
fn a_failed_fill_publishes_nothing_and_drops_the_op() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let q = queue_of(&r).unwrap();
        let live = std::sync::Arc::new(());
        let held = live.clone();
        let op = Plain(
            move |_: &mut super::imm::Imm, _: &mut super::world::World<'_>| {
                let _ = &held;
            },
        );
        let mut p = q.producer(0).unwrap();
        assert_eq!(p.push(64, |_| Err::<(), u32>(7), op).err(), Some(7));
        drop(p);
        assert!(!q.pending());
        assert_eq!(std::sync::Arc::strong_count(&live), 1, "the op was dropped");
    });
}

#[test]
fn a_replayed_op_runs_with_its_recording_threads_teb() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let q = queue_of(&r).unwrap();
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let s = seen.clone();
        let op = Plain(
            move |_: &mut super::imm::Imm, w: &mut super::world::World<'_>| {
                s.store(w.teb32, Ordering::SeqCst);
            },
        );
        let mut p = q.producer(0x7ffd_e000).unwrap();
        assert!(matches!(p.push(0, |_| Ok::<(), ()>(()), op), Ok(Ok(()))));
        drop(p);
        r.flush();
        assert_eq!(seen.load(Ordering::SeqCst), 0x7ffd_e000);
    });
}

#[test]
fn wake1_unparks_a_parked_worker_once() {
    with_mode(Mode::Batch, || {
        let r = Rig::new();
        let q = cs::queue(TABLE.peek(r.handle(r.imm())).unwrap().domain).unwrap();
        assert_eq!(
            q.wakes_while_parked(false, 8),
            (8, true),
            "every push unparks"
        );
        assert_eq!(
            q.wakes_while_parked(true, 8),
            (1, false),
            "the first push clears the flag"
        );
        std::thread::park_timeout(std::time::Duration::ZERO);
    });
}

#[test]
fn wake1_bounds_the_unparks_of_one_arm_window() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            cs::ARM_DELAY_US.store(0, Ordering::SeqCst);
            cs::ARM_DELAY_Q.store(0, Ordering::SeqCst);
            cs::WAKE1_TEST.store(true, Ordering::SeqCst);
        }
    }
    let _reset = Reset;
    with_mode(Mode::Worker, || {
        let r = Rig::new();
        let i = r.imm();
        let q = queue_of(&r).unwrap();
        cs::ARM_DELAY_Q.store(std::ptr::from_ref(q) as usize, Ordering::SeqCst);
        cs::ARM_DELAY_US.store(20_000, Ordering::SeqCst);
        for once in [false, true] {
            cs::WAKE1_TEST.store(once, Ordering::SeqCst);
            let a0 = q.stats.armed.load(Ordering::SeqCst);
            let t0 = std::time::Instant::now();
            while q.stats.armed.load(Ordering::Acquire) == a0 {
                assert!(
                    t0.elapsed() < std::time::Duration::from_secs(2),
                    "worker did not arm (once={once})"
                );
                std::thread::yield_now();
            }
            let w0 = q.stats.wakes.load(Ordering::Relaxed);
            let o0 = q.stats.worker_ops.load(Ordering::Relaxed);
            for k in 0..8u32 {
                r.call(i, "IASetPrimitiveTopology", &[1 + k % 5]);
            }
            let wakes = q.stats.wakes.load(Ordering::Relaxed) - w0;
            assert_eq!(wakes, if once { 1 } else { 8 }, "once={once}");
            let t1 = std::time::Instant::now();
            while q.stats.worker_ops.load(Ordering::Relaxed) - o0 < 8 {
                assert!(
                    t1.elapsed() < std::time::Duration::from_secs(2),
                    "worker did not replay 8 ops (once={once})"
                );
                std::thread::yield_now();
            }
        }
    });
}

#[test]
fn wake1_is_on_unless_zero() {
    assert!(cs::wake1_from(None));
    assert!(cs::wake1_from(Some("1")));
    assert!(!cs::wake1_from(Some("0")));
    assert!(cs::wake1_from(Some("")));
}

#[test]
fn spin_is_short_unless_zero() {
    assert_eq!(cs::spin_from(None), cs::Spin::Short);
    assert_eq!(cs::spin_from(Some("1")), cs::Spin::Short);
    assert_eq!(cs::spin_from(Some("short")), cs::Spin::Short);
    assert_eq!(cs::spin_from(Some("")), cs::Spin::Short);
    assert_eq!(cs::spin_from(Some("0")), cs::Spin::Old);
}

/// Record-cost bench (ignored; `cargo test -p vmmate-d3d-ndll --release -- --ignored
/// --nocapture record_cost`, CS2_BENCH_SECS per mode, default 2): ns per provider entry for a
/// frame-like mix of setters and draws on the immediate context, inline (OFFTHREAD=0) and queued
/// (worker), with the caller's FPCR at the default and at FZ (what an i386 guest under xtajit may
/// carry), so a sample of the run can split the record path's cost.
#[test]
#[ignore = "bench"]
#[cfg(target_arch = "aarch64")]
fn record_cost() {
    use super::deferred_tests::ctx_method;
    let secs: u64 = std::env::var("CS2_BENCH_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2);
    let ids = [
        "IASetVertexBuffers",
        "IASetIndexBuffer",
        "IASetPrimitiveTopology",
        "VSSetConstantBuffers",
        "PSSetConstantBuffers",
        "DrawIndexed",
        "Draw",
    ]
    .map(|n| (n, ctx_method(n)));
    for fz in [false, true] {
        for m in [Mode::Off, Mode::Worker] {
            with_mode(m, || {
                let r = Rig::new();
                let b = bufs(&r);
                let i = r.imm();
                r.words(ARGS, &[b.vb, 16, 0]);
                r.words(ARGS + 0x20, &[b.cb]);
                let args = |n: &str| -> Vec<u32> {
                    match n {
                        "IASetVertexBuffers" => vec![0, 1, ARGS, ARGS + 4, ARGS + 8],
                        "IASetIndexBuffer" => vec![b.ib, 57, 0],
                        "IASetPrimitiveTopology" => vec![4],
                        "VSSetConstantBuffers" | "PSSetConstantBuffers" => vec![1, 1, ARGS + 0x20],
                        "DrawIndexed" => vec![6, 0, 0],
                        _ => vec![3, 0],
                    }
                };
                let mut per = vec![(std::time::Duration::ZERO, 0u64); ids.len()];
                let saved = crate::fpcr::read();
                if fz {
                    crate::fpcr::write(saved | 1 << 24);
                }
                let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
                while std::time::Instant::now() < end {
                    for _ in 0..256 {
                        for (k, (n, id)) in ids.iter().enumerate() {
                            per[k].0 += r.timed_call(i, *id, &args(n));
                            per[k].1 += 1;
                        }
                    }
                }
                crate::fpcr::write(saved);
                r.flush();
                let all: f64 = per.iter().map(|p| p.0.as_nanos() as f64).sum::<f64>()
                    / per.iter().map(|p| p.1 as f64).sum::<f64>();
                let each: Vec<String> = ids
                    .iter()
                    .zip(&per)
                    .map(|((n, _), (t, c))| format!("{n}={:.0}", t.as_nanos() as f64 / *c as f64))
                    .collect();
                println!(
                    "RECORD_COST mode={m:?} fpcr_fz={fz} ns_per_call={all:.0} {}",
                    each.join(" ")
                );
            });
        }
    }
}

#[test]
fn the_spin_timer_counts_real_time() {
    let a = cs::timer::now();
    std::thread::sleep(std::time::Duration::from_millis(2));
    let ticks = cs::timer::now() - a;
    assert!(
        ticks >= 1_900 * cs::timer::per_us(),
        "{ticks} ticks in 2 ms"
    );
}

#[test]
fn a_killed_device_stops_its_parked_worker_promptly() {
    let _park = crate::table::PARK_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    assert!(crate::table::cs_park());
    with_mode(Mode::Worker, || {
        let r = Rig::new();
        let q = queue_of(&r).unwrap();
        let wait = std::time::Instant::now();
        while q.stats.parks.load(Ordering::Acquire) == 0 {
            assert!(
                wait.elapsed() < std::time::Duration::from_secs(2),
                "worker did not park"
            );
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(q.stats.exits.load(Ordering::Acquire), 0);
        let killed = std::time::Instant::now();
        assert_eq!(r.release(r.imm()), 0);
        assert_eq!(r.release(r.dev.device_face), 0);
        assert!(TABLE.peek(r.dev.device).is_none());
        while q.stats.exits.load(Ordering::Acquire) == 0 {
            assert!(
                killed.elapsed() < std::time::Duration::from_millis(200),
                "parked worker did not exit within 200 ms"
            );
            std::thread::yield_now();
        }
    });
}

#[test]
fn the_zero_kill_switches_keep_the_worker_correct() {
    let _park = crate::table::PARK_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            crate::table::PARK_TEST.store(true, Ordering::SeqCst);
            cs::SPIN_OLD_TEST.store(false, Ordering::SeqCst);
        }
    }
    let _reset = Reset;
    crate::table::PARK_TEST.store(false, Ordering::SeqCst);
    cs::SPIN_OLD_TEST.store(true, Ordering::SeqCst);
    with_mode(Mode::Worker, || {
        let r = Rig::new();
        let i = r.imm();
        let q = queue_of(&r).unwrap();
        assert!(!crate::table::cs_park());
        let o0 = q.stats.worker_ops.load(Ordering::Relaxed);
        for k in 0..16u32 {
            r.call(i, "IASetPrimitiveTopology", &[1 + k % 5]);
        }
        let t0 = std::time::Instant::now();
        while q.stats.worker_ops.load(Ordering::Relaxed) - o0 < 16 {
            assert!(
                t0.elapsed() < std::time::Duration::from_secs(2),
                "worker did not replay 16 ops"
            );
            std::thread::yield_now();
        }
        let p0 = q.stats.parks.load(Ordering::Acquire);
        let t1 = std::time::Instant::now();
        while q.stats.parks.load(Ordering::Acquire) == p0 {
            assert!(
                t1.elapsed() < std::time::Duration::from_secs(2),
                "worker did not park"
            );
            std::thread::yield_now();
        }
        assert_eq!(q.stats.exits.load(Ordering::Acquire), 0);
        let killed = std::time::Instant::now();
        assert_eq!(r.release(i), 0);
        assert_eq!(r.release(r.dev.device_face), 0);
        assert!(TABLE.peek(r.dev.device).is_none());
        while q.stats.exits.load(Ordering::Acquire) == 0 {
            assert!(
                killed.elapsed() < std::time::Duration::from_millis(200),
                "parked worker did not exit within 200 ms"
            );
            std::thread::yield_now();
        }
    });
}
