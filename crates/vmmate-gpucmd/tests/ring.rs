//! Ring mechanics: attach validation, batching, wraparound with records spanning the end,
//! full / too-large handling, and corrupt cursors / records from an untrusted producer.
mod common;

use common::{Rng, all_any, all_commands, seeded};
use vmmate_gpucmd::ring::{self, HEADER_SIZE, MAGIC, max_record, ring_bytes};
use vmmate_gpucmd::{
    Cmd, Consumer, Data, Error, Ext, OwnedRing, Producer, PushError, RingError, encode_record,
};

const CAP: usize = 4096;

fn pair(r: &mut OwnedRing) -> (Producer, Consumer) {
    // SAFETY: `r` outlives both ends in every test (they are dropped first).
    unsafe {
        (
            Producer::attach(r.as_mut_ptr(), r.len()).unwrap(),
            Consumer::attach(r.as_mut_ptr(), r.len()).unwrap(),
        )
    }
}

fn drain(c: &mut Consumer) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    while let Some(r) = c.next_cmd() {
        out.push(encode_record(&r.expect("decode")));
    }
    out
}

fn write_u64(r: &mut OwnedRing, off: usize, v: u64) {
    // SAFETY: off + 8 <= len, 8-aligned, no other access concurrently in these tests.
    unsafe { (r.as_mut_ptr().add(off) as *mut u64).write_volatile(v) }
}

