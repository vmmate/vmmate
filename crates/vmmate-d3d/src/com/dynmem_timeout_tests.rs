//! A dynamic buffer's WRITE_DISCARD (D3D11 `DynMem`) and D3DLOCK_DISCARD (D3D9 `DynMem`) when every\
//! region is still read by queued draws and the fence wait gives up (an executor that never\
//! completes a fence): the app must get a region no queued draw reads, never a busy one.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use vmmate_gpucmd::Consumer;

use super::{DYN_MIN, DYN_VERSIONS, DynMem, Gpu};
use crate::recorder::{Async, Recorder};

/// A recorder whose executor never completes a fence: every wait gives up (`gone`: the wait
/// hook reports the executor gone, `u64::MAX`; else the timeout's last completed fence, 0).
fn stalled_gpu(gone: bool) -> (Gpu, Consumer) {
    let mut r = Recorder::new_host().expect("recorder");
    let (base, len) = r.ring_memory();
    // SAFETY: the consumer is returned beside the recorder and dropped first by the caller.
    let c = unsafe { Consumer::attach(base, len) }.expect("consumer");
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(move |_, _| if gone { u64::MAX } else { 0 }),
    });
    (Arc::new(Mutex::new(r)), c)
}

/// Waits time out.
fn lost_gpu() -> (Gpu, Consumer) {
    stalled_gpu(false)
}

fn dm_of(gpu: &Gpu, len: usize) -> DynMem {
    DynMem {
        gpu: gpu.clone(),
        id: 1,
        len,
        versions: Vec::new(),
        cur: None,
        sent: None,
        pooled: None,
    }
}

#[test]
fn a_d3d11_discard_after_a_timed_out_fence_wait_never_reuses_a_busy_region() {
    let (gpu, _c) = lost_gpu();
    let mut dm = DynMem {
        gpu: gpu.clone(),
        id: 1,
        len: DYN_MIN as usize,
        versions: Vec::new(),
        cur: None,
        sent: None,
        pooled: None,
    };
    let mut seen = HashSet::new();
    {
        let mut r = gpu.lock().unwrap();
        for i in 0..DYN_VERSIONS * 3 {
            let p = dm.map(&mut r, true, &[]).expect("a region");
            assert!(
                seen.insert(p as usize),
                "map {i}: a region queued draws still read was handed out again (completed fence {})",
                r.completed_fence()
            );
            dm.unmap(&mut r, 1);
        }
    }
    assert_eq!(
        dm.versions.len(),
        DYN_VERSIONS * 3,
        "one new region per failed wait"
    );
}

#[test]
fn a_d3d11_splice_discard_after_a_timed_out_fence_wait_never_reuses_a_busy_region() {
    let (gpu, _c) = lost_gpu();
    let mut dm = DynMem {
        gpu: gpu.clone(),
        id: 1,
        len: DYN_MIN as usize,
        versions: Vec::new(),
        cur: None,
        sent: None,
        pooled: None,
    };
    let mut seen = HashSet::new();
    {
        let mut r = gpu.lock().unwrap();
        for i in 0..super::DYN_VERSIONS_SPLICE * 2 {
            let p = dm.map_nowait(&mut r, true, &[]).expect("a region");
            assert!(
                seen.insert(p as usize),
                "map {i}: a region queued draws still read was handed out again"
            );
            dm.unmap(&mut r, 1);
            r.flush();
        }
    }
}

#[test]
fn a_d3d9_discard_after_a_timed_out_fence_wait_never_reuses_a_busy_region() {
    use crate::d3d9::core::DynMem;
    let (gpu, _c) = lost_gpu();
    let mut r = gpu.lock().unwrap();
    let mut dm = DynMem::new(DYN_MIN as usize);
    let mut seen = HashSet::new();
    for after in [false, true] {
        for i in 0..16 {
            let p = if after {
                dm.map_after(&mut r, true)
            } else {
                dm.map(&mut r, true)
            }
            .expect("a region");
            assert!(
                seen.insert(p as usize),
                "after={after} map {i}: a region queued draws still read was handed out again"
            );
            dm.publish(&mut r, 1);
        }
    }
}

