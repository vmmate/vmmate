//! Fail-first / unit tests for the zero-copy dynamic constant-buffer ring
//! (`VMMATE_D3D_DYNCB_RING`, protocol 1.41).

use super::*;
use crate::recorder::dyncb::MapResult;
use crate::recorder::{Kick, Mapping, set_dyncb_ring_for_test};
use vmmate_gpucmd::{Any, Cmd, Ext};

fn expect_mapped(res: MapResult, msg: &str) -> *mut u8 {
    match res {
        MapResult::Mapped(p) => p,
        other => panic!("{msg}: got {other:?}"),
    }
}

struct DynCbGuard;

impl DynCbGuard {
    fn set(on: bool) -> Self {
        set_dyncb_ring_for_test(Some(on));
        DynCbGuard
    }
}

impl Drop for DynCbGuard {
    fn drop(&mut self) {
        set_dyncb_ring_for_test(None);
    }
}

fn dyn_cb_desc(size: u32) -> BufferDesc {
    BufferDesc {
        size,
        bind_flags: 4, // D3D11_BIND_CONSTANT_BUFFER
        usage: 2,      // D3D11_USAGE_DYNAMIC
        cpu_access: 0x10000,
        ..Default::default()
    }
}

fn setup_draw_rig(r: &mut Recorder) -> u32 {
    let s = triangle_objects(r);
    let (_tex, t) = target(r);
    r.set_render_targets(&[t], None);
    bind_triangle(r, &s);
    r.create_buffer(dyn_cb_desc(256), None)
}

fn ops(recs: &[Rec]) -> Vec<String> {
    recs.iter().map(Rec::op).collect()
}

/// Helper: Recorder whose consumer advertises `minor` and whose completed fence can be
/// driven manually by tests (to verify slab reuse waits for GPU completion).
fn recorder_manual_fence(minor: u16) -> (Recorder, Log, Arc<std::sync::atomic::AtomicU64>) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    let (heap, heap_len) = r.heap_memory();
    let heap = heap as usize;
    // SAFETY: the ring outlives the kick hook (owned by the same recorder).
    let mut cons = unsafe { Consumer::attach(base, len) }.expect("consumer");
    cons.advertise_minor(minor);
    let log: Log = Arc::default();
    let log2 = log.clone();
    let completed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let completed2 = completed.clone();
    let kick: Kick = Box::new(move || {
        // SAFETY: `heap_mem` stays alive inside `Recorder` while `kick` runs.
        let heap = unsafe { std::slice::from_raw_parts(heap as *const u8, heap_len) };
        let mut out = log2.lock().unwrap();
        while let Some(res) = cons.next_any() {
            let cmd = res.expect("valid command");
            let data = data_of(&cmd).map(|d| d.resolve(heap).expect("in heap").to_vec());
            out.push(Rec {
                bytes: encode_record(&cmd),
                data,
            });
        }
        cons.signal_fence(completed2.load(std::sync::atomic::Ordering::Acquire));
    });
    r.set_kick(kick);
    (r, log, completed)
}