/// 1.4: the consumer writes its minor version at attach, so the producer knows which
/// commands it may use (0 before any consumer, as with a 1.3 consumer).
#[test]
fn producer_sees_the_consumer_version() {
    let mut r = OwnedRing::new(CAP).unwrap();
    // SAFETY: `r` outlives both ends.
    let p = unsafe { Producer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    assert_eq!(p.consumer_minor(), 0);
    // SAFETY: as above.
    let _c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    assert_eq!(p.consumer_minor(), vmmate_gpucmd::VERSION_MINOR);
    const { assert!(vmmate_gpucmd::VERSION_MINOR >= 4) };
}

/// 1.22: the consumer's GPU hello: none before it publishes (or from an older consumer), the
/// fields once it does, the live words refreshed in place.
#[test]
fn producer_reads_the_gpu_hello() {
    use vmmate_gpucmd::{GpuHello, hello_flags};
    let mut r = OwnedRing::new(CAP).unwrap();
    let (p, c) = pair(&mut r);
    assert_eq!(p.gpu_hello(), None);
    assert_eq!(p.gpu_live(), (0, 0));
    let h = GpuHello {
        apple_family: 8,
        flags: hello_flags::METAL3 | hello_flags::UNIFIED_MEMORY | hello_flags::MAC2,
        working_set: 11_453_251_584,
        max_buffer: 9 << 30,
    };
    c.publish_hello(&h);
    assert_eq!(p.gpu_hello(), Some(h));
    c.set_gpu_live(1, 123 << 20);
    assert_eq!(p.gpu_live(), (1, 123 << 20));
    // a consumer that advertises an older minor has no hello for the producer
    c.advertise_minor(21);
    assert_eq!(p.gpu_hello(), None);
    assert_eq!(p.gpu_live(), (0, 0));
    c.advertise_minor(22);
    assert_eq!(p.gpu_hello(), Some(h));
    // the D3D11 caps flags travel in the same word, next to the others
    let h2 = GpuHello {
        flags: h.flags | hello_flags::READ_WRITE_TIER2 | hello_flags::COPY_OVERLAP,
        ..h
    };
    c.publish_hello(&h2);
    let got = p.gpu_hello().unwrap();
    assert_eq!(got, h2);
    assert_ne!(got.flags & hello_flags::READ_WRITE_TIER2, 0);
    assert_ne!(got.flags & hello_flags::COPY_OVERLAP, 0);
    c.publish_hello(&h);
    assert_eq!(
        p.gpu_hello().unwrap().flags & hello_flags::READ_WRITE_TIER2,
        0
    );
    // family 0 is "no hello" whatever the version word says
    c.publish_hello(&GpuHello::default());
    assert_eq!(p.gpu_hello(), None);
}

/// An out-of-process consumer advertises 1.3 (no producer-memory opcodes); never more
/// than it decodes.
#[test]
fn a_consumer_can_advertise_an_older_minor() {
    let mut r = OwnedRing::new(CAP).unwrap();
    // SAFETY: `r` outlives both ends.
    let p = unsafe { Producer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    // SAFETY: as above.
    let c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    c.advertise_minor(3);
    assert_eq!(p.consumer_minor(), 3);
    c.advertise_minor(u16::MAX);
    assert_eq!(p.consumer_minor(), vmmate_gpucmd::VERSION_MINOR);
    assert_eq!(vmmate_gpucmd::ring::FENCE_OFFSET, 272);
}

#[test]
fn attach_validates_header() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (p, len) = (r.as_mut_ptr(), r.len());
    // SAFETY: (all below) pointers into `r`/`buf`, which are alive and large enough.
    unsafe {
        assert!(Consumer::attach(p, len - 1).is_err());
        assert_eq!(
            Consumer::attach(p.add(4), len - 8).err(),
            Some(RingError::Misaligned)
        );
        assert_eq!(ring::init(p, ring_bytes(3000)), Err(RingError::BadSize));
        assert_eq!(ring::init(p, ring_bytes(2048)), Err(RingError::BadSize));
        p.add(4).write(2); // version major 2
        assert_eq!(
            Consumer::attach(p, len).err(),
            Some(RingError::BadVersion {
                major: 2,
                minor: vmmate_gpucmd::VERSION_MINOR
            })
        );
        p.add(4).write(1);
        p.add(13).write(0x20); // header capacity 0x2000 != mapping's 0x1000
        assert_eq!(Consumer::attach(p, len).err(), Some(RingError::BadHeader));
        p.write(0);
        assert_eq!(Producer::attach(p, len).err(), Some(RingError::BadMagic));
    }
    assert_eq!(MAGIC.to_le_bytes(), *b"MVGQ");
    assert_eq!(HEADER_SIZE, 384);
}

#[test]
fn batching_visible_only_after_commit() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    assert!(!p.commit());
    for cmd in &all_commands()[..10] {
        p.try_push(cmd).unwrap();
    }
    assert!(
        c.next_cmd().is_none(),
        "uncommitted records must be invisible"
    );
    assert!(p.commit());
    assert!(!p.commit());
    let got = drain(&mut c);
    let want: Vec<_> = all_commands()[..10].iter().map(encode_record).collect();
    assert_eq!(got, want);
    assert!(c.next_cmd().is_none());
}

#[test]
fn every_command_through_the_ring() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let all = all_commands();
    for _ in 0..50 {
        for cmd in &all {
            p.push_or_kick(cmd, || panic!("must not fill")).unwrap();
        }
        p.commit();
        assert_eq!(
            drain(&mut c),
            all.iter().map(encode_record).collect::<Vec<_>>()
        );
    }
}

