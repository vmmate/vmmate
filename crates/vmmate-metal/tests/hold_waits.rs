//! Commits held on the CPU (src/hold.rs) on the GPU.
//! Gate line: cargo test -p vmmate-metal -p vmmate-d3d9 -- --test-threads=1 (run alone:
//! scripts/with-lock.sh gpu-tests cargo test -p vmmate-metal --test hold_waits -- --test-threads=1).
#![cfg(target_os = "macos")]

use std::time::{Duration, Instant};
use vmmate_metal::*;

const LEN: usize = 4096;

fn device() -> Device {
    static ENV: std::sync::Once = std::sync::Once::new();
    // SAFETY: set before the first queue and device of this test binary, with one test thread.
    ENV.call_once(|| unsafe {
        std::env::set_var("MTL_DEBUG_LAYER", "1");
    });
    Device::system_default().expect("Metal device")
}

fn first(b: &Buffer) -> u8 {
    let mut out = [0u8; 1];
    b.read(0, &mut out).expect("read");
    out[0]
}

#[test]
fn a_wait_cuts_the_buffer_and_nothing_overtakes_it() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    let event = || dev.new_shared_event().expect("event");
    let (reached, gate, later) = (event(), event(), event());
    let a = dev.new_buffer(LEN).expect("a");
    let b = dev.new_buffer(LEN).expect("b");

    let mut cb = queue.command_buffer();
    let early = cb.tracker();
    cb.blit().fill_buffer(&a, 0, LEN, 1).expect("fill");
    cb.encode_signal(&reached, 1);
    assert!(cb.encode_wait_timeout(&gate, 1, 5));
    cb.blit().copy_buffer(&a, 0, &b, 0, LEN).expect("copy");
    cb.commit();
    let mut next = queue.command_buffer();
    next.blit().fill_buffer(&a, 0, LEN, 2).expect("fill");
    next.encode_signal(&later, 1);
    next.commit();

    assert!(
        reached.wait(1, Duration::from_secs(2)),
        "what comes before the wait runs"
    );
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(later.signaled_value(), 0, "the later commit waits its turn");
    assert!(cb.poll().is_none() && early.poll().is_none());
    assert!(!queue.settle(Duration::from_millis(1)));

    gate.signal(1);
    assert_eq!(next.wait(), Ok(()));
    assert_eq!(cb.wait(), Ok(()));
    assert_eq!(early.poll(), Some(Ok(())));
    assert!(queue.settle(Duration::from_secs(1)));
    assert_eq!((first(&b), first(&a)), (1, 2));
}

#[test]
fn a_queue_waits_for_another_queues_work() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (q1, q2) = (dev.new_queue().expect("q1"), dev.new_queue().expect("q2"));
    let done = dev.new_shared_event().expect("event");
    let a = dev.new_buffer(LEN).expect("a");
    let b = dev.new_buffer(LEN).expect("b");
    for i in 1..=100u8 {
        // the waiting buffer is committed first
        let mut copy = q2.command_buffer();
        copy.encode_wait(&done, u64::from(i));
        copy.blit().copy_buffer(&a, 0, &b, 0, LEN).expect("copy");
        copy.commit();
        let mut fill = q1.command_buffer();
        fill.blit().fill_buffer(&a, 0, LEN, i).expect("fill");
        fill.encode_signal(&done, u64::from(i));
        fill.commit();
        assert_eq!(copy.wait(), Ok(()));
        assert_eq!(first(&b), i);
    }
}

/// The signal lands anywhere around the check, the registration and the notification.
#[test]
fn a_signal_at_any_moment_releases_the_commit() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    let gate = dev.new_shared_event().expect("event");
    let late = hold::late();
    for i in 1..=300u64 {
        let g = gate.retained();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_micros(i % 100));
            g.signal(i);
        });
        let mut cb = queue.command_buffer();
        assert!(cb.encode_wait_timeout(&gate, i, 5));
        cb.commit();
        let start = Instant::now();
        assert_eq!(cb.wait(), Ok(()), "{i}");
        assert!(start.elapsed() < Duration::from_secs(2), "{i}");
        t.join().expect("signaller");
    }
    assert_eq!(hold::late(), late);
}

