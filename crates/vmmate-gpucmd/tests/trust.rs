//! G13 in-process trust mode (`Consumer::set_trusted`, `VMMATE_GPU_TRUST_INPROC` in the executor):
//! one wire format, two consumers. Both decode the same commands from the same ring bytes
//! (every 1.0 and 1.1 command, records spanning the end, inline and heap data); copy-out mode
//! still copies every payload; trust mode decodes contiguous records in place and never
//! publishes the read cursor past the record it hands out, so the producer cannot overwrite it.
mod common;

use common::{Rng, all_any, seeded};
use vmmate_gpucmd::ring::max_record;
use vmmate_gpucmd::{Any, Cmd, Consumer, Data, OwnedRing, Producer, PushError, encode_record};

/// The read cursor's offset in the ring header (ring.rs layout table).
const OFF_READ: usize = 256;

fn read_cursor(base: *const u8) -> u64 {
    // SAFETY: the ring outlives every call; the cursor word is 8-aligned inside the header.
    unsafe { (base.add(OFF_READ) as *const u64).read_volatile() }
}

fn stride<C: vmmate_gpucmd::Command>(cmd: &C) -> u64 {
    encode_record(cmd).len().div_ceil(8) as u64 * 8
}

/// The bytes a command's data names, resolved against `heap`.
fn data_of<'a>(cmd: &Any<'a>) -> Option<Data<'a>> {
    match *cmd {
        Any::Core(Cmd::CreateBuffer { init, .. }) => Some(init),
        Any::Core(Cmd::UpdateSubresource { data, .. }) => Some(data),
        _ => None,
    }
}

fn inside(p: *const u8, base: *const u8, len: usize) -> bool {
    (base as usize..base as usize + len).contains(&(p as usize))
}

#[test]
fn both_modes_decode_the_same_commands_from_the_same_bytes() {
    const CAP: usize = 1 << 14;
    let mut heap = vec![0u8; 1 << 16];
    Rng(11).fill(&mut heap);
    let mut blob = vec![0u8; 700];
    Rng(12).fill(&mut blob);
    let mut cmds: Vec<Any<'_>> = all_any();
    for n in (0..700).step_by(13) {
        cmds.push(Any::Core(Cmd::CreateBuffer {
            id: n as u32,
            desc: Default::default(),
            init: Data::Inline(&blob[..n]),
        }));
        cmds.push(Any::Core(Cmd::CreateBuffer {
            id: n as u32,
            desc: Default::default(),
            init: Data::Heap {
                offset: (n as u64 * 97) % 60_000,
                len: n as u64 * 7,
            },
        }));
    }
    for c in &cmds {
        assert!(
            encode_record(c).len() <= max_record(CAP),
            "{c:?} too large for the test ring"
        );
    }
    let mut a_ring = OwnedRing::new(CAP).unwrap();
    let (a_base, len) = (a_ring.as_mut_ptr(), a_ring.len());
    let mut b_ring = OwnedRing::new(CAP).unwrap();
    let b_base = b_ring.as_mut_ptr();
    // SAFETY: both rings outlive the ends; one producer and one consumer per ring.
    let (mut p, mut a) = unsafe {
        (
            Producer::attach(a_base, len).unwrap(),
            Consumer::attach(a_base, len).unwrap(),
        )
    };
    let (mut compared, mut in_place, mut heap_checked, mut batches) = (0usize, 0usize, 0usize, 0);
    let mut flush = |p: &mut Producer, a: &mut Consumer| {
        p.commit();
        batches += 1;
        // the same bytes for the trusted consumer: a copy of the whole mapping (cursors included)
        // SAFETY: both mappings are len bytes; no end of ring B is attached right now.
        unsafe { std::ptr::copy_nonoverlapping(a_base, b_base, len) };
        // SAFETY: ring B outlives `b`; its only consumer.
        let mut b = unsafe { Consumer::attach(b_base, len).unwrap() };
        b.set_trusted(true);
        assert!(b.trusted() && !a.trusted());
        loop {
            match (a.next_any(), b.next_any()) {
                (None, None) => break,
                (Some(x), Some(y)) => {
                    let (x, y) = (x.expect("copy decode"), y.expect("trusted decode"));
                    assert_eq!(x, y);
                    assert_eq!(encode_record(&x), encode_record(&y));
                    if let (Some(dx), Some(dy)) = (data_of(&x), data_of(&y)) {
                        assert_eq!(dx.resolve(&heap), dy.resolve(&heap));
                        if let (Data::Inline(bx), Data::Inline(by)) = (dx, dy)
                            && !bx.is_empty()
                        {
                            assert!(!inside(bx.as_ptr(), a_base, len), "copy mode borrowed");
                            in_place += usize::from(inside(by.as_ptr(), b_base, len));
                        }
                        if let Data::Heap { .. } = dx {
                            heap_checked += 1;
                        }
                    }
                    compared += 1;
                }
                (x, y) => panic!("streams differ: {x:?} / {y:?}"),
            }
        }
    };
    for _round in 0..12 {
        for c in &cmds {
            match p.try_push(c) {
                Ok(()) => {}
                Err(PushError::Full) => {
                    flush(&mut p, &mut a);
                    p.try_push(c).unwrap();
                }
                Err(e) => panic!("{e:?}"),
            }
        }
    }
    flush(&mut p, &mut a);
    assert_eq!(compared, cmds.len() * 12);
    assert!(batches > 12, "the ring wrapped only {batches} times");
    assert!(
        in_place > 100,
        "only {in_place} inline payloads were read in place"
    );
    assert!(heap_checked > 100);
    assert_eq!(p.consumer_status(), None);
}