/// 1.0 and 1.1 commands interleaved: a 1.1 consumer (`next_any`) gets all of them; a 1.0
/// consumer (`next_cmd`) gets the 1.0 ones and an `UnknownOpcode` per 1.1 record, which
/// it skips without losing its place.
#[test]
fn ext_commands_through_the_ring() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let all = all_any();
    for round in 0..20 {
        for cmd in &all {
            p.push_or_kick(cmd, || panic!("must not fill")).unwrap();
        }
        // The concrete enums push the same bytes as `Any`.
        p.try_push(&Ext::GenerateMips { view: round }).unwrap();
        p.try_push(&Cmd::Fence {
            value: round as u64,
        })
        .unwrap();
        p.commit();
        let mut want: Vec<Vec<u8>> = all.iter().map(encode_record).collect();
        want.push(encode_record(&Ext::GenerateMips { view: round }));
        want.push(encode_record(&Cmd::Fence {
            value: round as u64,
        }));
        if round % 2 == 0 {
            let mut got = Vec::new();
            while let Some(r) = c.next_any() {
                got.push(encode_record(&r.expect("decode")));
            }
            assert_eq!(got, want);
        } else {
            let (mut core, mut unknown) = (Vec::new(), 0);
            while let Some(r) = c.next_cmd() {
                match r {
                    Ok(cmd) => core.push(encode_record(&cmd)),
                    Err(Error::Decode(vmmate_gpucmd::DecodeError::UnknownOpcode(op))) => {
                        assert!(Ext::is_ext(op));
                        unknown += 1;
                    }
                    Err(e) => panic!("{e:?}"),
                }
            }
            let want_core: Vec<Vec<u8>> = want
                .iter()
                .filter(|rec| !Ext::is_ext(u16::from_le_bytes([rec[4], rec[5]])))
                .cloned()
                .collect();
            assert_eq!(core, want_core);
            assert_eq!(unknown, want.len() - want_core.len());
        }
    }
    assert_eq!(p.consumer_status(), None);
}

/// Records of every length 0..=600 bytes of payload, so the ring wraps many times at
/// every possible offset, including records whose header or payload spans the end.
#[test]
fn wraparound_spanning_records() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let mut blob = vec![0u8; 600];
    Rng(5).fill(&mut blob);
    let mut spans = 0;
    let mut pos = 0usize;
    for round in 0..20 {
        for n in 0..=600usize {
            let cmd = Cmd::CreateBuffer {
                id: n as u32,
                desc: Default::default(),
                init: Data::Inline(&blob[(round * 7) % 10..][..n.min(590)]),
            };
            let len = encode_record(&cmd).len();
            if pos % CAP + len > CAP {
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
    assert!(spans > 100, "only {spans} records spanned the end");
}

#[test]
fn full_then_kick_frees_space() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let mut n = 0;
    while p.try_push(&draw).is_ok() {
        n += 1;
    }
    assert_eq!(n, CAP / 24); // 24-byte records
    assert_eq!(p.try_push(&draw), Err(PushError::Full));
    // Kick = synchronous drain (what the unix call does under Wine).
    let mut drained = 0;
    p.push_or_kick(&draw, || {
        while let Some(r) = c.next_cmd() {
            r.unwrap();
            drained += 1;
        }
    })
    .unwrap();
    assert_eq!(drained, n);
    assert_eq!(p.pending_bytes(), 24);
}

#[test]
fn too_large_goes_to_the_heap() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let big = vec![0u8; max_record(CAP)];
    let cmd = Cmd::CreateShader {
        id: 1,
        stage: vmmate_gpucmd::cmd::ShaderStage::Vertex,
        dxbc: Data::Inline(&big),
    };
    assert_eq!(p.try_push(&cmd), Err(PushError::TooLarge));
    let fits = Cmd::CreateShader {
        id: 1,
        stage: vmmate_gpucmd::cmd::ShaderStage::Vertex,
        dxbc: Data::Inline(&big[..max_record(CAP) - 24]),
    };
    p.try_push(&fits).unwrap();
    p.commit();
    assert_eq!(drain(&mut c).len(), 1);
}

#[test]
fn decode_error_skips_one_record() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    p.try_push(&Cmd::Fence { value: 1 }).unwrap();
    p.try_push(&Cmd::Fence { value: 2 }).unwrap();
    p.commit();
    // Corrupt the first record's opcode in place (framing stays valid).
    // SAFETY: inside the data area of `r`.
    unsafe { r.as_mut_ptr().add(HEADER_SIZE + 4).write(0x7f) };
    assert_eq!(
        c.next_cmd(),
        Some(Err(Error::Decode(
            vmmate_gpucmd::DecodeError::UnknownOpcode(0x7f)
        )))
    );
    assert_eq!(c.next_cmd(), Some(Ok(Cmd::Fence { value: 2 })));
    assert_eq!(c.next_cmd(), None);
    assert_eq!(p.consumer_status(), None);
}