#[test]
fn a_wait_nobody_ends_is_reported_and_the_queue_goes_on() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    let (gate, done) = (
        dev.new_shared_event().expect("gate"),
        dev.new_shared_event().expect("done"),
    );
    let late = hold::late();
    let start = Instant::now();
    let mut cb = queue.command_buffer();
    assert!(cb.encode_wait_timeout(&gate, 1, 1));
    cb.encode_signal(&done, 1);
    cb.commit();
    let mut next = queue.command_buffer();
    next.encode_signal(&done, 2);
    next.commit();
    assert_eq!(next.wait(), Ok(()));
    assert!(cb.wait().is_err(), "never a normal finish");
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(done.signaled_value(), 2, "its own signals happen");
    assert_eq!(hold::late(), late + 1);
}

#[test]
fn a_signal_after_a_cut_waits_for_the_first_part() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    let gate = dev.new_shared_event().expect("gate");
    let done = dev.new_shared_event().expect("done");
    const BIG: usize = 16 << 20;
    let buf = dev.new_buffer(BIG).expect("big buffer");

    let mut cb = queue.command_buffer();
    for v in 1..=64u8 {
        cb.blit().fill_buffer(&buf, 0, BIG, v).expect("fill");
    }
    assert!(cb.encode_wait_timeout(&gate, 1, 5));
    cb.encode_signal(&done, 1);
    cb.commit();
    gate.signal(1);

    assert!(done.wait(1, Duration::from_secs(10)), "signal arrived");
    let mut head = [0u8; 1];
    let mut tail = [0u8; 1];
    buf.read(0, &mut head).expect("head");
    buf.read(BIG - 1, &mut tail).expect("tail");
    assert_eq!((head[0], tail[0]), (64, 64), "first part completed first");
    assert_eq!(cb.wait(), Ok(()));
}

#[test]
fn a_later_buffers_signal_never_overtakes_an_earlier_held_one() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    let gate = dev.new_shared_event().expect("gate");
    let first_done = dev.new_shared_event().expect("first_done");
    let second_done = dev.new_shared_event().expect("second_done");
    const BIG: usize = 8 << 20;
    let buf = dev.new_buffer(BIG).expect("buffer");

    for i in 1..=10u64 {
        let mut cb1 = queue.command_buffer();
        assert!(cb1.encode_wait_timeout(&gate, i, 5));
        for v in 1..=8u8 {
            cb1.blit().fill_buffer(&buf, 0, BIG, v).expect("fill");
        }
        cb1.encode_signal(&first_done, i);
        cb1.commit();

        let mut cb2 = queue.command_buffer();
        cb2.encode_signal(&second_done, i);
        cb2.commit();

        if i == 1 {
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(first_done.signaled_value(), 0);
            assert_eq!(second_done.signaled_value(), 0);
        }

        gate.signal(i);
        assert!(
            second_done.wait(i, Duration::from_secs(10)),
            "second signal {i}"
        );
        assert!(
            first_done.signaled_value() >= i,
            "second signal {i} overtook first ({})",
            first_done.signaled_value()
        );
        assert_eq!(cb1.wait(), Ok(()));
        assert_eq!(cb2.wait(), Ok(()));
    }
}

#[test]
fn finish_serial_advances_in_order_across_two_queues() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (q1, q2) = (dev.new_queue().expect("q1"), dev.new_queue().expect("q2"));
    let ev = dev.new_shared_event().expect("event");
    let gate = dev.new_shared_event().expect("gate");
    let serials = hold::SerialEvent::new(&ev);

    let mut cb1 = q1.command_buffer();
    assert!(cb1.encode_wait_timeout(&gate, 1, 5));
    cb1.finish_serial(&serials, 1);
    cb1.commit();

    let mut cb2 = q2.command_buffer();
    cb2.finish_serial(&serials, 2);
    cb2.commit();

    assert_eq!(cb2.wait(), Ok(()));
    assert_eq!(ev.signaled_value(), 0, "serial 2 waits for serial 1");

    gate.signal(1);
    assert!(ev.wait(2, Duration::from_secs(5)), "reaches 2 after 1");
    assert_eq!(cb1.wait(), Ok(()));
    assert_eq!(ev.signaled_value(), 2);
}