/// Copy-out copies every payload byte; trust mode copies only records spanning the end.
#[test]
fn copy_mode_copies_every_payload_trust_mode_only_spanning_records() {
    const CAP: usize = 4096;
    let mut blob = vec![0u8; 600];
    Rng(5).fill(&mut blob);
    for trusted in [false, true] {
        let mut r = OwnedRing::new(CAP).unwrap();
        // SAFETY: `r` outlives both ends.
        let (mut p, mut c) = unsafe {
            (
                Producer::attach(r.as_mut_ptr(), r.len()).unwrap(),
                Consumer::attach(r.as_mut_ptr(), r.len()).unwrap(),
            )
        };
        c.set_trusted(trusted);
        let (mut pos, mut all, mut spanning, mut spans) = (0usize, 0u64, 0u64, 0);
        for round in 0..10 {
            for n in 0..=600usize {
                let cmd = Cmd::CreateBuffer {
                    id: n as u32,
                    desc: Default::default(),
                    init: Data::Inline(&blob[(round * 7) % 10..][..n.min(590)]),
                };
                let len = encode_record(&cmd).len();
                let payload = (len - 8) as u64;
                all += payload;
                if pos % CAP + len > CAP {
                    spanning += payload;
                    spans += 1;
                }
                pos += len.div_ceil(8) * 8;
                p.try_push(&cmd).unwrap();
                p.commit();
                let got = c.next_cmd().expect("record").expect("decode");
                assert_eq!(encode_record(&got), encode_record(&cmd));
                assert!(c.next_cmd().is_none());
            }
        }
        assert!(spans > 50, "only {spans} records spanned the end");
        if trusted {
            assert_eq!(
                c.copied_bytes(),
                spanning,
                "trust mode copies only spanning records"
            );
        } else {
            assert_eq!(c.copied_bytes(), all, "copy-out copies every payload byte");
        }
    }
}

