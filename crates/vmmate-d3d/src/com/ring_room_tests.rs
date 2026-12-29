//! `VMMATE_RING_SPACE_WAIT` unset: a face without a reserve (`None`, the switch's only state then)
//! records exactly as `rec` does: `ring_room` takes no lock and waits for nothing, and
//! `rec_staged` runs the create in one lock scope with no heap check, even on a recorder whose
//! own switch and reserve are set (only the face's handle decides).

use std::sync::{Arc, Mutex};

use super::{Gpu, rec_staged, ring_room};
use crate::recorder::{Async, Mapping, Recorder};

#[test]
fn without_a_reserve_ring_room_and_rec_staged_are_rec() {
    let ring = Mapping::host(vmmate_gpucmd::ring::ring_bytes(
        crate::recorder::RING_CAPACITY,
    ));
    let mut r = Recorder::new(ring.expect("ring"), Mapping::host(64 << 10).expect("heap"))
        .expect("recorder");
    r.set_async(Async {
        kick: Box::new(|_| {}),
        wait: Box::new(|_, _| 0),
    });
    r.set_ring_space_wait(true);
    r.set_ring_reserve(Arc::new(|_, _| {
        panic!("no wait without the face's reserve")
    }));
    // seven 8 KiB creates fill the 64 KiB heap: a heap check would count and fence it
    for i in 0..7u8 {
        r.create_buffer(
            vmmate_gpucmd::cmd::BufferDesc {
                size: 8 << 10,
                ..Default::default()
            },
            Some(&[i; 8 << 10]),
        );
    }
    let gpu: Gpu = Arc::new(Mutex::new(r));
    {
        // a ring_room that took the lock would block on this guard
        let _held = gpu.lock().unwrap();
        ring_room(&gpu, None, usize::MAX);
    }
    let mut runs = 0;
    let id = rec_staged(&gpu, None, usize::MAX, 8 << 10, |r| {
        runs += 1;
        r.alloc_id()
    });
    assert_eq!((id, runs), (Some(8), 1));
    let st = gpu.lock().unwrap().stats();
    assert_eq!(
        (st.fence, st.heap_full_waits),
        (0, 0),
        "no heap check, no fence"
    );
}
