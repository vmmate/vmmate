//! Recorder-level tests of the D3D9 lock paths with and without `VMMATE_D3D9_LOCK_NOWAIT`
//! (docs/designs/d3d9-lock-nowait.md): which locks submit and wait, which rename, and
//! which read back, observed on a recorder whose fake consumer completes every fence it sees.

use std::sync::{Arc, Mutex};

use vmmate_d3d9::format::d3dfmt;
use vmmate_d3d9::resource::{pool, usage};
use vmmate_gpucmd::{Any, Cmd, Consumer, Ext, decode_any_record, encode_record};

use super::*;

type Log = Arc<Mutex<Vec<Vec<u8>>>>;

fn recorder() -> (Recorder, Log) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    let log: Log = Arc::default();
    let l = log.clone();
    r.set_kick(Box::new(move || {
        while let Some(cmd) = c.next_any() {
            let cmd = cmd.expect("valid command");
            let fence = match cmd {
                Any::Core(Cmd::Fence { value }) => Some(value),
                _ => None,
            };
            l.lock().unwrap().push(encode_record(&cmd));
            if let Some(v) = fence {
                c.signal_fence(v);
            }
        }
    }));
    (r, log)
}

/// Runs `f` with the switch set for this test thread.
fn with_switch<T>(on: bool, f: impl FnOnce() -> T) -> T {
    crate::d3d9::LOCK_NOWAIT_TEST.with(|c| c.set(Some(on)));
    let out = f();
    crate::d3d9::LOCK_NOWAIT_TEST.with(|c| c.set(None));
    out
}

const SIZE: u32 = 16 << 10;

/// A device with a render target and a dynamic in-place vertex buffer bound as stream 0.
fn device(r: &mut Recorder) -> (Core, Arc<Buffer9>) {
    device_of(r, SIZE)
}

fn device_of(r: &mut Recorder, size: u32) -> (Core, Arc<Buffer9>) {
    let g = Arc::new(Graveyard::default());
    let rt = Arc::new(
        create_image(
            Some(&mut *r),
            &g,
            ImageDesc {
                kind: ImageKind::RenderTarget,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                usage: usage::RENDERTARGET,
                pool: pool::DEFAULT,
                samples: 1,
                lockable: false,
            },
        )
        .expect("target"),
    );
    let b = Arc::new(
        create_buffer(
            Some(&mut *r),
            &g,
            size,
            usage::DYNAMIC | usage::WRITEONLY,
            pool::DEFAULT,
            0x4,
            0,
        )
        .expect("buffer"),
    );
    assert!(
        b.data.lock().unwrap().dynamic.is_some(),
        "the fake consumer takes buffer memory: the buffer is in place"
    );
    let mut core = Core::new(g, 16, 16, false);
    core.set_fvf(0x4);
    core.set_render_target(0, Some((rt, 0)));
    core.streams[0] = Stream {
        buffer: Some(b.clone()),
        offset: 0,
        stride: 16,
    };
    (core, b)
}

fn write(b: &Buffer9, r: &mut Recorder, flags: u32, byte: u8) -> *mut u8 {
    let p = b.lock(r, 0, 0, flags).expect("lock");
    // SAFETY: the lock maps the whole buffer.
    unsafe { std::ptr::write_bytes(p, byte, b.size as usize) };
    b.unlock(r).expect("unlock");
    p
}

fn first_byte(p: *mut u8) -> u8 {
    // SAFETY: a pointer the lock returned, to a live region of the buffer.
    unsafe { *p }
}

fn draw(core: &mut Core, r: &mut Recorder) {
    core.draw(r, 4, 0, 1).expect("draw");
}

/// Switch off: a plain Lock of a dynamic buffer a queued draw reads submits everything and
/// waits (today's behaviour, kept).
#[test]
fn off_a_plain_lock_submits_and_waits_for_everything() {
    with_switch(false, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, 0, 1);
        draw(&mut core, &mut r);
        let before = r.submitted_fence();
        let q = b.lock(&mut r, 0, 0, 0).expect("lock");
        assert!(r.submitted_fence() > before, "submitted to wait");
        assert_eq!(q, p, "same region");
        assert_eq!(b.last_use.load(Ordering::Relaxed), 0, "not tracked");
        b.unlock(&mut r).unwrap();
    });
}