#[test]
fn corrupt_cursor_poisons() {
    for bad in [CAP as u64 + 8, 3, u64::MAX] {
        let mut r = OwnedRing::new(CAP).unwrap();
        let (p, mut c) = pair(&mut r);
        write_u64(&mut r, 128, bad);
        assert_eq!(c.next_cmd(), Some(Err(Error::Ring(RingError::BadCursor))));
        assert_eq!(
            c.next_cmd(),
            Some(Err(Error::Ring(RingError::BadCursor))),
            "poison is sticky"
        );
        assert_eq!(p.consumer_status(), Some(RingError::BadCursor.code()));
    }
}

#[test]
fn corrupt_record_length_poisons() {
    for bad_len in [0u32, 7, 9999, 4096, u32::MAX] {
        let mut r = OwnedRing::new(CAP).unwrap();
        let (mut p, mut c) = pair(&mut r);
        p.try_push(&Cmd::EndPass).unwrap();
        p.commit();
        // SAFETY: inside the data area.
        unsafe { (r.as_mut_ptr().add(HEADER_SIZE) as *mut u32).write_unaligned(bad_len.to_le()) };
        assert_eq!(
            c.next_cmd(),
            Some(Err(Error::Ring(RingError::BadRecord))),
            "len {bad_len}"
        );
    }
}

#[test]
fn producer_detects_impossible_read_cursor() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, _c) = pair(&mut r);
    while p.try_push(&Cmd::Fence { value: 0 }).is_ok() {}
    p.commit();
    write_u64(&mut r, 256, 1 << 40); // ahead of anything published
    assert_eq!(
        p.try_push(&Cmd::Fence { value: 0 }),
        Err(PushError::Corrupt)
    );
}

#[test]
fn fences_and_reattach() {
    let mut r = OwnedRing::new(CAP).unwrap();
    {
        let (mut p, mut c) = pair(&mut r);
        for i in 0..1000u64 {
            p.push_or_kick(&seeded(i, &[7; 256]), || while c.next_cmd().is_some() {})
                .unwrap();
        }
        p.commit();
        while c.next_cmd().is_some() {}
        c.signal_fence(42);
        assert_eq!(p.completed_fence(), 42);
    }
    // Re-attaching continues at the shared cursors.
    let (mut p, mut c) = pair(&mut r);
    p.try_push(&Cmd::Fence { value: 9 }).unwrap();
    p.commit();
    assert_eq!(c.next_cmd(), Some(Ok(Cmd::Fence { value: 9 })));
}

#[test]
fn completed_fence_is_monotonic_across_reporters() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (p, c) = pair(&mut r);
    // SAFETY: the ring outlives the cell (both live in this scope).
    let cell = unsafe { c.fence_cell() };
    c.signal_fence(5);
    cell.signal(9);
    c.signal_fence(7); // late report of an older fence: ignored
    assert_eq!(p.completed_fence(), 9);
    assert_eq!(cell.get(), 9);
    // Another thread reports through the cell while the consumer is used here.
    std::thread::scope(|s| {
        s.spawn(|| cell.signal(12));
    });
    assert_eq!(p.completed_fence(), 12);
}

/// The consumer's progress moves with every record it takes (the read cursor is published
/// only when it drains or every quarter ring): a fence waiter tells a consumer that is busy
/// with slow commands from a stuck one.
#[test]
fn progress_moves_per_record() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (mut p, mut c) = pair(&mut r);
    // SAFETY: the ring outlives the cell (both live in this scope).
    let cell = unsafe { p.progress_cell() };
    assert_eq!(cell.get(), 0);
    for v in 0..3 {
        p.try_push(&Cmd::Fence { value: v }).unwrap();
    }
    p.commit();
    let mut last = 0;
    for _ in 0..3 {
        assert!(c.next_cmd().is_some());
        let now = std::thread::scope(|s| s.spawn(|| cell.get()).join().unwrap());
        assert!(now > last, "{now} after {last}");
        last = now;
    }
    // the read cursor itself is not yet published (no drain, far below a quarter ring)
    assert_eq!(p.pending_bytes(), last);
    assert_eq!(c.next_cmd(), None);
    assert_eq!(cell.get(), last);
}