/// (D1) Switch ON, consumer minor >= 41: Map(WRITE_DISCARD)/Unmap of a small dynamic CB
/// emits NO SetConstantBytes, registers a slab via Ext::BufferMemory, and binds
/// Cmd::SetConstantBuffer(slab_id, offset, size=256).
#[test]
fn dyncb_t1_map_unmap_emits_slab_buffer_no_set_constant_bytes() {
    let _g = DynCbGuard::set(true);
    let (mut r, log) = recorder_v(41);
    let cb = setup_draw_rig(&mut r);
    assert!(r.is_dyncb(cb), "small dynamic CB must use DynCbRing");
    assert!(
        !r.is_inline(cb),
        "DynCbRing buffer must not also be in inline_cbs"
    );
    r.flush();
    take(&log);

    let ptr = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "map_dyncb must succeed",
    );
    // SAFETY: `ptr` points to 256 writable bytes inside the mapped slab.
    unsafe { std::ptr::write_bytes(ptr, 0xA5, 256) };
    assert!(r.unmap_dyncb(cb));

    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb]);
    r.draw(3, 1, 0, 0);
    r.flush();

    let recs = take(&log);
    let names = ops(&recs);
    assert!(
        !names.iter().any(|n| n == "SetConstantBytes"),
        "DynCbRing draw must not emit SetConstantBytes: {names:?}"
    );
    let mems: Vec<u32> = recs
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Ext(Ext::BufferMemory { buffer, addr, len }) => {
                assert_eq!(addr % vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN, 0);
                assert_eq!(len % vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN, 0);
                Some(buffer)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        mems.len(),
        1,
        "must register exactly one slab BufferMemory: {names:?}"
    );
    let slab_id = mems[0];
    assert_ne!(slab_id, cb, "slab must have its own backing buffer id");

    let bound: Vec<(u32, u32, u32)> = recs
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Core(Cmd::SetConstantBuffer {
                stage: ShaderStage::Pixel,
                slot: 0,
                buffer,
                offset,
                size,
            }) => Some((buffer, offset, size)),
            _ => None,
        })
        .collect();
    assert_eq!(bound.len(), 1, "expected one PS cb0 bind: {names:?}");
    assert_eq!(bound[0].0, slab_id, "must bind the slab buffer");
    assert_eq!(bound[0].1 % 256, 0, "slab offset must be 256-byte aligned");
    assert_eq!(bound[0].2, 256, "size must equal buffer ByteWidth");
}

/// (D2) WRITE_DISCARD twice in one frame gives non-overlapping 256-byte-aligned slices and
/// leaves the first draw's bytes untouched in the slab.
#[test]
fn dyncb_t2_write_discard_twice_gives_non_overlapping_slices() {
    let _g = DynCbGuard::set(true);
    let (mut r, log) = recorder_v(41);
    let cb = setup_draw_rig(&mut r);
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb]);
    r.flush();
    take(&log);

    let p1 = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "first discard",
    );
    // SAFETY: 256 writable bytes in slab.
    unsafe { std::ptr::write_bytes(p1, 0x11, 256) };
    assert!(r.unmap_dyncb(cb));
    r.draw(3, 1, 0, 0);

    let p2 = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "second discard",
    );
    assert_ne!(p1, p2, "second WRITE_DISCARD must return a fresh slice");
    let diff = (p2 as usize).abs_diff(p1 as usize);
    assert!(
        diff >= 256,
        "slices must not overlap (distance {diff} < 256)"
    );
    // SAFETY: 256 writable bytes in slab, disjoint from `p1`.
    unsafe { std::ptr::write_bytes(p2, 0x22, 256) };
    assert!(r.unmap_dyncb(cb));
    r.draw(3, 1, 0, 0);
    r.flush();

    // First draw's slice must still hold 0x11 untouched!
    // SAFETY: `p1` is still owned by the live slab inside `r`.
    let first_bytes = unsafe { std::slice::from_raw_parts(p1, 256) };
    assert!(
        first_bytes.iter().all(|&b| b == 0x11),
        "second WRITE_DISCARD clobbered first slice"
    );

    let recs = take(&log);
    let binds: Vec<(u32, u32, u32)> = recs
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Core(Cmd::SetConstantBuffer {
                stage: ShaderStage::Pixel,
                slot: 0,
                buffer,
                offset,
                size,
            }) => Some((buffer, offset, size)),
            _ => None,
        })
        .collect();
    assert_eq!(binds.len(), 2, "two draws must bind two distinct offsets");
    assert_eq!(binds[0].0, binds[1].0, "both slices share the same slab");
    assert_ne!(binds[0].1, binds[1].1, "offsets must differ");
    assert_eq!(binds[0].1 % 256, 0);
    assert_eq!(binds[1].1 % 256, 0);
    assert_eq!(binds[0].2, 256);
    assert_eq!(binds[1].2, 256);
}