/// Trust mode publishes the read cursor mid-drain only up to the start of the record it hands
/// out (copy-out and records copied to scratch publish past it), so a producer filling the ring
/// while the command is held cannot reach its bytes, after any number of wraps.
#[test]
fn a_held_record_is_never_released_to_the_producer() {
    const CAP: usize = 4096;
    let mut blob = vec![0u8; 900];
    Rng(9).fill(&mut blob);
    for trusted in [false, true] {
        let mut r = OwnedRing::new(CAP).unwrap();
        let base = r.as_mut_ptr();
        // SAFETY: `r` outlives both ends.
        let (mut p, mut c) = unsafe {
            (
                Producer::attach(base, r.len()).unwrap(),
                Consumer::attach(base, r.len()).unwrap(),
            )
        };
        c.set_trusted(trusted);
        c.set_release_every(8);
        let (mut borrowed, mut spanned, mut fills) = (0, 0, 0u64);
        for i in 0..1500usize {
            let n = (i * 37) % 800;
            let at = i % 100;
            let want = &blob[at..at + n];
            let cmd = Cmd::CreateBuffer {
                id: i as u32,
                desc: Default::default(),
                init: Data::Inline(want),
            };
            let len = encode_record(&cmd).len();
            p.try_push(&cmd).unwrap();
            p.commit();
            let start = c.position();
            let end = start + stride(&cmd);
            let spans = (start as usize % CAP) + len > CAP;
            let got = c.next_any().expect("record").expect("decode");
            let published = read_cursor(base);
            if trusted && !spans {
                assert!(
                    published <= start,
                    "record {i}: published {published} > start {start}"
                );
                borrowed += 1;
            } else {
                assert_eq!(published, end, "record {i}");
                spanned += usize::from(spans);
            }
            // the producer fills every byte it may write while the command is held
            loop {
                match p.try_push(&Cmd::Fence { value: !0 }) {
                    Ok(()) => fills += 1,
                    Err(PushError::Full) => break,
                    Err(e) => panic!("{e:?}"),
                }
            }
            p.commit();
            let Any::Core(Cmd::CreateBuffer {
                id,
                init: Data::Inline(bytes),
                ..
            }) = got
            else {
                panic!("record {i}: {got:?}");
            };
            assert_eq!(
                (id as usize, bytes),
                (i, want),
                "record {i} changed under the borrow"
            );
            while let Some(f) = c.next_any() {
                assert_eq!(f.unwrap(), Any::Core(Cmd::Fence { value: !0 }));
            }
        }
        assert!(fills > 1000);
        if trusted {
            assert!(
                borrowed > 1000 && spanned > 10,
                "{borrowed} borrowed, {spanned} spanned"
            );
        }
        assert_eq!(p.consumer_status(), None);
    }
}

/// Two threads, trust mode, a small ring and a read cursor published after every record: the
/// producer races the consumer through thousands of wraps; every record decodes to what was sent.
#[test]
fn two_thread_stress_trusted() {
    const RECORDS: u64 = 300_000;
    let mut ring = OwnedRing::new(4096).unwrap();
    let (base, len) = (ring.as_mut_ptr() as usize, ring.len());
    let bytes: Vec<u8> = (0..256u32).map(|i| (i * 31 + 7) as u8).collect();
    std::thread::scope(|s| {
        let bytes_p = bytes.clone();
        s.spawn(move || {
            // SAFETY: `ring` outlives the scope; this is the only producer.
            let mut p = unsafe { Producer::attach(base as *mut u8, len).unwrap() };
            for i in 0..RECORDS {
                let cmd = seeded(i.wrapping_mul(0x9E37_79B9_7F4A_7C15), &bytes_p);
                loop {
                    match p.try_push(&cmd) {
                        Ok(()) => break,
                        Err(PushError::Full) => {
                            p.commit();
                            std::thread::yield_now();
                        }
                        Err(e) => panic!("{e:?}"),
                    }
                }
                if i % 16 == 15 {
                    p.commit();
                }
            }
            p.commit();
        });
        s.spawn(move || {
            // SAFETY: as above; the only consumer.
            let mut c = unsafe { Consumer::attach(base as *mut u8, len).unwrap() };
            c.set_trusted(true);
            c.set_release_every(8);
            let mut i = 0u64;
            while i < RECORDS {
                match c.next_cmd() {
                    Some(Ok(cmd)) => {
                        let want = seeded(i.wrapping_mul(0x9E37_79B9_7F4A_7C15), &bytes);
                        // the producer runs meanwhile: give it time to try the held bytes
                        if i.is_multiple_of(64) {
                            std::thread::yield_now();
                        }
                        assert_eq!(cmd, want, "record {i}");
                        i += 1;
                    }
                    Some(Err(e)) => panic!("record {i}: {e:?}"),
                    None => std::hint::spin_loop(),
                }
            }
            assert!(c.next_cmd().is_none(), "extra records");
            assert!(
                c.copied_bytes() < RECORDS * 200 / 4,
                "trust mode copied {}",
                c.copied_bytes()
            );
        });
    });
}