/// Switch on: the same lock moves to a free region holding the same bytes, without a
/// submission or a wait; the draw keeps reading the old region.
#[test]
fn on_a_plain_lock_of_a_busy_buffer_renames_with_its_contents() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, 0, 7);
        draw(&mut core, &mut r);
        let used = b.last_use.load(Ordering::Relaxed);
        assert!(used > r.completed_fence(), "the draw is queued: {used}");
        let before = r.submitted_fence();
        let q = b.lock(&mut r, 0, 0, 0).expect("lock");
        assert_eq!(r.submitted_fence(), before, "no submission, no wait");
        assert_ne!(q, p, "a new region");
        assert_eq!(first_byte(q), 7, "with the old contents");
        // SAFETY: the new region holds SIZE bytes.
        assert!(
            unsafe { std::slice::from_raw_parts(q, SIZE as usize) }
                .iter()
                .all(|&x| x == 7)
        );
        assert_eq!(
            b.last_use.load(Ordering::Relaxed),
            0,
            "no draw reads the new region yet"
        );
        b.unlock(&mut r).unwrap();
        assert_eq!(first_byte(p), 7, "the queued draw's region is untouched");
    });
}

/// Switch on: a plain Lock while another Lock of the buffer is open never moves the region
/// (the open pointer would write into memory no later draw reads); it waits for the last draw.
#[test]
fn on_a_nested_plain_lock_waits_instead_of_renaming() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, 0, 1);
        draw(&mut core, &mut r);
        let open = b.lock(&mut r, 0, 100, lock::NOOVERWRITE).unwrap();
        let before = r.submitted_fence();
        let q = b.lock(&mut r, 100, 100, 0).unwrap();
        assert!(r.submitted_fence() > before, "waited for the draw");
        assert_eq!((open, q), (p, p.wrapping_add(100)), "same region");
        b.unlock(&mut r).unwrap();
        b.unlock(&mut r).unwrap();
    });
}

/// Switch on: a plain Lock of a buffer no queued draw reads (none since its last rename, or
/// all completed) returns the same region at once.
#[test]
fn on_a_plain_lock_of_an_idle_buffer_neither_renames_nor_waits() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, 0, 1);
        let before = r.submitted_fence();
        assert_eq!(b.lock(&mut r, 0, 0, 0).unwrap(), p, "never drawn");
        b.unlock(&mut r).unwrap();
        draw(&mut core, &mut r);
        r.flush(); // the fake consumer completes it
        assert!(b.last_use.load(Ordering::Relaxed) <= r.completed_fence());
        let before2 = r.submitted_fence();
        assert_eq!(b.lock(&mut r, 0, 0, 0).unwrap(), p, "the draw completed");
        assert_eq!(r.submitted_fence(), before2);
        b.unlock(&mut r).unwrap();
        assert!(before2 > before);
    });
}

/// Switch on: NOOVERWRITE and READONLY keep the current region without a wait; DISCARD
/// moves on and the new region is free at once.
#[test]
fn on_nooverwrite_readonly_and_discard_never_wait() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, 0, 1);
        draw(&mut core, &mut r);
        let before = r.submitted_fence();
        for f in [lock::NOOVERWRITE, lock::READONLY] {
            assert_eq!(b.lock(&mut r, 0, 0, f).unwrap(), p, "flags {f:#x}");
            b.unlock(&mut r).unwrap();
        }
        let q = b.lock(&mut r, 0, 0, lock::DISCARD).unwrap();
        b.unlock(&mut r).unwrap();
        assert_ne!(q, p);
        assert_eq!(b.last_use.load(Ordering::Relaxed), 0);
        assert_eq!(r.submitted_fence(), before, "no submission");
        // the region after DISCARD is not read by any draw: a plain lock keeps it
        assert_eq!(b.lock(&mut r, 0, 0, 0).unwrap(), q);
        b.unlock(&mut r).unwrap();
        assert_eq!(r.submitted_fence(), before);
    });
}

/// Switch on: with every region read by a queued draw, a plain Lock waits for this buffer's
/// last draw (submitting it) and keeps its region.
#[test]
fn on_all_regions_busy_waits_for_the_last_draw_only() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        let mut regions = vec![write(&b, &mut r, 0, 1)];
        for _ in 0..16 {
            draw(&mut core, &mut r);
            let before = r.submitted_fence();
            let p = b.lock(&mut r, 0, 0, 0).unwrap();
            b.unlock(&mut r).unwrap();
            if r.submitted_fence() > before {
                // the wait: everything up to the last draw completed, the region is kept
                assert!(regions.contains(&p), "an existing region");
                assert!(b.last_use.load(Ordering::Relaxed) <= r.completed_fence());
                assert!(regions.len() >= 8, "renamed first: {}", regions.len());
                return;
            }
            if !regions.contains(&p) {
                regions.push(p);
            }
        }
        panic!("never waited");
    });
}