/// (D3) WRITE_NO_OVERWRITE returns the exact same slice pointer without advancing the slab.
#[test]
fn dyncb_t3_no_overwrite_keeps_same_slice() {
    let _g = DynCbGuard::set(true);
    let (mut r, _log) = recorder_v(41);
    let cb = setup_draw_rig(&mut r);

    let p1 = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "discard",
    );
    // SAFETY: 256 writable bytes in slab.
    unsafe { std::ptr::write_bytes(p1, 0x5A, 256) };
    assert!(r.unmap_dyncb(cb));

    let p2 = expect_mapped(
        r.map_dyncb(cb, false, &[], Mapping::host_page_aligned),
        "no_overwrite",
    );
    assert_eq!(p1, p2, "WRITE_NO_OVERWRITE must keep the current slice");
    // SAFETY: `p2` points to the same 256 bytes.
    let kept = unsafe { std::slice::from_raw_parts(p2, 256) };
    assert!(
        kept.iter().all(|&b| b == 0x5A),
        "NO_OVERWRITE must preserve written bytes"
    );
    assert!(r.unmap_dyncb(cb));
}

/// (D4) Slab reuse waits until `completed_fence` reaches the slab's retire fence:
/// while fence is incomplete, rollover allocates a second slab; once completed, rollover
/// reuses slab 0 with zero new `Ext::BufferMemory` registrations.
#[test]
fn dyncb_t4_slab_reuse_waits_for_fence() {
    let _g = DynCbGuard::set(true);
    let (mut r, log, completed) = recorder_manual_fence(41);
    // 16 KiB slabs (4 × 4096 B slices per slab), max 2 slabs.
    r.configure_dyncb_for_test(16 << 10, 2);
    let s = triangle_objects(&mut r);
    let (_tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    let cb = r.create_buffer(dyn_cb_desc(4096), None);
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb]);
    r.flush();
    take(&log);

    // 4 discards fill slab 0 (4 * 4096 = 16384 B).
    for i in 0..4u8 {
        let p = expect_mapped(
            r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
            "fill slab 0",
        );
        // SAFETY: 4096 bytes in slab.
        unsafe { std::ptr::write_bytes(p, i + 1, 4096) };
        assert!(r.unmap_dyncb(cb));
        r.draw(3, 1, 0, 0);
    }
    r.flush();
    let f_after_slab0 = r.submitted_fence();
    let recs0 = take(&log);
    let slab0_ids: Vec<u32> = recs0
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Ext(Ext::BufferMemory { buffer, .. }) => Some(buffer),
            _ => None,
        })
        .collect();
    assert_eq!(slab0_ids.len(), 1, "first 4 slices fit in slab 0");
    let slab0 = slab0_ids[0];

    // Completed fence is still 0 (< f_after_slab0): 5th discard MUST NOT reuse slab 0;
    // it must roll over to a new slab 1.
    for i in 0..4u8 {
        let p = expect_mapped(
            r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
            "fill slab 1",
        );
        // SAFETY: 4096 bytes in slab.
        unsafe { std::ptr::write_bytes(p, 0x80 + i, 4096) };
        assert!(r.unmap_dyncb(cb));
        r.draw(3, 1, 0, 0);
    }
    r.flush();
    let recs1 = take(&log);
    let slab1_ids: Vec<u32> = recs1
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Ext(Ext::BufferMemory { buffer, .. }) => Some(buffer),
            _ => None,
        })
        .collect();
    assert_eq!(
        slab1_ids.len(),
        1,
        "slab 0 busy -> must allocate slab 1 (not reuse slab 0)"
    );
    let slab1 = slab1_ids[0];
    assert_ne!(slab0, slab1);

    // Now advance completed_fence past slab 0's retire fence and flush once so the
    // consumer reports it into the ring header.
    completed.store(f_after_slab0 + 1, std::sync::atomic::Ordering::Release);
    r.flush();
    take(&log);

    // 9th discard fills past slab 1 -> must recycle slab 0 (offset 0, ZERO new BufferMemory!).
    let p = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "recycle slab 0",
    );
    // SAFETY: 4096 bytes in slab.
    unsafe { std::ptr::write_bytes(p, 0xFE, 4096) };
    assert!(r.unmap_dyncb(cb));
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs2 = take(&log);
    let new_mems = recs2
        .iter()
        .filter(|rec| matches!(rec.any(), Any::Ext(Ext::BufferMemory { .. })))
        .count();
    assert_eq!(
        new_mems, 0,
        "recycled slab 0 must not emit a new BufferMemory"
    );
    let recycled_bind = recs2.iter().find_map(|rec| match rec.any() {
        Any::Core(Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer,
            offset,
            size,
        }) => Some((buffer, offset, size)),
        _ => None,
    });
    assert_eq!(
        recycled_bind,
        Some((slab0, 0, 4096)),
        "must recycle slab 0 at offset 0"
    );
}

