use super::*;
use std::sync::atomic::AtomicU64;

static KICKS: AtomicU64 = AtomicU64::new(0);
static ASYNC: AtomicU64 = AtomicU64::new(0);
static DETACHED: AtomicU64 = AtomicU64::new(0);
/// The tests that use the process's retired queue run one at a time.
static RETIRED_TESTS: Mutex<()> = Mutex::new(());

unsafe extern "C" fn kick(h: u64) {
    KICKS.fetch_add(h, Ordering::Relaxed);
}
unsafe extern "C" fn kick_async(h: u64) {
    ASYNC.fetch_add(h, Ordering::Relaxed);
}
unsafe extern "C" fn wait(_h: u64, v: u64, _ms: u32) -> u64 {
    v
}
unsafe extern "C" fn detach(h: u64) {
    DETACHED.fetch_add(h, Ordering::Relaxed);
}

fn fns() -> Fns {
    Fns {
        kick,
        kick_async,
        wait,
        detach,
    }
}

fn gpu(ring: &Mapping, heap: &Mapping, handle: u64) -> Gpu {
    Gpu {
        ring: 0x1000_0000,
        ring_len: ring.len() as u32,
        heap: 0x2000_0000,
        heap_len: heap.len() as u32,
        ring_host: ring.as_ptr() as u64,
        heap_host: heap.as_ptr() as u64,
        handle,
        flags: gpu_flags::ASYNC,
    }
}

#[test]
fn a_bound_device_adopts_the_initialized_ring_and_kicks_its_handle() {
    let _one = RETIRED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let ring = Mapping::host(vmmate_gpucmd::ring::ring_bytes(1 << 16)).unwrap();
    let heap = Mapping::host(1 << 20).unwrap();
    // SAFETY: fresh host memory, nobody attached.
    unsafe { vmmate_gpucmd::ring::init(ring.as_ptr(), ring.len()).unwrap() };
    let lib = MacLib(fns());
    let g = gpu(&ring, &heap, 7);
    let dev = lib.bind(&g).unwrap().expect("a device executor");
    assert_eq!(dev.wait_handle(), 7);
    assert!(dev.real());
    let mut r = dev.recorder().expect("adopts the ring");
    let before = KICKS.load(Ordering::Relaxed);
    r.flush();
    assert!(KICKS.load(Ordering::Relaxed) >= before);
    drop(r);
    let o = dev.owned().expect("owns the attachment");
    let d = DETACHED.load(Ordering::Relaxed);
    drop(o);
    assert_eq!(DETACHED.load(Ordering::Relaxed), d + 7, "drop detaches");
    let mut got = take_retired();
    while !got.contains(&(0x1000_0000, 0x2000_0000)) {
        assert!(!got.is_empty(), "the regions were retired");
        got = take_retired();
    }
}

#[test]
fn binding_needs_an_asynchronous_attachment() {
    let ring = Mapping::host(vmmate_gpucmd::ring::ring_bytes(1 << 16)).unwrap();
    let heap = Mapping::host(1 << 20).unwrap();
    let lib = MacLib(fns());
    assert!(lib.bind(&gpu(&ring, &heap, 0)).is_err(), "no handle");
    let mut g = gpu(&ring, &heap, 3);
    g.flags = 0;
    assert!(
        lib.bind(&g).is_err(),
        "a synchronous executor would drain on the PE side"
    );
    assert!(
        Drain.bind(&g).unwrap().is_none(),
        "the drain serves every device"
    );
}

#[test]
fn a_present_kick_waits_for_the_call_end_and_falls_back_natively() {
    assert!(take_kick(crate::calltls::CallTls::here()).is_none());
    defer_kick(5, 0x10042, kick_async);
    let k = take_kick(crate::calltls::CallTls::here()).expect("held");
    assert_eq!((k.handle, k.hwnd), (5, 0x10042));
    assert!(take_kick(crate::calltls::CallTls::here()).is_none());
    defer_kick(5, 1, kick_async);
    let a = ASYNC.load(Ordering::Relaxed);
    let u = kicks_unplaced();
    defer_kick(6, 2, kick_async);
    assert_eq!(
        ASYNC.load(Ordering::Relaxed),
        a + 5,
        "an older held kick goes out first"
    );
    assert_eq!(kicks_unplaced(), u + 1);
    take_kick(crate::calltls::CallTls::here()).unwrap().native();
    assert_eq!(ASYNC.load(Ordering::Relaxed), a + 11);
}

#[test]
fn retired_pairs_go_out_two_at_a_time_and_come_back_in_front() {
    let _one = RETIRED_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    let mine = [
        (0x3000_0000, 0x3100_0000),
        (0x3200_0000, 0x3300_0000),
        (0x3400_0000, 0x3500_0000),
    ];
    for (r, h) in mine {
        retire(r, h);
    }
    let mut seen = Vec::new();
    loop {
        let got = take_retired();
        assert!(got.len() <= 2);
        if got.is_empty() {
            break;
        }
        if got.contains(&mine[0]) {
            unretire(&got);
            let again = take_retired();
            assert_eq!(again, got, "put back in front, in order");
        }
        seen.extend(got);
    }
    for m in mine {
        assert!(seen.contains(&m));
    }
}

#[test]
fn ndll_recorder_disables_dyncb_ring() {
    let mut r = Drain.recorder().expect("drain recorder");
    assert!(
        !r.dyncb_active(),
        "vmmate-d3d-ndll must keep dyncb_active() disabled"
    );
    let cb = r.create_buffer(
        vmmate_gpucmd::cmd::BufferDesc {
            size: 256,
            bind_flags: 4,
            usage: 2,
            cpu_access: 0x10000,
            ..Default::default()
        },
        None,
    );
    assert!(!r.is_dyncb(cb));
}