fn texture(r: &mut Recorder, pool_: u32, usage_: u32) -> Arc<Image> {
    let g = Arc::new(Graveyard::default());
    Arc::new(
        create_image(
            Some(r),
            &g,
            ImageDesc {
                kind: ImageKind::Texture,
                d3dfmt: d3dfmt::A8R8G8B8,
                width: 16,
                height: 16,
                depth: 1,
                levels: 1,
                usage: usage_,
                pool: pool_,
                samples: 1,
                lockable: false,
            },
        )
        .expect("texture"),
    )
}

fn readbacks(log: &Log) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|b| {
            matches!(
                decode_any_record(b),
                Ok(Any::Ext(Ext::Readback { .. })) | Ok(Any::Ext(Ext::ReadbackMemory { .. }))
            )
        })
        .count()
}

/// Locks `t` (sub 0) with `flags`, writing when not READONLY, and unlocks; the readbacks it
/// recorded.
fn lock_rect(t: &Image, r: &mut Recorder, log: &Log, flags: u32) -> usize {
    let before = readbacks(log);
    let (p, _, _) = t.app_lock(Some(&mut *r), 0, None, flags).expect("lock");
    if flags & lock::READONLY == 0 {
        // SAFETY: the whole 16x16x4 level is mapped.
        unsafe { std::ptr::write_bytes(p, 3, 16 * 16 * 4) };
    }
    t.unlock(r, 0, None).expect("unlock");
    r.flush();
    readbacks(log) - before
}

/// A managed texture's later locks and their read-backs, switch off and on (d3d9-tables-o.md
/// OM-5). Amended (OM-2a (3) on a Windows
/// record: a managed copy is never handed over): the second lock reads nothing back, where
/// this test had asserted one read-back of a handed-over copy, and with the switch off the
/// later locks read nothing back either, until the GPU writes the texture. Amended
/// later (d3d9-tables-o.md OM-2b (3), OM-4a): with the switch off too,
/// the lock after the read-back reads nothing back, where this test had asserted that every
/// lock after a GPU write reads back.
#[test]
fn managed_texture_locks_read_back_only_when_the_gpu_copy_is_newer() {
    for on in [false, true] {
        with_switch(on, || {
            let (mut r, log) = recorder();
            let t = texture(&mut r, pool::MANAGED, 0);
            assert_eq!(
                lock_rect(&t, &mut r, &log, 0),
                0,
                "first lock: nothing on the GPU"
            );
            assert_eq!(
                lock_rect(&t, &mut r, &log, 0),
                0,
                "a managed copy is kept: nothing to read back"
            );
            let later: usize = (0..3).map(|_| lock_rect(&t, &mut r, &log, 0)).sum();
            let ro = lock_rect(&t, &mut r, &log, lock::READONLY);
            if on {
                assert_eq!((later, ro), (0, 0), "switch on: the kept copy is current");
                t.gpu_newer.store(true, Ordering::Relaxed); // a GPU write into it
                assert_eq!(lock_rect(&t, &mut r, &log, lock::READONLY), 1);
                assert_eq!(lock_rect(&t, &mut r, &log, 0), 0);
                assert_eq!(lock_rect(&t, &mut r, &log, lock::DISCARD), 0);
            } else {
                assert_eq!(
                    (later, ro),
                    (0, 0),
                    "switch off: the kept copy is current too"
                );
                t.gpu_newer.store(true, Ordering::Relaxed); // a GPU write into it
                assert_eq!(lock_rect(&t, &mut r, &log, lock::READONLY), 1);
                assert_eq!(
                    lock_rect(&t, &mut r, &log, 0),
                    0,
                    "the copy has seen the GPU write"
                );
            }
        });
    }
}

/// Switch on: DISCARD after a GPU write (an UpdateTexture into a dynamic texture) leaves the
/// copy stale (the app wrote part of it at most), so the next plain lock reads back.
#[test]
fn on_discard_does_not_make_a_stale_copy_current() {
    with_switch(true, || {
        let (mut r, log) = recorder();
        let t = texture(&mut r, pool::DEFAULT, usage::DYNAMIC);
        assert_eq!(lock_rect(&t, &mut r, &log, 0), 0);
        t.gpu_newer.store(true, Ordering::Relaxed);
        assert_eq!(lock_rect(&t, &mut r, &log, lock::DISCARD), 0);
        assert_eq!(lock_rect(&t, &mut r, &log, 0), 1);
        assert_eq!(lock_rect(&t, &mut r, &log, 0), 0);
    });
}

fn valid_len(b: &Buffer9) -> usize {
    b.data.lock().unwrap().dynamic.as_ref().unwrap().valid_len()
}

fn regions(b: &Buffer9) -> usize {
    b.data.lock().unwrap().dynamic.as_ref().unwrap().regions()
}