/// The consumer's GPU-hung flag reaches the producer's progress cell (0 until set, cleared
/// again when the GPU recovers), and leaves progress and the fence word alone.
#[test]
fn gpu_hung_flag_reaches_the_producer() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (p, c) = pair(&mut r);
    // SAFETY: the ring outlives the cell (both live in this scope).
    let cell = unsafe { p.progress_cell() };
    assert!(!cell.gpu_hung());
    c.set_gpu_hung(true);
    assert!(cell.gpu_hung());
    assert_eq!(cell.get(), 0);
    assert_eq!(p.completed_fence(), 0);
    c.set_gpu_hung(false);
    assert!(!cell.gpu_hung());
}

/// Device-removed is a latch: hung to every reader (an older producer tests non-zero), and a
/// later "recovered" report from the hang detector does not clear it.
#[test]
fn gpu_removed_latches_and_reads_as_hung() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (p, c) = pair(&mut r);
    // SAFETY: the ring outlives the cells (all live in this scope).
    let (cell, space) = unsafe { (p.progress_cell(), p.space_cell()) };
    assert!(!cell.gpu_removed() && !p.gpu_removed() && !space.gpu_removed());
    c.set_gpu_hung(true);
    assert!(!cell.gpu_removed(), "a hang alone is not a removal");
    c.set_gpu_removed();
    for _ in 0..2 {
        assert!(cell.gpu_hung() && cell.gpu_removed());
        assert!(p.gpu_hung() && p.gpu_removed());
        assert!(space.gpu_hung() && space.gpu_removed());
        c.set_gpu_hung(false);
    }
}

/// A completion thread latching device-removed through `FenceCell` reaches the producer,
/// survives later hang updates, and leaves the completed fence untouched.
#[test]
fn fence_cell_gpu_removed_latches_without_moving_the_fence() {
    let mut r = OwnedRing::new(1 << 16).unwrap();
    let (p, c) = pair(&mut r);
    // SAFETY: the ring outlives the fence cell and wait words (all live in this scope).
    let (fence, words) = unsafe {
        (
            c.fence_cell(),
            vmmate_gpucmd::WaitWords::new(r.as_mut_ptr()),
        )
    };
    assert!(!p.gpu_removed() && !p.gpu_hung() && !words.gpu_removed());
    fence.set_gpu_removed();
    assert!(p.gpu_removed() && p.gpu_hung() && words.gpu_removed());
    assert_eq!(p.completed_fence(), 0);
    c.set_gpu_hung(false);
    assert!(p.gpu_removed() && p.gpu_hung() && words.gpu_removed());
    c.set_gpu_hung(true);
    assert!(p.gpu_removed() && p.gpu_hung() && words.gpu_removed());
    assert_eq!(p.completed_fence(), 0);
}