/// (D7) Fill slab 0, complete its initial fence, then keep drawing from an entry still on
/// slab 0 in a later commit (`f_last_use`): slab 0 MUST NOT be reused until `f_last_use`
/// completes, and each slab registration emits `Ext::CbSlab`.
#[test]
fn dyncb_t7_filled_slab_kept_in_use_refuses_reuse_until_last_use_fence_completes() {
    let _g = DynCbGuard::set(true);
    let (mut r, log, completed) = recorder_manual_fence(41);
    // 16 KiB slabs (4 × 4096 B slices per slab), max 3 slabs so refusal allocates slab 2
    // without blocking.
    r.configure_dyncb_for_test(16 << 10, 3);
    let s = triangle_objects(&mut r);
    let (_tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    let cb_a = r.create_buffer(dyn_cb_desc(4096), None);
    let cb_b = r.create_buffer(dyn_cb_desc(4096), None);
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb_a]);
    r.flush();
    take(&log);

    // Fill slab 0 completely: 1 slice for cb_a, 3 slices for cb_b (4 × 4096 = 16 KiB).
    let pa = expect_mapped(
        r.map_dyncb(cb_a, true, &[], Mapping::host_page_aligned),
        "cb_a on slab 0",
    );
    // SAFETY: 4096 writable bytes in slab 0.
    unsafe { std::ptr::write_bytes(pa, 0xAA, 4096) };
    assert!(r.unmap_dyncb(cb_a));
    for i in 0..3u8 {
        let pb = expect_mapped(
            r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
            "cb_b fills slab 0",
        );
        // SAFETY: 4096 writable bytes in slab 0.
        unsafe { std::ptr::write_bytes(pb, i + 1, 4096) };
        assert!(r.unmap_dyncb(cb_b));
    }
    r.draw(3, 1, 0, 0);
    r.flush();
    let f1 = r.submitted_fence();
    let recs0 = take(&log);
    let slab0 = recs0
        .iter()
        .find_map(|rec| match rec.any() {
            Any::Ext(Ext::BufferMemory { buffer, .. }) => Some(buffer),
            _ => None,
        })
        .expect("slab 0 registered");
    assert!(
        recs0
            .iter()
            .any(|rec| matches!(rec.any(), Any::Ext(Ext::CbSlab { buffer }) if buffer == slab0)),
        "slab 0 must emit Ext::CbSlab"
    );

    // Complete f1 (the fence right after filling slab 0).
    completed.store(f1, std::sync::atomic::Ordering::Release);
    r.flush();
    take(&log);

    // Keep using cb_a (still on full slab 0!) in a NEW draw and commit -> fence f2.
    // Do NOT complete f2 yet (`completed` stays at f1).
    r.draw(3, 1, 0, 0);
    r.flush();
    let f2 = r.submitted_fence();
    assert!(f2 > f1);
    let use2_recs = take(&log);
    assert!(
        use2_recs.iter().any(|rec| matches!(
            rec.any(),
            Any::Core(Cmd::SetConstantBuffer { buffer, .. }) if buffer == slab0
        )),
        "second draw must still read slab 0"
    );

    // Discard cb_b: overflows slab 0 -> allocates slab 1 and relocates cb_a off slab 0
    // (unpinning slab 0 with retire_fence >= f2). Then fill the remaining 2 slices of slab 1
    // (1 for cb_b, 1 for relocated cb_a, 2 more for cb_b = 4 slices) and discard once more.
    for i in 0..4u8 {
        let pb = expect_mapped(
            r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
            "roll over to slab 1 then slab 2",
        );
        // SAFETY: 4096 writable bytes in slab.
        unsafe { std::ptr::write_bytes(pb, 0x40 + i, 4096) };
        assert!(r.unmap_dyncb(cb_b));
    }
    r.flush();
    let recs12 = take(&log);
    let new_slabs: Vec<u32> = recs12
        .iter()
        .filter_map(|rec| match rec.any() {
            Any::Ext(Ext::CbSlab { buffer }) => Some(buffer),
            _ => None,
        })
        .collect();
    assert_eq!(
        new_slabs.len(),
        2,
        "slab 0 must be refused reuse while f2 is incomplete (expect slab 1 and slab 2)"
    );
    assert!(!new_slabs.contains(&slab0));

    // Now complete f2 (the fence of the commit containing slab 0's last use), fill slab 2,
    // and overflow: slab 0 MUST now be reused with zero new slabs!
    completed.store(f2, std::sync::atomic::Ordering::Release);
    r.flush();
    take(&log);
    for i in 0..3u8 {
        let pb = expect_mapped(
            r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
            "fill slab 2 then recycle slab 0",
        );
        // SAFETY: 4096 writable bytes in slab.
        unsafe { std::ptr::write_bytes(pb, 0x80 + i, 4096) };
        assert!(r.unmap_dyncb(cb_b));
    }
    r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb_b]);
    r.draw(3, 1, 0, 0);
    r.flush();
    let recs3 = take(&log);
    assert_eq!(
        recs3
            .iter()
            .filter(|rec| matches!(rec.any(), Any::Ext(Ext::CbSlab { .. })))
            .count(),
        0,
        "once f2 completes, slab 0 must be reused without creating a new slab"
    );
    assert!(
        recs3.iter().any(|rec| matches!(
            rec.any(),
            Any::Core(Cmd::SetConstantBuffer {
                stage: ShaderStage::Pixel,
                slot: 0,
                buffer,
                offset: 0,
                size: 4096,
            }) if buffer == slab0
        )),
        "expected recycled slab 0 at offset 0"
    );
}