/// Switch on: a rename copies only what the app wrote since the region became current (by
/// DISCARD or creation), not the whole buffer.
#[test]
fn on_a_rename_copies_the_written_range_only() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        write(&b, &mut r, 0, 9);
        assert_eq!(valid_len(&b), SIZE as usize);
        let p = b.lock(&mut r, 64, 64, lock::DISCARD).unwrap();
        // SAFETY: the lock maps 64 bytes at p.
        unsafe { std::ptr::write_bytes(p, 5, 64) };
        b.unlock(&mut r).unwrap();
        assert_eq!(valid_len(&b), 64, "DISCARD: only the bytes written since");
        draw(&mut core, &mut r);
        let q = b.lock(&mut r, 0, 0, 0).unwrap();
        b.unlock(&mut r).unwrap();
        // SAFETY: q is the start of the new region; bytes 64..128 were copied.
        assert!(
            unsafe { std::slice::from_raw_parts(q.add(64), 64) }
                .iter()
                .all(|&x| x == 5)
        );
        assert_eq!(
            valid_len(&b),
            SIZE as usize,
            "the plain lock may write all of it"
        );
    });
}

/// Switch on: a device's renames copy at most nowait::FRAME_CAP bytes between Presents; past
/// it a plain lock waits for the buffer's last draw, and the next frame renames again.
#[test]
fn on_renames_stop_at_the_frame_cap() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let size = 4 << 20;
        let (mut core, b) = device_of(&mut r, size);
        write(&b, &mut r, 0, 1);
        let per_frame = (nowait::FRAME_CAP / u64::from(size)) as usize;
        let mut renamed = 0;
        for _ in 0..per_frame + 1 {
            draw(&mut core, &mut r);
            let before = r.submitted_fence();
            b.lock(&mut r, 0, 0, 0).unwrap();
            b.unlock(&mut r).unwrap();
            if r.submitted_fence() == before {
                renamed += 1;
            }
        }
        assert_eq!(renamed, per_frame, "the last lock waited");
        core.graveyard.frame_end();
        draw(&mut core, &mut r);
        let before = r.submitted_fence();
        b.lock(&mut r, 0, 0, 0).unwrap();
        b.unlock(&mut r).unwrap();
        assert_eq!(r.submitted_fence(), before, "a new frame renames again");
    });
}

/// Switch on: regions a rename allocated are freed once the buffer went
/// nowait::IDLE_FRAMES Presents without a rename and no queued draw reads them.
#[test]
fn on_idle_rename_regions_are_trimmed() {
    with_switch(true, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        write(&b, &mut r, 0, 1);
        for _ in 0..3 {
            draw(&mut core, &mut r);
            b.lock(&mut r, 0, 0, 0).unwrap();
            b.unlock(&mut r).unwrap();
        }
        assert_eq!(regions(&b), 4, "three renames");
        r.flush(); // the fake consumer completes every draw
        for _ in 0..nowait::IDLE_FRAMES - 1 {
            core.graveyard.frame_end();
        }
        b.lock(&mut r, 0, 0, lock::NOOVERWRITE).unwrap();
        b.unlock(&mut r).unwrap();
        assert_eq!(regions(&b), 4, "not idle long enough");
        core.graveyard.frame_end();
        let p = b.lock(&mut r, 0, 0, lock::NOOVERWRITE).unwrap();
        assert_eq!(first_byte(p), 1, "the current region and its contents stay");
        b.unlock(&mut r).unwrap();
        // the creation region and the current one stay; the two idle rename regions go
        assert_eq!(regions(&b), 2, "the idle rename regions are gone");
    });
}

/// Through the device core: a draw into a lockable render target makes its next LockRect
/// read back; without another GPU write, switch on reads nothing more, switch off reads
/// back every time.
#[test]
fn draw_then_lockrect_through_the_core() {
    for on in [false, true] {
        with_switch(on, || {
            let (mut r, log) = recorder();
            let g = Arc::new(Graveyard::default());
            let rt = Arc::new(
                create_image(
                    Some(&mut r),
                    &g,
                    ImageDesc {
                        kind: ImageKind::RenderTarget,
                        d3dfmt: d3dfmt::A8R8G8B8,
                        width: 16,
                        height: 16,
                        depth: 1,
                        levels: 1,
                        usage: usage::RENDERTARGET,
                        pool: pool::DEFAULT,
                        samples: 1,
                        lockable: true,
                    },
                )
                .expect("target"),
            );
            let mut core = Core::new(g, 16, 16, false);
            core.set_fvf(0x4);
            core.set_render_target(0, Some((rt.clone(), 0)));
            let v: [f32; 12] = [0.0, 0.0, 0.5, 1.0, 16.0, 0.0, 0.5, 1.0, 0.0, 16.0, 0.5, 1.0];
            let tri: Vec<u8> = v.iter().flat_map(|f| f.to_le_bytes()).collect();
            core.draw_up(&mut r, 4, 1, &tri, 16).expect("draw");
            assert_eq!(
                lock_rect(&rt, &mut r, &log, lock::READONLY),
                1,
                "rendered to"
            );
            // OM-2b (3), OM-4a: the copy has seen the draw,
            // with the switch off too (this asserted a second read-back without it)
            let again = lock_rect(&rt, &mut r, &log, lock::READONLY);
            assert_eq!(again, 0);
            core.draw_up(&mut r, 4, 1, &tri, 16).expect("draw");
            assert_eq!(
                lock_rect(&rt, &mut r, &log, lock::READONLY),
                1,
                "rendered again"
            );
        });
    }
}