#[test]
fn a_d3d9_plain_lock_after_a_timed_out_fence_wait_copies_to_a_new_region() {
    use crate::d3d9::core::DynMem;
    let (gpu, _c) = lost_gpu();
    let mut r = gpu.lock().unwrap();
    let mut dm = DynMem::new(DYN_MIN as usize);
    let p0 = dm.map(&mut r, true).expect("a region");
    dm.publish(&mut r, 1);
    // SAFETY: the region is DYN_MIN bytes.
    unsafe { std::ptr::write_bytes(p0, 0x5a, 64) };
    dm.wrote(0, 64);
    let f = r.work_fence();
    let (p1, new) = dm.fork(&r, f, 1).expect("a new region");
    assert!(new);
    assert_ne!(p0, p1, "the GPU keeps reading the old region");
    // SAFETY: both regions are DYN_MIN bytes.
    let (a, b) = unsafe {
        (
            std::slice::from_raw_parts(p0, 64),
            std::slice::from_raw_parts(p1, 64),
        )
    };
    assert_eq!(a, b, "the app's bytes came along");
}

#[test]
fn a_d3d11_discard_during_a_stall_stays_bounded() {
    for broken in [false, true] {
        let (gpu, _c) = lost_gpu();
        let mut dm = DynMem {
            gpu: gpu.clone(),
            id: 1,
            len: DYN_MIN as usize,
            versions: Vec::new(),
            cur: None,
            sent: None,
            pooled: None,
        };
        {
            let mut r = gpu.lock().unwrap();
            if broken {
                r.break_stream();
            }
            for _ in 0..400 {
                dm.map(&mut r, true, &[]).expect("a region");
                dm.unmap(&mut r, 1);
            }
        }
        assert!(
            dm.versions.len() <= 4 * super::DYN_VERSIONS_SPLICE,
            "broken={broken}: {} regions",
            dm.versions.len()
        );
    }
}

#[test]
fn f3_a_d3d11_discard_after_a_timed_out_wait_never_reuses_a_busy_region() {
    let (gpu, _c) = lost_gpu();
    let mut dm = DynMem {
        gpu: gpu.clone(),
        id: 1,
        len: DYN_MIN as usize,
        versions: Vec::new(),
        cur: None,
        sent: None,
        pooled: None,
    };
    let mut seen = HashSet::new();
    let mut r = gpu.lock().unwrap();
    r.set_unlocked_wait(Some(Arc::new(|_, _| u64::MAX)));
    r.begin_unlocked();
    for i in 0..DYN_VERSIONS * 2 {
        let p = dm.map(&mut r, true, &[]).expect("a region");
        assert!(seen.insert(p as usize), "map {i}: a busy region again");
        dm.unmap(&mut r, 1);
    }
    let _ = r.end_unlocked();
}

/// The executor is gone (`magic_gpu_wait` returns `u64::MAX`): waits fail at once for good, so
/// busy regions are reused as before, not piled up.
#[test]
fn a_d3d11_discard_with_the_executor_gone_stays_bounded() {
    let (gpu, _c) = stalled_gpu(true);
    let mut dm = dm_of(&gpu, DYN_MIN as usize);
    {
        let mut r = gpu.lock().unwrap();
        for _ in 0..400 {
            dm.map(&mut r, true, &[]).expect("a region");
            dm.unmap(&mut r, 1);
        }
    }
    assert!(
        dm.versions.len() <= DYN_VERSIONS + 1,
        "{} regions",
        dm.versions.len()
    );
}

/// The regions made after timeouts are capped by bytes too: a big buffer makes few.
#[test]
fn a_d3d11_big_buffer_makes_few_regions_after_timeouts() {
    let (gpu, _c) = lost_gpu();
    let len = 16 << 20;
    let mut dm = dm_of(&gpu, len);
    {
        let mut r = gpu.lock().unwrap();
        for _ in 0..200 {
            dm.map(&mut r, true, &[]).expect("a region");
            dm.unmap(&mut r, 1);
        }
    }
    assert!(
        dm.versions.len() * len <= 256 << 20,
        "{} regions of 16 MiB",
        dm.versions.len()
    );
}