/// (D5) D3D11.1 `SetConstantBuffers1` sub-range offset+size, past-end zero fallback, and
/// `materialize` on non-CB use (`CopyResource`).
#[test]
fn dyncb_t5_cb1_range_past_end_and_materialize() {
    let _g = DynCbGuard::set(true);
    let (mut r, log) = recorder_v(41);
    let s = triangle_objects(&mut r);
    let (_tex, t) = target(&mut r);
    r.set_render_targets(&[t], None);
    bind_triangle(&mut r, &s);
    let cb = r.create_buffer(dyn_cb_desc(512), None);
    let dst = r.create_buffer(
        BufferDesc {
            size: 512,
            bind_flags: 4,
            ..Default::default()
        },
        None,
    );
    r.flush();
    take(&log);

    let p = expect_mapped(
        r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
        "discard",
    );
    // SAFETY: 512 bytes in slab.
    unsafe { std::ptr::write_bytes(p, 0x33, 512) };
    assert!(r.unmap_dyncb(cb));

    // In-range D3D11.1 bind: FirstConstant = 16 (256 B), NumConstants = 16 (256 B).
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 0, &[cb], Some((&[16], &[16])));
    r.draw(3, 1, 0, 0);
    // Past-end D3D11.1 bind: FirstConstant = 64 (1024 B >= 512 B) -> must emit zeros, NOT read
    // adjacent slab memory.
    r.set_constant_buffer_ranges(ShaderStage::Pixel, 0, &[cb], Some((&[64], &[16])));
    r.draw(3, 1, 0, 0);
    // CopyResource from `cb` -> must materialize `cb` (uploading its 512 bytes to logical `cb`)
    // before emitting CopyResource.
    r.copy_resource(dst, cb);
    r.flush();

    let recs = take(&log);
    let in_range = recs.iter().find_map(|rec| match rec.any() {
        Any::Core(Cmd::SetConstantBuffer {
            stage: ShaderStage::Pixel,
            slot: 0,
            buffer,
            offset,
            size,
        }) if buffer != 0 => Some((buffer, offset, size)),
        _ => None,
    });
    assert!(
        matches!(in_range, Some((b, 256, 256)) if b != cb),
        "in-range CB1 must add user offset 256 and clamp size to 256: {in_range:?}"
    );
    let past_end_zero = recs.iter().any(|rec| match rec.any() {
        Any::Core(Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes,
        }) => !bytes.is_empty() && bytes.iter().all(|&b| b == 0),
        _ => false,
    });
    assert!(
        past_end_zero,
        "past-end CB1 range must emit zero SetConstantBytes, never adjacent slab memory"
    );
    assert!(
        !r.is_dyncb(cb),
        "CopyResource must materialize cb out of DynCbRing"
    );
    let mat_upload = recs.iter().any(|rec| {
        matches!(
            rec.any(),
            Any::Core(Cmd::UpdateSubresource { id, .. }) if id == cb
        ) && rec
            .data
            .as_ref()
            .is_some_and(|d| d.len() == 512 && d.iter().all(|&b| b == 0x33))
    });
    assert!(
        mat_upload,
        "materialize must upload the slab slice's 512 bytes into logical cb before CopyResource"
    );
}