/// [`recorder`] whose GPU never completes a fence: the consumer takes the commands (so buffers
/// stay in place) but signals nothing, and every wait gives up at once.
fn lost_recorder() -> Recorder {
    stalled_recorder(false)
}

/// `gone`: the wait hook reports the executor gone (`u64::MAX`); else it times out (0).
fn stalled_recorder(gone: bool) -> Recorder {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    r.set_kick(Box::new(move || while c.next_any().is_some() {}));
    r.set_async(crate::recorder::Async {
        kick: Box::new(|_| {}),
        wait: Box::new(move |_, _| if gone { u64::MAX } else { 0 }),
    });
    r
}

/// A plain Lock (default flags, `VMMATE_D3D9_LOCK_NOWAIT` off) of a buffer queued draws read,
/// when the fence wait times out: the app gets the buffer's bytes in a new region, not the
/// busy one and not a zeroed one (the lock never told the buffer what the app wrote).
#[test]
fn off_a_plain_lock_after_a_timed_out_wait_keeps_the_whole_buffer() {
    with_switch(false, || {
        let mut r = lost_recorder();
        let (mut core, b) = device(&mut r);
        let p = write(&b, &mut r, lock::DISCARD, 7);
        draw(&mut core, &mut r);
        let q = b.lock(&mut r, 0, 0, 0).expect("lock");
        assert_ne!(q, p, "the draw still reads the old region");
        // SAFETY: the new region holds SIZE bytes.
        let bytes = unsafe { std::slice::from_raw_parts(q, SIZE as usize) };
        assert!(
            bytes.iter().all(|&x| x == 7),
            "the written bytes came along"
        );
        b.unlock(&mut r).unwrap();
        assert_eq!(first_byte(p), 7, "the queued draw's region is untouched");
    });
}

/// The same lock on a buffer never locked before (no region yet) while the GPU is stalled: the
/// first region is allocated, as without a stall.
#[test]
fn a_first_plain_lock_during_a_stall_succeeds() {
    for on in [false, true] {
        with_switch(on, || {
            let mut r = lost_recorder();
            let (_core, b) = device(&mut r);
            assert!(r.work_fence() > r.completed_fence(), "work is queued");
            let p = b.lock(&mut r, 0, 0, 0).expect("lock");
            assert!(!p.is_null());
            b.unlock(&mut r).unwrap();
        });
    }
}

/// A stalled GPU does not make a buffer allocate without bound, broken stream or not: the
/// regions stay under the cap.
#[test]
fn discards_during_a_stall_stay_bounded() {
    for broken in [false, true] {
        let mut r = lost_recorder();
        let mut dm = DynMem::new(SIZE as usize);
        if broken {
            r.break_stream();
        }
        for _ in 0..400 {
            dm.map(&mut r, true).expect("a region");
            dm.publish(&mut r, 1);
        }
        assert!(
            dm.regions() <= 4 * 32,
            "broken={broken}: {} regions",
            dm.regions()
        );
    }
}

/// F3 (the unlocked wait hook, a scope open): a map that has to wait for a region still asks for
/// the real result, so a timeout gives a new region, not the busy one.
#[test]
fn f3_a_timed_out_wait_does_not_hand_out_a_busy_region() {
    let mut r = lost_recorder();
    r.set_unlocked_wait(Some(Arc::new(|_, _| u64::MAX)));
    r.begin_unlocked();
    let mut dm = DynMem::new(SIZE as usize);
    let mut seen = std::collections::HashSet::new();
    for i in 0..24 {
        let p = dm.map_after(&mut r, true).expect("a region");
        assert!(seen.insert(p as usize), "map {i}: a busy region again");
        dm.publish(&mut r, 1);
    }
    let _ = r.end_unlocked();
}

