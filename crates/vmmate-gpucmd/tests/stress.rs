//! Two threads (producer / consumer) over one ring: millions of records, order and
//! contents checked; plus fuzzing the consumer with random / mutated ring contents.
mod common;

use common::{Rng, seeded};
use std::time::Instant;
use vmmate_gpucmd::ring::HEADER_SIZE;
use vmmate_gpucmd::{Consumer, Error, OwnedRing, Producer, PushError};

const RECORDS: u64 = 2_000_000;

fn payload_bytes() -> Vec<u8> {
    (0..256u32).map(|i| (i * 31 + 7) as u8).collect()
}

#[test]
fn two_thread_stress() {
    let mut ring = OwnedRing::new(1 << 16).unwrap();
    let (base, len) = (ring.as_mut_ptr() as usize, ring.len());
    let t0 = Instant::now();
    std::thread::scope(|s| {
        s.spawn(move || {
            // SAFETY: `ring` outlives the scope; this is the only producer.
            let mut p = unsafe { Producer::attach(base as *mut u8, len).unwrap() };
            let bytes = payload_bytes();
            let mut full = 0u64;
            for i in 0..RECORDS {
                let cmd = seeded(i.wrapping_mul(0x9E37_79B9_7F4A_7C15), &bytes);
                loop {
                    match p.try_push(&cmd) {
                        Ok(()) => break,
                        Err(PushError::Full) => {
                            full += 1;
                            p.commit();
                            std::thread::yield_now();
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                }
                if i % 64 == 63 {
                    p.commit();
                }
            }
            p.commit();
            println!("producer: {full} full-ring waits");
        });
        s.spawn(move || {
            // SAFETY: as above; the only consumer.
            let mut c = unsafe { Consumer::attach(base as *mut u8, len).unwrap() };
            let bytes = payload_bytes();
            let mut i = 0u64;
            while i < RECORDS {
                match c.next_cmd() {
                    Some(Ok(cmd)) => {
                        let want = seeded(i.wrapping_mul(0x9E37_79B9_7F4A_7C15), &bytes);
                        assert_eq!(cmd, want, "record {i}");
                        i += 1;
                    }
                    Some(Err(e)) => panic!("record {i}: {e:?}"),
                    None => std::hint::spin_loop(),
                }
            }
            assert!(c.next_cmd().is_none(), "extra records");
        });
    });
    let dt = t0.elapsed();
    println!(
        "two_thread_stress: {RECORDS} records in {dt:?} ({:.1} ns/record)",
        dt.as_nanos() as f64 / RECORDS as f64
    );
}

/// Random ring contents and cursors, and valid streams with random byte flips: the
/// consumer must never panic, must stop at a ring error, and must terminate.
#[test]
fn fuzz_consumer() {
    const CAP: usize = 4096;
    let mut rng = Rng(0xDEAD_BEEF_1234_5678);
    let bytes = payload_bytes();
    let (mut ok, mut decode_err, mut ring_err) = (0u64, 0u64, 0u64);
    for round in 0..3000 {
        let mut ring = OwnedRing::new(CAP).unwrap();
        // SAFETY: `ring` outlives both ends (dropped at the end of the iteration).
        let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // SAFETY: as above; this is the ring's only consumer.
        let mut c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
        // Move the cursors somewhere so streams start at varied offsets.
        for i in 0..rng.below(200) {
            p.try_push(&seeded(i, &bytes)).unwrap();
            p.commit();
            while c.next_cmd().is_some() {}
        }
        let base = ring.as_mut_ptr();
        if round % 3 == 0 {
            // Pure garbage data + a random (sometimes impossible) write cursor.
            let mut garbage = vec![0u8; CAP];
            rng.fill(&mut garbage);
            let w = match rng.below(4) {
                0 => rng.next(),
                _ => rng.below(CAP as u64) & !7,
            };
            // SAFETY: data area and the write-cursor slot lie inside `ring`.
            unsafe {
                std::ptr::copy_nonoverlapping(garbage.as_ptr(), base.add(HEADER_SIZE), CAP);
                let r = (base.add(256) as *const u64).read();
                (base.add(128) as *mut u64).write(r.wrapping_add(w));
            }
        } else {
            // A valid batch, then random byte flips anywhere in the data area.
            for i in 0..rng.below(100) {
                if p.try_push(&seeded(rng.next() ^ i, &bytes)).is_err() {
                    break;
                }
            }
            p.commit();
            for _ in 0..=rng.below(6) {
                let at = HEADER_SIZE + rng.below(CAP as u64) as usize;
                // SAFETY: inside the data area.
                unsafe { base.add(at).write(rng.next() as u8) };
            }
        }
        let mut steps = 0;
        while let Some(r) = c.next_cmd() {
            steps += 1;
            assert!(steps <= CAP / 8 + 1, "consumer did not terminate");
            match r {
                Ok(_) => ok += 1,
                Err(Error::Decode(_)) => decode_err += 1,
                Err(Error::Ring(_)) => {
                    ring_err += 1;
                    assert!(
                        matches!(c.next_cmd(), Some(Err(Error::Ring(_)))),
                        "poison must stick"
                    );
                    break;
                }
            }
        }
    }
    println!("fuzz_consumer: {ok} ok, {decode_err} decode errors, {ring_err} ring errors");
    assert!(ok > 0 && decode_err > 0 && ring_err > 0);
}