/// Buffer 1 writes A slowly. Buffer 2 also writes A, but its wait ends without the event: it never
/// runs. Buffer 3 reads A, and knows of buffer 2 only. It must still see buffer 1's whole write.
#[test]
fn work_after_a_dropped_buffer_waits_for_what_the_dropped_one_waited_for() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let queue = dev.new_queue().expect("queue");
    assert!(queue.enable_untracked());
    let gate = dev.new_shared_event().expect("gate");
    const BIG: usize = 16 << 20;
    let a = (dev.new_buffer_ordered(BIG, untracked::Hazards::Ordered)).expect("a");
    let out = dev.new_buffer(BIG).expect("out");

    let mut slow = queue.command_buffer();
    for v in 1..=64u8 {
        slow.blit().fill_buffer(&a, 0, BIG, v).expect("fill");
    }
    slow.commit();
    let mut dropped = queue.command_buffer();
    assert!(dropped.encode_wait_timeout(&gate, 1, 0));
    dropped.blit().fill_buffer(&a, 0, BIG, 99).expect("fill");
    dropped.commit();
    let mut read = queue.command_buffer();
    read.blit().copy_buffer(&a, 0, &out, 0, BIG).expect("copy");
    read.commit();

    assert_eq!(read.wait(), Ok(()));
    assert!(dropped.wait().is_err());
    assert!(dropped.failed().expect("a held queue").get());
    assert_eq!(slow.wait(), Ok(()));
    let (mut head, mut tail) = ([0u8; 1], [0u8; 1]);
    out.read(0, &mut head).expect("head");
    out.read(BIG - 1, &mut tail).expect("tail");
    assert_eq!((head[0], tail[0]), (64, 64));
}

#[test]
fn a_wait_for_a_long_job_on_another_queue_is_not_dropped() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (q1, q2) = (dev.new_queue().expect("q1"), dev.new_queue().expect("q2"));
    let done = dev.new_shared_event().expect("done");
    const BIG: usize = 256 << 20;
    let a = dev.new_buffer(BIG).expect("a");
    let b = dev.new_buffer(LEN).expect("b");

    let mut probe = q1.command_buffer();
    for v in 1..=8u8 {
        probe.blit().fill_buffer(&a, 0, BIG, v).expect("probe fill");
    }
    probe.commit();
    assert_eq!(probe.wait(), Ok(()));
    let sample = probe.gpu_seconds();
    assert!(sample > 0.001, "probe time {sample} s");
    let fills = (((2.5 / sample) * 8.0).round() as usize).clamp(1, 20_000);

    let late = hold::late();
    let mut long = q1.command_buffer();
    for i in 1..fills {
        long.blit()
            .fill_buffer(&a, 0, BIG, (i % 6) as u8 + 1)
            .expect("fill");
    }
    long.blit().fill_buffer(&a, 0, BIG, 7).expect("fill");
    long.encode_signal(&done, 1);
    long.commit();

    let mut copy = q2.command_buffer();
    assert!(copy.encode_wait_timeout(&done, 1, 1));
    copy.blit().copy_buffer(&a, 0, &b, 0, LEN).expect("copy");
    copy.commit();

    assert_eq!(copy.wait(), Ok(()));
    assert_eq!(long.wait(), Ok(()));
    assert_eq!(first(&b), 7);
    assert_eq!(hold::late(), late);
    let secs = long.gpu_seconds();
    assert!(
        secs > 1.6,
        "long buffer ran for only {secs:.3} s (probe {sample:.3} s, {fills} fills)"
    );
}