/// A fork's region is counted as a spare one (trim and drop take it back), and in the nowait
/// memory budget with it.
#[test]
fn a_fork_is_counted_in_the_nowait_budget() {
    let mut r = lost_recorder();
    let mut dm = DynMem::new(SIZE as usize);
    dm.map(&mut r, true).expect("a region");
    dm.publish(&mut r, 1);
    assert_eq!(dm.spare_bytes(), 0);
    let f = r.work_fence();
    let (_, new) = dm.fork(&r, f, 1).expect("a new region");
    assert!(new);
    assert_eq!(
        dm.spare_bytes(),
        dm.len as u64,
        "the fork's region is spare"
    );
    // the budget is global (parallel tests also move it): give back what the fork took
    nowait::MEM.fetch_sub(dm.len as u64, Ordering::Relaxed);
}

#[test]
fn discards_with_the_executor_gone_stay_bounded() {
    let mut r = stalled_recorder(true);
    let mut dm = DynMem::new(SIZE as usize);
    for _ in 0..400 {
        dm.map(&mut r, true).expect("a region");
        dm.publish(&mut r, 1);
    }
    assert!(dm.regions() <= 8 + 1, "{} regions", dm.regions());
}

#[test]
fn a_big_buffer_makes_few_regions_after_timeouts() {
    let mut r = lost_recorder();
    let len = 16 << 20;
    let mut dm = DynMem::new(len);
    for _ in 0..200 {
        dm.map(&mut r, true).expect("a region");
        dm.publish(&mut r, 1);
    }
    assert!(dm.regions() * len <= 256 << 20, "{} regions", dm.regions());
}

/// CNT1: a recorder whose fence waits take 1 ms each and never see the fence complete.
fn slow_recorder() -> Recorder {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    r.set_kick(Box::new(move || while c.next_any().is_some() {}));
    r.set_async(crate::recorder::Async {
        kick: Box::new(|_| {}),
        wait: Box::new(|_, _| {
            std::thread::sleep(std::time::Duration::from_millis(1));
            0
        }),
    });
    r
}

/// CNT1: a plain Lock of a buffer a queued draw reads counts its wait in `FW_D9LOCK_NS`, not
/// in the generic `FW_OTHER_NS`.
#[test]
fn cnt1_plain_lock_wait_counts_fw_d9lock() {
    use crate::bstats::{capture, col};
    with_switch(false, || {
        let mut r = slow_recorder();
        let (mut core, b) = device(&mut r);
        write(&b, &mut r, lock::DISCARD, 1);
        draw(&mut core, &mut r);
        let ((), row) = capture::run(|| {
            b.lock(&mut r, 0, 0, 0).expect("lock");
            b.unlock(&mut r).unwrap();
        });
        assert!(
            row[col::FW_D9LOCK_NS] >= 1_000_000,
            "{}",
            row[col::FW_D9LOCK_NS]
        );
        assert_eq!(row[col::FW_OTHER_NS], 0);
    });
}

/// CNT1, `VMMATE_D3D9_LOCK_NOWAIT` on: a plain Lock that cannot rename (a lock is open)
/// waits, counted in `FW_D9LOCK_NS`.
#[test]
fn cnt1_nowait_lock_that_cannot_rename_counts_fw_d9lock() {
    use crate::bstats::{capture, col};
    with_switch(true, || {
        let mut r = slow_recorder();
        let (mut core, b) = device(&mut r);
        write(&b, &mut r, lock::DISCARD, 1);
        draw(&mut core, &mut r);
        b.lock(&mut r, 0, 0, lock::NOOVERWRITE).expect("open lock");
        let ((), row) = capture::run(|| {
            b.lock(&mut r, 0, 0, 0).expect("lock");
        });
        b.unlock(&mut r).unwrap();
        b.unlock(&mut r).unwrap();
        assert!(
            row[col::FW_D9LOCK_NS] >= 1_000_000,
            "{}",
            row[col::FW_D9LOCK_NS]
        );
        assert_eq!(row[col::FW_OTHER_NS], 0);
    });
}

/// CNT1: a DISCARD with every region of the dynamic buffer in flight counts one dynamic
/// wait and its time in `FW_D9LOCK_NS`.
#[test]
fn cnt1_discard_with_every_region_in_flight_counts_fw_d9lock() {
    use crate::bstats::{capture, col};
    with_switch(false, || {
        let mut r = slow_recorder();
        let (mut core, b) = device(&mut r);
        for i in 0..8 {
            write(&b, &mut r, lock::DISCARD, i);
            draw(&mut core, &mut r);
        }
        let (_, row) = capture::run(|| write(&b, &mut r, lock::DISCARD, 9));
        assert_eq!(row[col::DYN_WAIT_UNSUB] + row[col::DYN_WAIT_SUB], 1);
        assert!(
            row[col::FW_D9LOCK_NS] >= 1_000_000,
            "{}",
            row[col::FW_D9LOCK_NS]
        );
        assert_eq!(row[col::FW_OTHER_NS], 0);
    });
}