/// (D6) Switch OFF (minor 41) OR switch ON with consumer minor 40 produces a stream
/// byte-identical to today's inline CB path.
#[test]
fn dyncb_t6_switch_off_or_minor_40_is_byte_identical() {
    let run = |on: bool, minor: u16| -> Vec<Vec<u8>> {
        let _g = DynCbGuard::set(on);
        let (mut r, log) = recorder_v(minor);
        let cb = setup_draw_rig(&mut r);
        assert!(!r.is_dyncb(cb));
        assert!(r.is_inline(cb));
        r.update_buffer(cb, 0, &[0x77u8; 256]);
        r.set_constant_buffers(ShaderStage::Pixel, 0, &[cb]);
        r.draw(3, 1, 0, 0);
        r.flush();
        take(&log).into_iter().map(|rec| rec.bytes).collect()
    };

    let baseline = run(false, 40);
    let off_v41 = run(false, 41);
    let on_v40 = run(true, 40);
    assert_eq!(
        off_v41, baseline,
        "switch off on minor 41 must match baseline"
    );
    assert_eq!(
        on_v40, baseline,
        "switch on with minor 40 must match baseline"
    );
}

/// (D8) `Map(WRITE_NO_OVERWRITE)` after `materialize` (triggered via `CopyResource` AND
/// separately via exhaustion victim eviction) must refresh the COM shadow with the latest
/// slab bytes so writing a sub-range yields `pattern A + sub-range`, never stale shadow data.
#[test]
fn dyncb_t8_no_overwrite_after_materialize_via_copy_and_exhaustion_preserves_bytes() {
    let _g = DynCbGuard::set(true);

    // Part A: materialize via CopyResource.
    {
        let (mut r, log) = recorder_v(41);
        let cb = setup_draw_rig(&mut r);
        let dst = r.create_buffer(
            BufferDesc {
                size: 256,
                bind_flags: 4,
                ..Default::default()
            },
            None,
        );
        // Simulate stale COM shadow `b.data` (all 0x00).
        let mut com_shadow = vec![0x00u8; 256];
        r.flush();
        take(&log);

        // DISCARD-write pattern A (0xA1) into the ring.
        let p = expect_mapped(
            r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
            "discard into ring",
        );
        // SAFETY: 256 writable bytes in slab.
        unsafe { std::ptr::write_bytes(p, 0xA1, 256) };
        assert!(r.unmap_dyncb(cb));

        // Force materialize via CopyResource.
        r.copy_resource(dst, cb);
        assert!(!r.is_dyncb(cb));
        r.flush();
        take(&log);

        // Next Map(WRITE_NO_OVERWRITE): must return SyncShadow(pattern A) so COM refreshes
        // `com_shadow` before legacy map_shadow!
        match r.map_dyncb(cb, false, &com_shadow, Mapping::host_page_aligned) {
            MapResult::SyncShadow(bytes) => {
                assert_eq!(bytes, vec![0xA1u8; 256]);
                com_shadow.copy_from_slice(&bytes);
            }
            other => panic!("expected SyncShadow after CopyResource materialize, got {other:?}"),
        }
        // App writes sub-range [64..128) = 0xB2 and Unmap uploads `com_shadow`.
        com_shadow[64..128].fill(0xB2);
        r.update_buffer(cb, 0, &com_shadow);
        r.flush();
        let recs = take(&log);
        let uploaded = recs
            .iter()
            .find_map(|rec| {
                matches!(rec.any(), Any::Core(Cmd::UpdateSubresource { id, .. }) if id == cb)
                    .then(|| rec.data.clone())
                    .flatten()
            })
            .expect("Unmap after materialize must upload full buffer");
        let mut expected = vec![0xA1u8; 256];
        expected[64..128].fill(0xB2);
        assert_eq!(uploaded, expected);
    }

    // Part B: materialize via slab-exhaustion victim eviction.
    {
        let (mut r, log) = recorder_v(41);
        // 16 KiB slabs (4 × 4096 B slices), max 2 slabs.
        r.configure_dyncb_for_test(16 << 10, 2);
        let s = triangle_objects(&mut r);
        let (_tex, t) = target(&mut r);
        r.set_render_targets(&[t], None);
        bind_triangle(&mut r, &s);
        let cb_a = r.create_buffer(dyn_cb_desc(4096), None);
        let cb_b = r.create_buffer(dyn_cb_desc(4096), None);
        let cb_c = r.create_buffer(dyn_cb_desc(4096), None);
        let mut com_shadow_a = vec![0x00u8; 4096];
        r.flush();
        take(&log);

        // Put cb_a on slab 0 with pattern A (0xC3) and keep it MAPPED during rollover so it
        // stays pinned on slab 0.
        let pa = expect_mapped(
            r.map_dyncb(cb_a, true, &[], Mapping::host_page_aligned),
            "cb_a on slab 0",
        );
        // SAFETY: 4096 writable bytes in slab 0.
        unsafe { std::ptr::write_bytes(pa, 0xC3, 4096) };

        // Fill remaining 3 slices of slab 0, roll over to slab 1 with cb_c (kept MAPPED so
        // slab 1 cannot be recycled), then fill slab 1's remaining 3 slices with cb_b.
        for _ in 0..3 {
            let pb = expect_mapped(
                r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
                "cb_b fills slab 0",
            );
            // SAFETY: 4096 writable bytes in slab.
            unsafe { std::ptr::write_bytes(pb, 0x55, 4096) };
            assert!(r.unmap_dyncb(cb_b));
        }
        let pc = expect_mapped(
            r.map_dyncb(cb_c, true, &[], Mapping::host_page_aligned),
            "cb_c opens slab 1",
        );
        // SAFETY: 4096 writable bytes in slab 1.
        unsafe { std::ptr::write_bytes(pc, 0x77, 4096) };
        // Slab 1 now holds cb_c (slice 0) + relocated cb_b (slice 1); 2 more slices fill it.
        for _ in 0..2 {
            let pb = expect_mapped(
                r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
                "cb_b fills slab 1",
            );
            // SAFETY: 4096 writable bytes in slab 1.
            unsafe { std::ptr::write_bytes(pb, 0x55, 4096) };
            assert!(r.unmap_dyncb(cb_b));
        }
        // Now unmap cb_a while slab 1 is full -> relocation fails, so cb_a remains pinned on
        // slab 0 (`pinned == 1, mapped == 0`), while slab 1 has `mapped == 1`.
        assert!(r.unmap_dyncb(cb_a));
        assert!(r.is_dyncb(cb_a));

        // Next discard of cb_b hits exhaustion (max_slabs == 2): slab 1 is mapped so
        // pick_wait_victim MUST pick slab 0 and call `materialize(cb_a)`!
        let pb = expect_mapped(
            r.map_dyncb(cb_b, true, &[], Mapping::host_page_aligned),
            "exhaustion recycles slab 0 after materializing cb_a",
        );
        // SAFETY: 4096 writable bytes in recycled slab 0.
        unsafe { std::ptr::write_bytes(pb, 0x66, 4096) };
        assert!(r.unmap_dyncb(cb_b));
        assert!(r.unmap_dyncb(cb_c));
        assert!(
            !r.is_dyncb(cb_a),
            "exhaustion victim must have materialized cb_a"
        );
        r.flush();
        take(&log);

        // Now Map(cb_a, WRITE_NO_OVERWRITE) must get SyncShadow(0xC3 * 4096)!
        match r.map_dyncb(cb_a, false, &com_shadow_a, Mapping::host_page_aligned) {
            MapResult::SyncShadow(bytes) => {
                assert_eq!(bytes.len(), 4096);
                assert!(bytes.iter().all(|&b| b == 0xC3));
                com_shadow_a.copy_from_slice(&bytes);
            }
            other => panic!("expected SyncShadow after exhaustion materialize, got {other:?}"),
        }
        com_shadow_a[100..200].fill(0xD4);
        r.update_buffer(cb_a, 0, &com_shadow_a);
        r.flush();
        let recs = take(&log);
        let uploaded = recs
            .iter()
            .find_map(|rec| {
                matches!(rec.any(), Any::Core(Cmd::UpdateSubresource { id, .. }) if id == cb_a)
                    .then(|| rec.data.clone())
                    .flatten()
            })
            .expect("Unmap after exhaustion materialize must upload full buffer");
        let mut expected = vec![0xC3u8; 4096];
        expected[100..200].fill(0xD4);
        assert_eq!(uploaded, expected);
    }
}

