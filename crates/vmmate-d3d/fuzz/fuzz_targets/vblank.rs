#![no_main]
//! VS1: arbitrary vblank snapshots (the ring cell is written by another process) against the
//! phase lock and a pacer on its clock. See ../Cargo.toml.

// vmmate-d3d is a cdylib only: its platform-independent pacer module is compiled in here.
#[allow(dead_code)]
#[path = "../../src/vblank.rs"]
mod vblank;

use libfuzzer_sys::fuzz_target;
use vblank::{FramePacer, Pace, PhaseLock, VBlankClock};
use vmmate_gpucmd::vsync::VBlank;

fn u64_at(d: &[u8], i: usize) -> u64 {
    let mut b = [0u8; 8];
    for (k, x) in b.iter_mut().enumerate() {
        *x = d.get(i + k).copied().unwrap_or(0);
    }
    u64::from_le_bytes(b)
}

fuzz_target!(|data: &[u8]| {
    let hz = 24 + u32::from(data.first().copied().unwrap_or(0)) % 217;
    let mut lock = PhaseLock::new(VBlankClock::new(hz));
    let mut pacer = FramePacer::new(lock.clock(), 3);
    let mut now = u64_at(data, 1) >> 8;
    let mut last_count = lock.clock().count_at(now);
    let mut i = 9;
    while i + 17 <= data.len() {
        let op = data[i];
        let a = u64_at(data, i + 1);
        let b = u64_at(data, i + 9);
        i += 17;
        now = now.saturating_add(a % 50_000_000);
        match op % 6 {
            0 | 1 => {
                // a snapshot: a plausible one near now half of the time, raw bytes otherwise
                let v = if op & 0x80 == 0 {
                    VBlank {
                        period_fp: (2_000_000u64 + b % 48_000_000) << 16,
                        last_ns: now.saturating_sub(b % 200_000_000),
                        max_hz: (b >> 40) as u32,
                    }
                } else {
                    VBlank {
                        period_fp: a,
                        last_ns: b,
                        max_hz: op.into(),
                    }
                };
                let _ = lock.observe(v, now);
                pacer.set_clock(lock.clock());
            }
            2 => match pacer.present(now, u32::from(op >> 4) % 5, op & 8 != 0) {
                Pace::WaitUntil(t) => assert!(t > now, "a wait into the past"),
                Pace::Queued { .. } => {}
            },
            3 => {
                let s = pacer.stats(now);
                assert!(s.sync_time <= now || s.sync_time == 0 || lock.clock().count_at(now) == 0);
            }
            4 => {
                let r = pacer.room_at(now);
                assert!(r >= now);
            }
            _ => pacer.set_max_latency((b % 20) as u32),
        }
        let c = lock.clock();
        let k = c.count_at(now);
        assert!(k >= last_count, "count went back: {last_count} -> {k} at {now}");
        last_count = k;
        let t = c.time_of(k);
        // count 0 saturates: before the grid's first vblank (an anchor numbered from a small
        // count) vblank 0 may still be ahead
        assert!(t <= now || k == 0, "vblank {k} at {t} after now {now}");
        if t > 0 && t < u64::MAX / 2 {
            assert_eq!(c.count_at(t), k, "time_of/count_at disagree at {t}");
        }
        assert!(c.next_after(now) > now || c.next_after(now) == u64::MAX);
    }
});