/// CNT1: a plain Lock whose fence completes before the wait reads no clock and counts nothing
/// (the recorder returns before its timer; `FW`, bumped beside the timer, stays 0).
#[test]
fn cnt1_lock_with_completed_fence_counts_nothing() {
    use crate::bstats::{capture, col};
    with_switch(false, || {
        let (mut r, _log) = recorder();
        let (mut core, b) = device(&mut r);
        write(&b, &mut r, lock::DISCARD, 1);
        draw(&mut core, &mut r);
        let ((), row) = capture::run(|| {
            b.lock(&mut r, 0, 0, 0).expect("lock");
            b.unlock(&mut r).unwrap();
        });
        assert_eq!(row[col::FW_D9LOCK_NS], 0);
        assert_eq!(row[col::FW], 0);
        assert_eq!(row[col::FW_OTHER_NS], 0);
    });
}

// ------------------------------------------------------------------ D9N W0c: lock steps

/// How a lock is taken: today's blocking lock, or the native provider's form (`lock_step`; the
/// wait submitted under the lock and waited for outside it, here: the fence completed once
/// submitted, or never on a stalled GPU; the retry with that outcome).
#[derive(Clone, Copy)]
enum Form {
    Blocking,
    Step,
}

/// The regions of an in-place buffer, by address.
fn regions_of(b: &Buffer9) -> Vec<usize> {
    let d = b.data.lock().unwrap();
    let dm = d.dynamic.as_ref().expect("in place");
    dm.versions
        .iter()
        .map(|(m, _)| m.as_ptr() as usize)
        .collect()
}

/// A lock in `form`: the pointer and the waits the step form stopped at.
fn take(form: Form, b: &Buffer9, r: &mut Recorder, flags: u32) -> (*mut u8, usize) {
    if let Form::Blocking = form {
        return (b.lock(r, 0, 0, flags).expect("lock"), 0);
    }
    let (mut retry, mut waits) = (None, 0);
    loop {
        match b.lock_step(r, 0, 0, flags, retry) {
            Ok(p) => return (p.expect("lock"), waits),
            Err(w) => {
                waits += 1;
                assert!(waits < 4, "the retry resumes after the wait");
                w.submit(r);
                assert!(r.submitted_fence() >= w.value, "the wait can end");
                retry = Some(w.waited(r.completed_fence() < w.value));
            }
        }
    }
}

/// What a lock ended with: which earlier region it returned (None: a new one), the regions after
/// it, the returned region's first byte, the buffer's last use and the recorder's fences.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    region: Option<usize>,
    regions: usize,
    byte: u8,
    last_use: u64,
    submitted: u64,
    completed: u64,
}

/// The same lock (`flags`) after the same `prep` on two devices, once in each form: they agree,
/// and the step form stopped at one wait.
fn forms_agree(
    name: &str,
    on: bool,
    stalled: bool,
    size: u32,
    prep: fn(&mut Core, &mut Recorder, &Buffer9),
    flags: u32,
) {
    with_switch(on, || {
        let run = |form| {
            let mut r = if stalled {
                lost_recorder()
            } else {
                recorder().0
            };
            let (mut core, b) = device_of(&mut r, size);
            prep(&mut core, &mut r, &b);
            let before = regions_of(&b);
            let (p, waits) = take(form, &b, &mut r, flags);
            let o = Outcome {
                region: before.iter().position(|&x| x == p as usize),
                regions: regions_of(&b).len(),
                byte: first_byte(p),
                last_use: b.last_use.load(Ordering::Relaxed),
                submitted: r.submitted_fence(),
                completed: r.completed_fence(),
            };
            b.unlock(&mut r).unwrap();
            (o, waits)
        };
        let (old, _) = run(Form::Blocking);
        let (new, waits) = run(Form::Step);
        assert_eq!(old, new, "{name}");
        assert_eq!(waits, 1, "{name}: the step form stopped at the wait");
    });
}

/// The buffer written (DISCARD) and read by a queued draw.
fn drawn(core: &mut Core, r: &mut Recorder, b: &Buffer9) {
    write(b, r, lock::DISCARD, 7);
    draw(core, r);
}

/// Every region of the buffer read by a queued draw.
fn all_busy(core: &mut Core, r: &mut Recorder, b: &Buffer9) {
    for _ in 0..DYN_VERSIONS {
        drawn(core, r, b);
    }
}