/// (D9) `retire2::Kind::Dyn` accounting adds slab bytes on creation and subtracts them cleanly
/// when slabs drop (no ledger leak across device lifetimes).
#[test]
fn dyncb_t9_retire2_dyn_accounting_returns_to_zero_on_drop() {
    let _g = DynCbGuard::set(true);
    crate::retire2::test_dyn_track_start();
    {
        let (mut r, _log, _completed) = recorder_manual_fence(41);
        r.configure_dyncb_for_test(16 << 10, 4);
        let cb = r.create_buffer(dyn_cb_desc(4096), None);
        // 5 discards allocate 2 × 16 KiB slabs (4 slices per slab; fence incomplete so no reuse).
        for _ in 0..5 {
            let p = expect_mapped(
                r.map_dyncb(cb, true, &[], Mapping::host_page_aligned),
                "allocate across two slabs",
            );
            // SAFETY: 4096 writable bytes in slab.
            unsafe { std::ptr::write_bytes(p, 1, 4096) };
            assert!(r.unmap_dyncb(cb));
        }
        assert_eq!(
            crate::retire2::test_dyn_track_get(),
            2 * (16 << 10),
            "two 16 KiB slabs must be accounted in retire2::Kind::Dyn"
        );
    }
    assert_eq!(
        crate::retire2::test_dyn_track_stop(),
        0,
        "dropping Recorder must subtract every slab from retire2::Kind::Dyn"
    );
}

/// (D10) `Recorder::disable_dyncb()` keeps the dynamic CB ring off even when the switch is on
/// and consumer minor >= 41 (used by providers such as `vmmate-d3d-ndll`).
#[test]
fn dyncb_t10_disable_dyncb_keeps_buffers_off_ring() {
    let _g = DynCbGuard::set(true);
    let (mut r, _log) = recorder_v(41);
    assert!(r.dyncb_active());
    r.disable_dyncb();
    assert!(!r.dyncb_active());
    let cb = r.create_buffer(dyn_cb_desc(256), None);
    assert!(!r.is_dyncb(cb));
    assert!(r.is_inline(cb));
}