/// VS1: the consumer's display vblank clock: none before it publishes (zeros from an older
/// consumer), the snapshot once it does, refreshed in place; the cell never touches the hello.
#[test]
fn producer_reads_the_vblank_clock() {
    use vmmate_gpucmd::vsync::VBlank;
    use vmmate_gpucmd::{GpuHello, hello_flags};
    let mut r = OwnedRing::new(CAP).unwrap();
    let (p, c) = pair(&mut r);
    assert_eq!(p.vblank(), None);
    let h = GpuHello {
        apple_family: 7,
        flags: hello_flags::UNIFIED_MEMORY,
        working_set: 1 << 33,
        max_buffer: 1 << 32,
    };
    c.publish_hello(&h);
    c.set_gpu_live(2, u64::MAX);
    assert_eq!(p.vblank(), None, "the hello is not a vblank clock");
    let v = VBlank {
        period_fp: VBlank::period_fp_from_secs(1, 120).unwrap(),
        last_ns: 5_000_000_000,
        max_hz: 120,
    };
    c.publish_vblank(&v);
    assert_eq!(p.vblank(), Some(v));
    assert_eq!(p.gpu_hello(), Some(h));
    assert_eq!(p.gpu_live(), (2, u64::MAX));
    let w = VBlank {
        last_ns: v.last_ns + 8_333_333,
        ..v
    };
    c.publish_vblank(&w);
    assert_eq!(p.vblank(), Some(w));
    // the cell sits at its documented offset: zeroing it there removes the clock
    for off in (ring::OFF_VBLANK..ring::OFF_VBLANK + vmmate_gpucmd::vsync::CELL_BYTES).step_by(8) {
        write_u64(&mut r, off, 0);
    }
    assert_eq!(p.vblank(), None);
    assert_eq!(p.gpu_hello(), Some(h));
}

/// `SpaceCell` reads, without the producer, what the producer and consumer published: the write
/// cursor only after a commit, the read cursor only after a release, and the consumer's status
/// and hung words (VMMATE_RING_SPACE_WAIT's unlocked reserve).
#[test]
fn space_cell_reads_the_published_cursors_and_health() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    // SAFETY: `r` outlives the cell (dropped first, same scope).
    let cell = unsafe { p.space_cell() };
    assert_eq!(
        (cell.capacity(), cell.read(), cell.published()),
        (CAP as u64, 0, 0)
    );
    for v in 0..10 {
        p.try_push(&Cmd::Fence { value: v }).unwrap();
    }
    let w = p.written();
    assert!(w > 0);
    assert_eq!(cell.published(), 0, "not committed yet");
    p.commit();
    assert_eq!(cell.published(), w);
    assert!(matches!(c.next_cmd(), Some(Ok(Cmd::Fence { value: 0 }))));
    assert_eq!(cell.read(), 0, "taken, not released");
    assert_eq!(drain(&mut c).len(), 9);
    assert_eq!(cell.read(), w, "released when the ring ran empty");
    assert_eq!((cell.consumer_status(), cell.gpu_hung()), (None, false));
    c.set_gpu_hung(true);
    assert!(cell.gpu_hung());
    // a corrupt write cursor poisons the consumer: its status word turns nonzero
    // SAFETY: test-only write of the header's write cursor (8-aligned, inside the header).
    unsafe {
        (*(r.as_mut_ptr().add(128) as *const std::sync::atomic::AtomicU64))
            .store(w + 3, std::sync::atomic::Ordering::Release)
    };
    assert!(matches!(c.next_cmd(), Some(Err(_))));
    assert!(cell.consumer_status().is_some());
}

/// KA1: a consumer that publishes its read cursor every `set_release_every` bytes frees space
/// for a producer blocked on a full ring mid-drain; the default publishes only every quarter
/// ring (or when the ring is empty). The setting is clamped to 8 bytes .. a quarter ring.
#[test]
fn release_every_frees_space_mid_drain() {
    for (every, freed_after_four) in [(None, false), (Some(64u64), true), (Some(1u64), true)] {
        let mut r = OwnedRing::new(CAP).unwrap();
        let (mut p, mut c) = pair(&mut r);
        if let Some(e) = every {
            c.set_release_every(e);
        }
        let mut v = 0;
        while p.try_push(&Cmd::Fence { value: v }).is_ok() {
            v += 1;
        }
        p.commit();
        for want in 0..4 {
            match c.next_cmd() {
                Some(Ok(Cmd::Fence { value })) => assert_eq!(value, want),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            p.try_push(&Cmd::Fence { value: v }).is_ok(),
            freed_after_four,
            "{every:?}"
        );
        // order holds across the partial release
        let mut want = 4;
        while let Some(Ok(Cmd::Fence { value })) = c.next_cmd() {
            assert_eq!(value, want);
            want += 1;
        }
    }
}