/// D9N W0c: a plain Lock that waits for recorded work (switch off) ends the same in both forms:
/// the current region after a wait that completed, a fork holding the bytes after a timeout.
#[test]
fn w0c_plain_lock_forms_agree() {
    forms_agree("off, completed", false, false, SIZE, drawn, 0);
    forms_agree("off, timed out", false, true, SIZE, drawn, 0);
}

/// D9N W0c: a plain Lock that cannot rename (a region over RENAME_MAX) and waits for the last
/// draw (switch on) ends the same in both forms, the fork after a timeout included.
#[test]
fn w0c_last_use_lock_forms_agree() {
    let big = (RENAME_MAX as u32) * 2;
    forms_agree("on, completed", true, false, big, drawn, 0);
    forms_agree("on, timed out", true, true, big, drawn, 0);
}

/// D9N W0c: a DISCARD with every region in flight waits for the region freed first; both forms
/// take that region after a wait that completed and a new one after a timeout.
#[test]
fn w0c_discard_forms_agree() {
    for on in [false, true] {
        for stalled in [false, true] {
            let name = format!("on={on} stalled={stalled}");
            forms_agree(&name, on, stalled, SIZE, all_busy, lock::DISCARD);
        }
    }
}

/// D9N W0c: DynMem's map (the streaming buffers' DISCARD) and its step form pick the same
/// regions, with waits that complete and with waits that time out.
#[test]
fn w0c_dynmem_map_forms_agree() {
    for stalled in [false, true] {
        let run = |step: bool| {
            let mut r = if stalled {
                lost_recorder()
            } else {
                recorder().0
            };
            let mut dm = DynMem::new(SIZE as usize);
            let mut picked = Vec::new();
            for _ in 0..3 * DYN_VERSIONS {
                let p = if step {
                    let mut retry = None;
                    loop {
                        match dm.map_step(&mut r, true, retry) {
                            Ok(p) => break p.expect("a region"),
                            Err(w) => {
                                w.submit(&mut r);
                                retry = Some(w.waited(r.completed_fence() < w.value));
                            }
                        }
                    }
                } else {
                    dm.map(&mut r, true).expect("a region")
                };
                dm.publish(&mut r, 1);
                let i = dm.versions.iter().position(|(m, _)| m.as_ptr() == p);
                picked.push(i.expect("one of its regions"));
            }
            (picked, dm.regions(), r.submitted_fence())
        };
        assert_eq!(run(false), run(true), "stalled={stalled}");
    }
}

/// D9N W0c: a retry whose wait does not match the step it reaches (another wait, or none) is
/// taken as a first attempt: a stale outcome never forks a region.
#[test]
fn w0c_a_stale_retry_is_a_first_attempt() {
    with_switch(false, || {
        let mut r = lost_recorder();
        let (mut core, b) = device(&mut r);
        drawn(&mut core, &mut r, &b);
        let Err(w) = b.lock_step(&mut r, 0, 0, 0, None) else {
            panic!("a plain lock of a busy buffer waits");
        };
        let stale = FenceWait {
            at: WaitAt::Region(0),
            ..w
        };
        assert_eq!(
            b.lock_step(&mut r, 0, 0, 0, Some(stale.waited(true))),
            Err(w),
            "asks for its own wait again"
        );
        assert_eq!(regions_of(&b).len(), 1, "nothing forked");
    });
}

/// D9N W0c: natively the device lock is released between the attempts. When another call takes
/// the region the retry waited for and records work reading it, the retry is a first attempt: it
/// never hands out that region while the GPU reads it.
#[test]
fn w0c_work_between_the_attempts_keeps_the_region_busy() {
    let (mut r, _log) = recorder();
    let mut dm = DynMem::new(SIZE as usize);
    let map = |dm: &mut DynMem, r: &mut Recorder| {
        let p = dm.map(r, true).expect("a region");
        dm.publish(r, 1);
        p
    };
    for _ in 0..DYN_VERSIONS {
        map(&mut dm, &mut r);
    }
    let Err(w) = dm.map_step(&mut r, true, None) else {
        panic!("every region is in flight");
    };
    let WaitAt::Region(i) = w.at else {
        panic!("a region's wait");
    };
    let busy = dm.versions[i].0.as_ptr();
    // another call meanwhile: it waits for region i itself, takes it, and moves on, leaving
    // region i read by work recorded after the fence this attempt waited for
    assert_eq!(map(&mut dm, &mut r), busy);
    map(&mut dm, &mut r);
    assert!(dm.versions[i].1 > w.value.max(r.completed_fence()));
    w.submit(&mut r);
    let p = dm
        .map_step(&mut r, true, Some(w.waited(false)))
        .expect("a free region")
        .expect("memory");
    assert_ne!(p, busy, "the region the GPU still reads");
}
