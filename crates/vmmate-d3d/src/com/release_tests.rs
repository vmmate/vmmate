//! Reference counting under concurrency (Windows target; run under Wine with
//! scripts/d3d-wine-tests.sh): the device's and context's Release hooks against
//! releases on other threads (the last reference freed exactly once, no use after
//! free), bound objects released from several threads at once (each release counted
//! once, over-releases ignored), and the multithread lock.

use super::*;
use std::sync::Barrier;

/// Test hook: when armed, the next context Release that declines stops after the device's
/// context lock, says so (`PAUSE_ENTERED`) and waits until the test lets it go
/// (`PAUSE_RELEASE`, at most 5 s): the window a device release on another thread decides in.
static PAUSE_ARMED: AtomicBool = AtomicBool::new(false);
static PAUSE_ENTERED: AtomicBool = AtomicBool::new(false);
static PAUSE_RELEASE: AtomicBool = AtomicBool::new(false);

pub(super) fn pause_after_context_decline() {
    if !PAUSE_ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    PAUSE_ENTERED.store(true, Ordering::SeqCst);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !PAUSE_RELEASE.load(Ordering::SeqCst) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Test hook: when armed, the next device nudge stops after taking its device reference
/// (GetDevice) and before its precheck, says so and waits until the test lets it go (at
/// most 5 s): the window a device release on another thread decides in while the nudge's
/// reference is held.
static NUDGE_ARMED: AtomicBool = AtomicBool::new(false);
static NUDGE_ENTERED: AtomicBool = AtomicBool::new(false);
static NUDGE_RELEASE: AtomicBool = AtomicBool::new(false);

pub(super) fn pause_in_nudge() {
    if !NUDGE_ARMED.swap(false, Ordering::SeqCst) {
        return;
    }
    NUDGE_ENTERED.store(true, Ordering::SeqCst);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !NUDGE_RELEASE.load(Ordering::SeqCst) && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// A hook point that, when armed, says it was reached and waits until the test lets it
/// go (at most 5 s).
struct Hook {
    armed: AtomicBool,
    entered: AtomicBool,
    release: AtomicBool,
}

impl Hook {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            release: AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        self.entered.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
    }

    fn reached(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.store(true, Ordering::SeqCst);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.release.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn wait_entered(&self, what: &str) {
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !self.entered.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "{what} never paused");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    fn go(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.release.store(true, Ordering::SeqCst);
    }
}

// The hooks are process-wide: a hook armed by one test would pause another's release, so
// every test here holds `test_devices::exclusive` (the other device tests share it).

/// An app Release of an object the context does not hold, after its check and before its
/// decrement.
static UNTALLIED_RELEASE: Hook = Hook::new();

pub(super) fn pause_before_untallied_release() {
    UNTALLIED_RELEASE.reached();
}

/// An app Release of an object's last reference, after the tally's lock (marked dying)
/// and before its decrement.
static LAST_RELEASE: Hook = Hook::new();

pub(super) fn pause_before_last_release() {
    LAST_RELEASE.reached();
}

/// A nudge with its keep-alive reference on the bound object, before giving it back.
static GIVE_BACK: Hook = Hook::new();
/// The context's release of a slot's reference, under the tally's lock, after its count
/// check and before its decrement.
static CONTEXT_REF_RELEASE: Hook = Hook::new();

pub(super) fn pause_before_give_back() {
    GIVE_BACK.reached();
}

pub(super) fn pause_in_context_ref_release() {
    CONTEXT_REF_RELEASE.reached();
}

/// The context's AddRef of a bindable object it binds, under the tally's lock, before the
/// tally's increment.
static HOLD_ADD_REF: Hook = Hook::new();

pub(super) fn pause_after_hold_add_ref() {
    HOLD_ADD_REF.reached();
}

/// A batched unbind after the tally's lock, before it gives back the last references.
static DEFERRED_RELEASE: Hook = Hook::new();

pub(super) fn pause_before_deferred_release() {
    DEFERRED_RELEASE.reached();
}

/// A batched unbind's last-reference release done, before its fallback clear of the mark.
static DEFERRED_CLEAR: Hook = Hook::new();

pub(super) fn pause_after_deferred_release() {
    DEFERRED_CLEAR.reached();
}

/// A nudge's last keep-alive reference marked and after the tally's lock, before its release.
static NUDGE_LAST_GIVE_BACK: Hook = Hook::new();

pub(super) fn pause_before_nudge_last_give_back() {
    NUDGE_LAST_GIVE_BACK.reached();
}

/// Lets paused hooks go whatever way the test ends.
struct HooksReset;

impl Drop for HooksReset {
    fn drop(&mut self) {
        NUDGE_LAST_GIVE_BACK.go();
        DEFERRED_CLEAR.go();
        HOLD_ADD_REF.go();
        DEFERRED_RELEASE.go();
        GIVE_BACK.go();
        CONTEXT_REF_RELEASE.go();
        UNTALLIED_RELEASE.go();
        LAST_RELEASE.go();
    }
}

/// Disarms the nudge hook and lets a paused nudge go whatever way the test ends.
struct NudgeReset;

impl Drop for NudgeReset {
    fn drop(&mut self) {
        NUDGE_ARMED.store(false, Ordering::SeqCst);
        NUDGE_RELEASE.store(true, Ordering::SeqCst);
    }
}

/// Disarms the hook and lets a paused release go whatever way the test ends.
struct PauseReset;

impl Drop for PauseReset {
    fn drop(&mut self) {
        PAUSE_ARMED.store(false, Ordering::SeqCst);
        PAUSE_RELEASE.store(true, Ordering::SeqCst);
    }
}

pub(super) fn device() -> (ID3D11Device, ID3D11DeviceContext) {
    let mut d = std::ptr::null_mut();
    let mut c = std::ptr::null_mut();
    // SAFETY: out pointers for the device and its context.
    let hr = unsafe {
        D3D11CreateDevice(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            std::ptr::null(),
            0,
            7,
            &mut d,
            std::ptr::null_mut(),
            &mut c,
        )
    };
    assert!(hr.is_ok(), "D3D11CreateDevice: {hr:?}");
    // SAFETY: references returned by D3D11CreateDevice.
    unsafe { (ID3D11Device::from_raw(d), ID3D11DeviceContext::from_raw(c)) }
}

/// Release through the interface pointer's own vtable (the hooked slot).
///
/// # Safety
/// `p` holds a reference of the caller's.
pub(super) unsafe fn release(p: usize) -> u32 {
    let p = p as *mut c_void;
    // SAFETY: per the contract.
    unsafe {
        let u = IUnknown::from_raw_borrowed(&p).expect("non-null");
        (Interface::vtable(u).Release)(p)
    }
}

/// AddRef through the interface pointer's own vtable.
///
/// # Safety
/// `p` is a live interface pointer.
unsafe fn add_ref(p: usize) -> u32 {
    let p = p as *mut c_void;
    // SAFETY: per the contract.
    unsafe {
        let u = IUnknown::from_raw_borrowed(&p).expect("non-null");
        (Interface::vtable(u).AddRef)(p)
    }
}

/// The app's last references to a device, released on several threads at once through
/// its different interfaces (hooked and not): exactly one Release reports 0 and nothing
/// is touched after it frees the device.
#[test]
fn last_device_references_released_concurrently() {
    let _devices = crate::com::test_devices::exclusive();
    const THREADS: usize = 6;
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for _ in 0..8 {
        // a device is a Metal executor: a few, paced, not a burst (GPU driver load)
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dev, ctx) = device();
        let mut ptrs: Vec<usize> = Vec::new();
        for i in 0..THREADS {
            let p = match i % 3 {
                0 => dev.clone().into_raw(),
                1 => dev.cast::<IDXGIDevice>().unwrap().into_raw(),
                _ => dev.cast::<IUnknown>().unwrap().into_raw(),
            };
            ptrs.push(p as usize);
        }
        ptrs.push(ctx.into_raw() as usize);
        drop(dev);
        let go = Arc::new(Barrier::new(ptrs.len()));
        let zeros: usize = ptrs
            .into_iter()
            .map(|p| {
                let go = go.clone();
                std::thread::spawn(move || {
                    go.wait();
                    // SAFETY: each thread gives back the one reference it was handed.
                    usize::from(unsafe { release(p) } == 0)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().expect("no panic"))
            .sum();
        // the app-visible count reaches 0 once: on the release that frees both
        assert_eq!(zeros, 1, "releases that saw the last reference");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// AddRef and Release of a device and its context hammered from several threads while
/// the app keeps its references: counts come back to where they were.
#[test]
fn device_and_context_counts_survive_contention() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, ctx) = device();
    let (d, c) = (dev.as_raw() as usize, ctx.as_raw() as usize);
    let go = Arc::new(Barrier::new(4));
    let ts: Vec<_> = (0..4)
        .map(|i| {
            let go = go.clone();
            std::thread::spawn(move || {
                go.wait();
                for _ in 0..20_000 {
                    let p = if i % 2 == 0 { d } else { c };
                    // SAFETY: the main thread's references keep both alive.
                    unsafe {
                        add_ref(p);
                        release(p);
                    }
                }
            })
        })
        .collect();
    for t in ts {
        t.join().expect("no panic");
    }
    // SAFETY: AddRef/Release pair on a live device.
    let n = unsafe {
        add_ref(d);
        release(d)
    };
    // the device's and the context's: D3D11 counts the app's references on the
    // immediate context on its device
    assert_eq!(n, 2, "the app's device and context references");
    drop(ctx);
    drop(dev);
}

/// A bound buffer's app references released from several threads at once: every
/// release is counted exactly once (the reported counts are all different), the
/// context's reference keeps the buffer, and over-releases on several threads at once
/// are all ignored.
#[test]
fn bound_object_released_concurrently() {
    let _devices = crate::com::test_devices::exclusive();
    const THREADS: u32 = 8;
    let (dev, ctx) = device();
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
        ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
    }
    let p = b.unwrap().into_raw() as usize;
    for _ in 1..THREADS {
        // SAFETY: a live buffer.
        unsafe { add_ref(p) };
    }
    let run = |p: usize| -> Vec<u32> {
        let go = Arc::new(Barrier::new(THREADS as usize));
        let ts: Vec<_> = (0..THREADS)
            .map(|_| {
                let go = go.clone();
                std::thread::spawn(move || {
                    go.wait();
                    // SAFETY: the context's reference keeps the buffer.
                    unsafe { release(p) }
                })
            })
            .collect();
        let mut v: Vec<u32> = ts
            .into_iter()
            .map(|t| t.join().expect("no panic"))
            .collect();
        v.sort_unstable();
        v
    };
    assert_eq!(
        run(p),
        (0..THREADS).collect::<Vec<_>>(),
        "each release once"
    );
    assert_eq!(run(p), vec![0; THREADS as usize], "over-releases ignored");
    // still alive: the context's binding
    let mut got = [None];
    // SAFETY: plain COM call.
    unsafe { ctx.VSGetConstantBuffers(0, Some(&mut got)) };
    assert_eq!(got[0].as_ref().map(|g| g.as_raw() as usize), Some(p));
    drop(got);
    // SAFETY: plain COM call; unbinding frees the buffer.
    unsafe { ctx.VSSetConstantBuffers(0, Some(&[None])) };
    drop(ctx);
    drop(dev);
}

/// ID3D11Multithread: Enter excludes the context's methods on other threads while
/// protection is on, recursively, until the matching Leave.
#[test]
fn multithread_enter_excludes_context_calls() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, ctx) = device();
    let mt: ID3D11Multithread = ctx.cast().unwrap();
    // SAFETY: plain COM calls.
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
        mt.Enter();
        mt.Enter();
    }
    let done = Arc::new(AtomicBool::new(false));
    let (c, d2) = (ctx.as_raw() as usize, done.clone());
    let t = std::thread::spawn(move || {
        let p = c as *mut c_void;
        // SAFETY: the main thread's reference keeps the context.
        let cx = unsafe { ID3D11DeviceContext::from_raw_borrowed(&p) }.unwrap();
        // SAFETY: plain COM call.
        unsafe { cx.ClearState() };
        d2.store(true, Ordering::SeqCst);
    });
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(
        !done.load(Ordering::SeqCst),
        "ran inside another thread's Enter"
    );
    // SAFETY: plain COM call.
    unsafe { mt.Leave() };
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(!done.load(Ordering::SeqCst), "one Leave of two let it in");
    // SAFETY: plain COM call.
    unsafe { mt.Leave() };
    t.join().expect("no panic");
    assert!(done.load(Ordering::SeqCst));
    drop(mt);
    drop(ctx);
    drop(dev);
}

/// Device and context references released on several threads at once while the app
/// keeps one context reference: both stay alive and usable, nothing reports 0, and the
/// last context release then frees both.
#[test]
fn device_and_context_released_concurrently_while_the_app_holds_the_context() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_millis(20));
        let (dev, ctx) = device();
        let mut ptrs: Vec<usize> = Vec::new();
        for _ in 0..3 {
            ptrs.push(dev.clone().into_raw() as usize);
            ptrs.push(ctx.clone().into_raw() as usize);
        }
        drop(dev);
        let kept = ctx.into_raw() as usize;
        let go = Arc::new(Barrier::new(ptrs.len()));
        let zeros: usize = ptrs
            .into_iter()
            .map(|p| {
                let go = go.clone();
                std::thread::spawn(move || {
                    go.wait();
                    // SAFETY: each thread gives back the one reference it was handed.
                    usize::from(unsafe { release(p) } == 0)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|t| t.join().expect("no panic"))
            .sum();
        assert_eq!(zeros, 0, "the app still holds the context");
        let p = kept as *mut c_void;
        // SAFETY: the reference kept above.
        let cx = unsafe { ID3D11DeviceContext::from_raw_borrowed(&p) }.unwrap();
        // SAFETY: plain COM calls on a live context and its device.
        unsafe {
            cx.ClearState();
            let d = cx.GetDevice().expect("the device lives");
            drop(d);
        }
        // SAFETY: the last reference.
        assert_eq!(unsafe { release(kept) }, 0, "the last reference");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A device release on another thread while this one holds the multithread lock
/// (Enter): it does not wait for Leave (releases do not take that lock).
#[test]
fn device_release_while_another_thread_is_entered() {
    let _devices = crate::com::test_devices::exclusive();
    let (dev, ctx) = device();
    let mt: ID3D11Multithread = ctx.cast().unwrap();
    // SAFETY: plain COM calls.
    unsafe {
        let _ = mt.SetMultithreadProtected(true);
        mt.Enter();
    }
    let extra = dev.clone().into_raw() as usize;
    let (tx, rx) = std::sync::mpsc::channel();
    let t = std::thread::spawn(move || {
        // SAFETY: the reference handed over.
        let n = unsafe { release(extra) };
        let _ = tx.send(n);
    });
    let n = rx
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the release did not wait for Leave");
    assert!(n >= 1);
    t.join().expect("no panic");
    // SAFETY: plain COM call.
    unsafe { mt.Leave() };
    drop(mt);
    drop(ctx);
    drop(dev);
}

/// The app's last context and device references released on two threads, the device's
/// while the context release is between its decision (declined: the device still had its
/// app reference) and its return: exactly one of them reports 0 and both are freed. Fails
/// with the context release's own reference given back after the lock (2026-10-18 race).
#[test]
fn last_context_and_device_releases_race_deterministically() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = PauseReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let c = ctx.into_raw() as usize;
        let d = dev.into_raw() as usize;
        PAUSE_ENTERED.store(false, Ordering::SeqCst);
        PAUSE_RELEASE.store(false, Ordering::SeqCst);
        PAUSE_ARMED.store(true, Ordering::SeqCst);
        // SAFETY: the context reference handed over.
        let t = std::thread::spawn(move || unsafe { release(c) });
        // the context release declined (the device has our reference) and is in its pause
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !PAUSE_ENTERED.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < until,
                "the context release never paused"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // SAFETY: the last device reference.
        let dev_left = unsafe { release(d) };
        PAUSE_RELEASE.store(true, Ordering::SeqCst);
        let ctx_left = t.join().expect("no panic");
        assert_eq!(
            usize::from(dev_left == 0) + usize::from(ctx_left == 0),
            1,
            "one release saw the last reference (device {dev_left}, context {ctx_left})"
        );
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The app releases its last device reference while it still holds a bound object (the
/// object's device reference keeps the device app-visible: it reports 1), then that
/// object: its release was the app's last reference of anything, so the device, the
/// context and the object (which only the context still binds) all go. Before the device
/// nudge the device <-> context <-> object cycle stayed alive.
#[test]
fn releasing_a_bound_object_last_frees_the_device() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let (dev, ctx) = device();
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
        ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
    }
    drop(ctx);
    let d = dev.into_raw() as usize;
    // SAFETY: the app's last device reference.
    assert_eq!(
        unsafe { release(d) },
        1,
        "the bound buffer's device reference"
    );
    let p = b.unwrap().into_raw() as usize;
    // SAFETY: the app's last buffer reference.
    assert_eq!(unsafe { release(p) }, 0);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "the device, its context and the buffer freed"
    );
}

/// A device with two bound buffers (and its context) after the app's references go on
/// several threads at once (the device first, or with them): the device, its context and both buffers are freed
/// every time.
fn release_device_and_bound_buffers(concurrent_device: bool) {
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    // VMMATE_RELEASE_ROUNDS: more rounds for a soak (a one-in-hundreds race per round)
    let rounds = std::env::var("VMMATE_RELEASE_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20u32);
    for round in 0..rounds {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut b1, mut b2) = (None, None);
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b1)).unwrap();
            dev.CreateBuffer(&desc, None, Some(&mut b2)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b1.clone(), b2.clone()]));
        }
        drop(ctx);
        let d = dev.into_raw() as usize;
        let mut ptrs = vec![
            b1.unwrap().into_raw() as usize,
            b2.unwrap().into_raw() as usize,
        ];
        if concurrent_device {
            ptrs.push(d);
        } else {
            // SAFETY: the app's last device reference (the buffers keep it visible).
            assert_eq!(
                unsafe { release(d) },
                2,
                "the two buffers' device references"
            );
        }
        let go = Arc::new(Barrier::new(ptrs.len()));
        let ts: Vec<_> = ptrs
            .into_iter()
            .map(|p| {
                let go = go.clone();
                std::thread::spawn(move || {
                    go.wait();
                    // SAFETY: each thread gives back the one reference it was handed.
                    unsafe { release(p) }
                })
            })
            .collect();
        let left: Vec<u32> = ts
            .into_iter()
            .map(|t| t.join().expect("no panic"))
            .collect();
        // each buffer's app-visible count reaches 0 (the device's, when released with them,
        // depends on the order: 0 to 2)
        // each assertion names itself and the round (a one-off failure on 2026-10-18 was
        // cut from its log)
        assert_eq!(
            &left[..2],
            &[0, 0],
            "ASSERT buffers: the buffers' last releases (round {round}, all returns {left:?})"
        );
        if concurrent_device {
            assert!(
                left[2] <= 2,
                "ASSERT device: the device's release {} > 2 (round {round}, all returns {left:?})",
                left[2]
            );
        }
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "ASSERT live: every device freed (concurrent device: {concurrent_device})"
    );
}

/// Two bound buffers released on two threads at once after the device: two concurrent
/// nudges, each of whose GetDevice reference another decision may see.
#[test]
fn two_bound_buffers_released_concurrently_after_the_device() {
    let _devices = crate::com::test_devices::exclusive();
    release_device_and_bound_buffers(false);
}

/// The device and two bound buffers released on three threads at once: device decisions
/// and nudges interleaved.
#[test]
fn device_and_bound_buffers_released_concurrently() {
    let _devices = crate::com::test_devices::exclusive();
    release_device_and_bound_buffers(true);
}

/// `device_and_bound_buffers_released_concurrently`'s one-off failure (check.sh 2026-10-26,
/// 2026-10-18), made deterministic: the app's last reference to one of two bound buffers is
/// released on one thread, whose nudge stops after taking its device reference and before
/// giving back its keep-alive reference on the buffer; meanwhile the app's last device
/// reference goes. The buffer's keep-alive reference made it look held by the app (count
/// above the context's), so its device reference counted as the app's too and the device
/// reported 3 (the other buffer's, this one's and the nudge's). The keep-alive reference is
/// the nudge's, not the app's: the buffer is kept by the context, the device reports 2 (the
/// other buffer's and, as `a_device_release_during_a_nudge_is_decided_by_the_nudge`
/// documents, the nudge's own); then everything is freed.
#[test]
fn a_device_release_while_a_nudge_keeps_its_buffer() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut b1, mut b2) = (None, None);
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b1)).unwrap();
            dev.CreateBuffer(&desc, None, Some(&mut b2)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b1.clone(), b2.clone()]));
        }
        drop(ctx);
        let d = dev.into_raw() as usize;
        let p1 = b1.unwrap().into_raw() as usize;
        let p2 = b2.unwrap().into_raw() as usize;
        GIVE_BACK.arm();
        // SAFETY: the app's last reference to the first buffer, handed over.
        let releaser = std::thread::spawn(move || unsafe { release(p1) });
        GIVE_BACK.wait_entered("the nudge");
        // SAFETY: the app's last device reference.
        let dev_left = unsafe { release(d) };
        GIVE_BACK.go();
        assert_eq!(
            releaser.join().expect("no panic"),
            0,
            "the first buffer's count"
        );
        assert_eq!(
            dev_left, 2,
            "the device's count: the second buffer's reference and the nudge's"
        );
        // SAFETY: the app's last reference to the second buffer (its last of anything).
        assert_eq!(unsafe { release(p2) }, 0, "the second buffer's count");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// An app over-releases a bound buffer (one Release more than its references; Wine's
/// tests do) while the nudge of its last real release keeps the buffer alive: the
/// over-release is ignored like any other (it reports 0). It used to take the nudge's
/// keep-alive reference instead, and the nudge's give-back then freed the buffer the
/// context still bound (the next unbind or the context's release touched freed memory).
/// Deterministic (the give-back's pause hook); the buffer is read back through the
/// context afterwards.
#[test]
fn an_over_release_during_a_nudge_is_ignored() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
        }
        let p = b.unwrap().into_raw() as usize;
        GIVE_BACK.arm();
        // SAFETY: the app's last buffer reference, handed over (the context still binds it).
        let releaser = std::thread::spawn(move || unsafe { release(p) });
        GIVE_BACK.wait_entered("the nudge");
        // SAFETY: an over-release (the app's reference went above); the buffer is alive
        // (the context's and the nudge's references) and the hook ignores it.
        assert_eq!(unsafe { release(p) }, 0, "an over-release reports 0");
        GIVE_BACK.go();
        assert_eq!(releaser.join().expect("no panic"), 0, "the buffer's count");
        // the context still binds a live buffer
        let mut got = [None];
        // SAFETY: plain COM calls.
        unsafe {
            ctx.VSGetConstantBuffers(0, Some(&mut got));
            let g = got[0].as_ref().expect("the bound buffer");
            assert_eq!(g.as_raw() as usize, p, "the same buffer");
            let mut d = D3D11_BUFFER_DESC::default();
            g.GetDesc(&mut d);
            assert_eq!(d.ByteWidth, 256, "a live buffer");
        }
        drop(got);
        // SAFETY: plain COM call; unbinding gives back the context's (last) reference.
        unsafe { ctx.VSSetConstantBuffers(0, Some(&[None])) };
        drop(ctx);
        drop(dev);
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The app releases a bound buffer's last reference (its release nudges the device and
/// stops holding its GetDevice reference) and, meanwhile, its last device reference: that
/// device release counts the nudge's reference as the app's and declines (it reports 1);
/// the nudge then decides, exactly, and frees the device, the context and the buffer.
/// Deterministic (the nudge's pause hook); each release's return checked.
#[test]
fn a_device_release_during_a_nudge_is_decided_by_the_nudge() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = NudgeReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
        }
        drop(ctx);
        let d = dev.into_raw() as usize;
        let p = b.unwrap().into_raw() as usize;
        NUDGE_ENTERED.store(false, Ordering::SeqCst);
        NUDGE_RELEASE.store(false, Ordering::SeqCst);
        NUDGE_ARMED.store(true, Ordering::SeqCst);
        // SAFETY: the buffer reference handed over (its last: the context still binds it).
        let t = std::thread::spawn(move || unsafe { release(p) });
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !NUDGE_ENTERED.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < until, "the nudge never paused");
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // SAFETY: the app's last device reference.
        let dev_left = unsafe { release(d) };
        NUDGE_RELEASE.store(true, Ordering::SeqCst);
        let buf_left = t.join().expect("no panic");
        assert_eq!(buf_left, 0, "the buffer's app-visible count");
        assert_eq!(dev_left, 1, "the nudge's device reference still counted");
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The app's last reference to a bound buffer released on one thread (its nudge holds a
/// keep-alive reference: count = the context's + the nudge's) while another thread unbinds
/// it: the unbind checks the count (2: "others remain") under the tally's lock and, before
/// it decrements, the nudge gives its reference back. With the give-back outside the lock
/// (190f9bf) it lands in between and the unbind's decrement frees the buffer inside the
/// lock (its drop releases the device, which takes the lock again: a hang or a panic).
/// Deterministic (both pause hooks); the buffer freed once, by the give-back.
#[test]
fn a_nudge_give_back_during_an_unbind_on_another_thread() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
        }
        let p = b.unwrap().into_raw() as usize;
        GIVE_BACK.arm();
        // SAFETY: the buffer reference handed over (its last: the context still binds it).
        let releaser = std::thread::spawn(move || unsafe { release(p) });
        GIVE_BACK.wait_entered("the nudge");
        CONTEXT_REF_RELEASE.arm();
        let c = ctx.clone().into_raw() as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        let unbinder = std::thread::spawn(move || {
            let cp = c as *mut c_void;
            // SAFETY: the reference handed over.
            let cx = unsafe { ID3D11DeviceContext::from_raw(cp) };
            // SAFETY: plain COM call; unbinding gives back the context's reference.
            unsafe { cx.VSSetConstantBuffers(0, Some(&[None])) };
            drop(cx);
            let _ = tx.send(());
        });
        CONTEXT_REF_RELEASE.wait_entered("the unbind");
        // the nudge gives its reference back (with the fix: waits for the unbind's lock)
        GIVE_BACK.go();
        std::thread::sleep(std::time::Duration::from_millis(100));
        CONTEXT_REF_RELEASE.go();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the unbind finished (a buffer freed under the tally's lock hangs)");
        unbinder.join().expect("no panic");
        assert_eq!(releaser.join().expect("no panic"), 0, "the buffer's count");
        drop(ctx);
        drop(dev);
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// An app Release of an unbound buffer (one of two references) on one thread, between its
/// check and its decrement, while another thread binds the buffer, releases its own
/// reference and unbinds it: the unbind checks the count (2: "others remain") under the
/// tally's lock and, before it decrements, the first Release decrements. With that
/// decrement outside the lock (9fbe318) the unbind's frees the buffer inside the lock (a
/// hang); with it under the lock the bind waits for it, and the unbind's release is the
/// last. Deterministic on the unlocked version (both pause hooks); the hooks are let go
/// in order either way.
#[test]
fn an_unbound_release_during_a_bind_and_unbind_on_another_thread() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: plain COM calls.
        // bound once and unbound: buffers' Release slots are hooked from a type's first
        // binding on
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
            ctx.VSSetConstantBuffers(0, Some(&[None]));
        }
        let b = b.unwrap();
        let first = b.clone().into_raw() as usize;
        let second = b.into_raw() as usize;
        UNTALLIED_RELEASE.arm();
        // SAFETY: one of the two buffer references, handed over.
        let releaser = std::thread::spawn(move || unsafe { release(first) });
        UNTALLIED_RELEASE.wait_entered("the unbound release");
        CONTEXT_REF_RELEASE.arm();
        let c = ctx.clone().into_raw() as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        let binder = std::thread::spawn(move || {
            let cp = c as *mut c_void;
            // SAFETY: the context reference handed over.
            let cx = unsafe { ID3D11DeviceContext::from_raw(cp) };
            let bp = second as *mut c_void;
            // SAFETY: the other buffer reference, handed over (borrowed for the bind).
            let buf = unsafe { ID3D11Buffer::from_raw_borrowed(&bp) }.cloned();
            // SAFETY: plain COM calls; then this thread's buffer reference goes, and the
            // unbind gives back the context's.
            unsafe {
                cx.VSSetConstantBuffers(0, Some(&[buf]));
                release(second);
                cx.VSSetConstantBuffers(0, Some(&[None]));
            }
            drop(cx);
            let _ = tx.send(());
        });
        // the unlocked version: the unbind reaches its check; the locked one: the bind
        // waits for the paused release's lock
        let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while !CONTEXT_REF_RELEASE.entered.load(Ordering::SeqCst)
            && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        UNTALLIED_RELEASE.go();
        std::thread::sleep(std::time::Duration::from_millis(100));
        CONTEXT_REF_RELEASE.go();
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the bind and unbind finished (a buffer freed under the tally's lock hangs)");
        binder.join().expect("no panic");
        // not the last (the other thread's references, or the context's): the count it
        // saw depends on how far the other thread got
        assert!(
            releaser.join().expect("no panic") >= 1,
            "not the last reference"
        );
        drop(ctx);
        drop(dev);
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The app's last reference to a buffer released on one thread, between the tally's lock
/// (count 1: the last) and its decrement, while another thread gets the buffer back from a
/// view (GetResource: the view's weak reference) and releases it. Upgrading that weak
/// reference made the first release not the last; the second release's checked decrement
/// (count 2, under the lock) then freed the buffer inside the lock (a hang). The weak
/// reference of an object whose last reference is going is not upgraded (a new object
/// over the same data instead). Deterministic on the upgrading version (both pause hooks).
/// The view's weak object (`VMMATE_D3D11_VIEW_REFS` off): with it on the view keeps the
/// buffer, so the app's Release is never the last (view_refs_tests covers that path).
#[test]
fn get_resource_during_the_last_release_on_another_thread() {
    let _devices = crate::com::test_devices::exclusive();
    refs::set_view_refs_for_test(Some(false));
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for _ in 0..3 {
        let (dev, ctx) = device();
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: 256,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
            StructureByteStride: 16,
            ..Default::default()
        };
        let mut b = None;
        let mut v = None;
        // SAFETY: plain COM calls; bound once and unbound (buffers' Release slots are
        // hooked from a type's first binding on).
        unsafe {
            dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
            let b = b.as_ref().unwrap();
            dev.CreateShaderResourceView(b, None, Some(&mut v)).unwrap();
            ctx.VSSetShaderResources(0, Some(&[v.clone()]));
            ctx.VSSetShaderResources(0, Some(&[None]));
            let cb = D3D11_BUFFER_DESC {
                ByteWidth: 256,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            };
            let mut c = None;
            dev.CreateBuffer(&cb, None, Some(&mut c)).unwrap();
            ctx.VSSetConstantBuffers(0, Some(&[c]));
            ctx.VSSetConstantBuffers(0, Some(&[None]));
        }
        let view = v.unwrap();
        let p = b.unwrap().into_raw() as usize;
        LAST_RELEASE.arm();
        // SAFETY: the app's only buffer reference, handed over.
        let releaser = std::thread::spawn(move || unsafe { release(p) });
        LAST_RELEASE.wait_entered("the last release");
        UNTALLIED_RELEASE.arm();
        let vp = view.clone().into_raw() as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        let getter = std::thread::spawn(move || {
            let vp = vp as *mut c_void;
            // SAFETY: the view reference handed over.
            let view = unsafe { ID3D11ShaderResourceView::from_raw(vp) };
            // SAFETY: plain COM call; the resource reference goes through its hooked
            // Release.
            let r = unsafe { view.GetResource() }
                .expect("a resource")
                .into_raw() as usize;
            // SAFETY: the reference GetResource returned.
            unsafe { release(r) };
            drop(view);
            let _ = tx.send(());
        });
        // the upgrading version: the getter's release reaches its check (count 2); the
        // fixed one: a new object, its release the last
        let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while !UNTALLIED_RELEASE.entered.load(Ordering::SeqCst) && std::time::Instant::now() < until
        {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        LAST_RELEASE.go();
        std::thread::sleep(std::time::Duration::from_millis(100));
        UNTALLIED_RELEASE.go();
        rx.recv_timeout(std::time::Duration::from_secs(10)).expect(
            "GetResource and its release finished (a buffer freed under the tally's lock hangs)",
        );
        getter.join().expect("no panic");
        releaser.join().expect("no panic");
        drop(view);
        drop(ctx);
        drop(dev);
    }
    refs::set_view_refs_for_test(None);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A buffer (constant buffer and shader resource) whose Release slots are hooked: bound
/// once and unbound (buffers' Release slots are hooked from a type's first binding on).
fn hooked_buffer(dev: &ID3D11Device, ctx: &ID3D11DeviceContext) -> ID3D11Buffer {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 256,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_CONSTANT_BUFFER.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        ..Default::default()
    };
    let mut b = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateBuffer(&desc, None, Some(&mut b)).unwrap();
        ctx.VSSetConstantBuffers(0, Some(&[b.clone()]));
        ctx.VSSetConstantBuffers(0, Some(&[None]));
    }
    b.unwrap()
}

/// The app's last reference of a buffer released on another thread while a bind of it
/// (the app's pointer, borrowed for the call) is between the slot's AddRef and its tally:
/// the Release waits for the tally's lock and then counts the slot's reference as the
/// context's, so it reports 0 (and the device's decision is redone). With the AddRef made
/// outside the lock it reported 1, and the device leaked. Both tally modes.
#[test]
fn an_app_last_release_during_a_bind_counts_the_slots_reference() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    for batch in [false, true] {
        let (dev, ctx) = device();
        let p = hooked_buffer(&dev, &ctx).into_raw() as usize;
        HOLD_ADD_REF.arm();
        let c = ctx.clone().into_raw() as usize;
        let binder = std::thread::spawn(move || {
            refs::set_batch_for_test(Some(batch));
            // SAFETY: the context reference handed over.
            let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
            // SAFETY: the app's reference, borrowed for the call (not released here).
            let buf = std::mem::ManuallyDrop::new(Some(unsafe {
                ID3D11Buffer::from_raw(p as *mut c_void)
            }));
            // SAFETY: plain COM call.
            unsafe { cx.VSSetConstantBuffers(0, Some(std::slice::from_ref(&*buf))) };
            drop(cx);
        });
        HOLD_ADD_REF.wait_entered("the bind's AddRef");
        // SAFETY: the app's last reference, handed over.
        let releaser = std::thread::spawn(move || unsafe { release(p) });
        std::thread::sleep(std::time::Duration::from_millis(300));
        HOLD_ADD_REF.go();
        assert_eq!(
            releaser.join().expect("no panic"),
            0,
            "batch {batch}: the app's last reference"
        );
        binder.join().expect("no panic");
        drop(ctx);
        drop(dev);
    }
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// An app over-release of a buffer whose last reference a batched unbind gives back after
/// the tally's lock: the tally is gone and the count is 1 (the slot's), and
/// the Release is ignored (it does not take the last-release path, which would free the
/// buffer before the unbind's release: a use after free).
#[test]
fn an_over_release_during_a_batched_unbinds_last_release_is_ignored() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    refs::set_batch_for_test(Some(true));
    let (dev, ctx) = device();
    let b = hooked_buffer(&dev, &ctx);
    // SAFETY: plain COM call.
    unsafe { ctx.VSSetConstantBuffers(0, Some(&[Some(b.clone())])) };
    let p = b.into_raw() as usize;
    // SAFETY: the app's reference; only the slot's remains.
    assert_eq!(unsafe { release(p) }, 0);
    DEFERRED_RELEASE.arm();
    let c = ctx.clone().into_raw() as usize;
    let unbinder = std::thread::spawn(move || {
        refs::set_batch_for_test(Some(true));
        // SAFETY: the context reference handed over.
        let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
        // SAFETY: plain COM call.
        unsafe { cx.VSSetConstantBuffers(0, Some(&[None])) };
        drop(cx);
    });
    DEFERRED_RELEASE.wait_entered("the batched unbind");
    LAST_RELEASE.arm();
    // SAFETY: an over-release (the app gave its reference back above); the slot's keeps
    // the buffer.
    let over = std::thread::spawn(move || unsafe { release(p) });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let freed = LAST_RELEASE.entered.load(Ordering::SeqCst);
    LAST_RELEASE.go();
    assert!(!freed, "the over-release took the last-release path");
    assert_eq!(over.join().expect("no panic"), 0);
    DEFERRED_RELEASE.go();
    unbinder.join().expect("no panic");
    drop(ctx);
    drop(dev);
    refs::set_batch_for_test(None);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// A buffer view and its buffer, both bound and released by the app, given back in one
/// release of the context's holds (the device's last release drops the context): the
/// view's last reference goes after the tally's lock and releases the buffer then. Every
/// object is freed once (the device with them). Both tally modes.
#[test]
fn a_view_and_its_buffer_given_back_in_one_batch() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    for batch in [false, true] {
        refs::set_batch_for_test(Some(batch));
        let (dev, ctx) = device();
        let b = hooked_buffer(&dev, &ctx);
        let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_FLOAT,
            ViewDimension: D3D11_SRV_DIMENSION_BUFFER,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D11_BUFFER_SRV {
                    Anonymous1: D3D11_BUFFER_SRV_0 { FirstElement: 0 },
                    Anonymous2: D3D11_BUFFER_SRV_1 { NumElements: 64 },
                },
            },
        };
        let mut v = None;
        // SAFETY: plain COM calls.
        unsafe {
            dev.CreateShaderResourceView(&b, Some(&d), Some(&mut v))
                .unwrap();
            ctx.VSSetShaderResources(0, Some(&[v.clone()]));
            ctx.VSSetConstantBuffers(0, Some(&[Some(b.clone())]));
        }
        drop(v);
        drop(b);
        drop(ctx);
        drop(dev);
        assert_eq!(
            LIVE_DEVICES.load(Ordering::SeqCst),
            live,
            "batch {batch}: every device freed"
        );
    }
    refs::set_batch_for_test(None);
}

/// A sampler state whose last reference a batched unbind gives back after the tally's lock,
/// taken again meanwhile through the device's state cache (a weak upgrade: `refs::live`),
/// then released by the app while the unbind is between its release and its fallback clear
/// of the mark: that Release is the last and frees the sampler (with the mark cleared by
/// the unbind's own release); with the mark still set it was swallowed as an
/// over-release, and the sampler and its device leaked.
#[test]
fn a_cache_upgrade_during_a_batched_unbinds_last_release_is_the_apps() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    refs::set_batch_for_test(Some(true));
    let (dev, ctx) = device();
    let d = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        MaxLOD: f32::MAX,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        ..Default::default()
    };
    let mut s = None;
    // SAFETY: plain COM calls; bound once and unbound (the Release slot hooked), then bound.
    unsafe {
        dev.CreateSamplerState(&d, Some(&mut s)).unwrap();
        ctx.PSSetSamplers(0, Some(&[s.clone()]));
        ctx.PSSetSamplers(0, Some(&[None]));
        ctx.PSSetSamplers(0, Some(&[s.clone()]));
    }
    let first = s.unwrap().into_raw() as usize;
    // SAFETY: the app's reference; only the slot's remains.
    assert_eq!(unsafe { release(first) }, 0);
    DEFERRED_RELEASE.arm();
    DEFERRED_CLEAR.arm();
    let c = ctx.clone().into_raw() as usize;
    let unbinder = std::thread::spawn(move || {
        refs::set_batch_for_test(Some(true));
        // SAFETY: the context reference handed over.
        let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
        // SAFETY: plain COM call.
        unsafe { cx.PSSetSamplers(0, Some(&[None])) };
        drop(cx);
    });
    DEFERRED_RELEASE.wait_entered("the batched unbind");
    // the cache's upgrade in the deferred window (tally gone, count 1, marked)
    let mut again = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateSamplerState(&d, Some(&mut again)) }.unwrap();
    let again = again.unwrap();
    assert_eq!(again.as_raw() as usize, first, "the cached sampler");
    DEFERRED_RELEASE.go();
    DEFERRED_CLEAR.wait_entered("the batched unbind's release");
    LAST_RELEASE.arm();
    let p = again.into_raw() as usize;
    // SAFETY: the app's last reference (the cache's upgrade), handed over.
    let releaser = std::thread::spawn(move || unsafe { release(p) });
    std::thread::sleep(std::time::Duration::from_millis(300));
    let last = LAST_RELEASE.entered.load(Ordering::SeqCst);
    LAST_RELEASE.go();
    assert_eq!(releaser.join().expect("no panic"), 0);
    DEFERRED_CLEAR.go();
    unbinder.join().expect("no panic");
    assert!(
        last,
        "the app's last reference was swallowed as an over-release"
    );
    drop(ctx);
    drop(dev);
    refs::set_batch_for_test(None);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// `an_app_last_release_during_a_bind_counts_the_slots_reference` for SetPredication:
/// the predicate's AddRef and tally in one hold of the tally's lock.
#[test]
fn an_app_last_release_during_set_predication_counts_the_contexts_reference() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    let (dev, ctx) = device();
    let d = D3D11_QUERY_DESC {
        Query: D3D11_QUERY_OCCLUSION_PREDICATE,
        MiscFlags: 0,
    };
    let mut q = None;
    // SAFETY: plain COM calls; set once and unset (the Release slot hooked).
    unsafe {
        dev.CreatePredicate(&d, Some(&mut q)).unwrap();
        ctx.SetPredication(q.as_ref(), false);
        ctx.SetPredication(None, false);
    }
    let p = q.unwrap().into_raw() as usize;
    HOLD_ADD_REF.arm();
    let c = ctx.clone().into_raw() as usize;
    let setter = std::thread::spawn(move || {
        // SAFETY: the context reference handed over.
        let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
        // SAFETY: the app's reference, borrowed for the call (not released here).
        let q = std::mem::ManuallyDrop::new(unsafe { ID3D11Predicate::from_raw(p as *mut c_void) });
        // SAFETY: plain COM call.
        unsafe { cx.SetPredication(Some(&*q), false) };
        drop(cx);
    });
    HOLD_ADD_REF.wait_entered("SetPredication's AddRef");
    // SAFETY: the app's last reference, handed over.
    let releaser = std::thread::spawn(move || unsafe { release(p) });
    std::thread::sleep(std::time::Duration::from_millis(300));
    HOLD_ADD_REF.go();
    assert_eq!(
        releaser.join().expect("no panic"),
        0,
        "the app's last reference"
    );
    setter.join().expect("no panic");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The context's last reference of an object given back after the tally's lock (a slot's
/// unbind, single or batched; a view's or swap chain slot's `Kept`), raced by an app
/// Release past its count on another thread: `give_back` runs on a thread of its own and is
/// held by the hook after the lock, before the release; then the app over-releases `p`.
/// The over-release is ignored (the object stays until the give-back frees it, once).
///
/// Red run (`VMMATE_REFS_TEST_OLD_GIVE_BACK=1`, `the_old_give_back_lets_the_double_free_through`):
/// without the deferred mark the over-release takes the last-release path and frees the
/// object while the give-back is still to release it, a double free. The child process says
/// so and exits (3) at that point, with both releases held by hooks, before the second free
/// can corrupt anything.
fn race_the_give_back(what: &str, p: usize, give_back: impl FnOnce() + Send + 'static) {
    DEFERRED_RELEASE.arm();
    let giver = std::thread::spawn(give_back);
    DEFERRED_RELEASE.wait_entered(what);
    over_release_in_the_window(what, p, &DEFERRED_RELEASE, giver);
}

/// The app's over-release of `p` while `window` holds a last-reference give-back of ours on
/// `giver`'s thread (see `race_the_give_back`, red run included); `giver`'s result.
fn over_release_in_the_window<R>(
    what: &str,
    p: usize,
    window: &Hook,
    giver: std::thread::JoinHandle<R>,
) -> R {
    LAST_RELEASE.arm();
    if refs::old_give_back() {
        // SAFETY: an over-release; the give-back's reference keeps the object until it frees.
        let _over = std::thread::spawn(move || unsafe { release(p) });
        LAST_RELEASE.wait_entered("the over-release's free");
        eprintln!(
            "refs red run: {what}: the app's over-release frees the object while the context's \
             last reference is still to be given back (a double free)"
        );
        std::process::exit(3);
    }
    // SAFETY: an over-release (the app gave its references back): only the context's
    // reference, being given back, keeps the object.
    let over = unsafe { release(p) };
    let freed = LAST_RELEASE.entered.load(Ordering::SeqCst);
    LAST_RELEASE.go();
    assert!(
        !freed,
        "{what}: the over-release took the last-release path"
    );
    assert_eq!(over, 0, "{what}: the over-release reports 0");
    window.go();
    giver.join().expect("no panic")
}

/// A bound buffer's last app Release (its nudge keeps it while the device's decision is
/// redone), the context's unbind meanwhile (the nudge's keep-alive reference is then the
/// last), and an app Release past its count on a third thread while the nudge gives that
/// reference back after the tally's lock: ignored, the buffer freed
/// once, by the give-back.
#[test]
fn an_over_release_during_a_nudges_last_give_back_is_ignored() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    let (dev, ctx) = device();
    let b = hooked_buffer(&dev, &ctx);
    // SAFETY: plain COM call.
    unsafe { ctx.VSSetConstantBuffers(0, Some(&[Some(b.clone())])) };
    let p = b.into_raw() as usize;
    GIVE_BACK.arm();
    // SAFETY: the app's last reference, handed over (the context still binds the buffer).
    let releaser = std::thread::spawn(move || unsafe { release(p) });
    GIVE_BACK.wait_entered("the nudge");
    // SAFETY: plain COM call: the slot's reference goes (the nudge's keeps the buffer).
    unsafe { ctx.VSSetConstantBuffers(0, Some(&[None])) };
    NUDGE_LAST_GIVE_BACK.arm();
    GIVE_BACK.go();
    NUDGE_LAST_GIVE_BACK.wait_entered("the nudge's last give-back");
    let left = over_release_in_the_window(
        "the nudge's last give-back",
        p,
        &NUDGE_LAST_GIVE_BACK,
        releaser,
    );
    assert_eq!(left, 0, "the app's last Release");
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The last view of a texture the app has released, dropped on one thread while the app
/// releases the texture past its count on another (FFXV's call): the
/// view's hidden reference is the texture's last.
#[test]
fn an_over_release_during_the_last_views_give_back_is_ignored() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    refs::set_view_refs_for_test(Some(true));
    let (dev, ctx) = device();
    let t = texture(&dev, D3D11_BIND_SHADER_RESOURCE);
    let mut v = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateShaderResourceView(&t, None, Some(&mut v)) }.unwrap();
    let vp = v.unwrap().into_raw() as usize;
    let p = t.into_raw() as usize;
    // SAFETY: the app's only reference; the view's hidden one keeps the texture.
    assert_eq!(unsafe { release(p) }, 0, "the app's last Release");
    race_the_give_back("the last view's give-back", p, move || {
        // SAFETY: the app's only view reference, handed over: its last.
        drop(unsafe { ID3D11ShaderResourceView::from_raw(vp as *mut c_void) });
    });
    drop(ctx);
    drop(dev);
    refs::set_view_refs_for_test(None);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed (the texture once)"
    );
}

fn texture(dev: &ID3D11Device, bind: D3D11_BIND_FLAG) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 16,
        Height: 16,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    };
    let mut t = None;
    // SAFETY: plain COM call.
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t)) }.unwrap();
    t.unwrap()
}

/// A bound buffer the app has released, unbound on one thread while the app releases it
/// past its count on another (main's double free before 2026-11-13 with
/// `VMMATE_D3D_TALLY_BATCH` off: `release_context_ref` gave the slot's last reference back
/// with no mark).
fn unbind_race(batch: bool) {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    refs::set_batch_for_test(Some(batch));
    let (dev, ctx) = device();
    let b = hooked_buffer(&dev, &ctx);
    // SAFETY: plain COM call.
    unsafe { ctx.VSSetConstantBuffers(0, Some(&[Some(b.clone())])) };
    let p = b.into_raw() as usize;
    // SAFETY: the app's reference; only the slot's remains.
    assert_eq!(unsafe { release(p) }, 0, "the app's last Release");
    let c = ctx.clone().into_raw() as usize;
    race_the_give_back(&format!("batch {batch}: the unbind"), p, move || {
        refs::set_batch_for_test(Some(batch));
        // SAFETY: the context reference handed over.
        let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
        // SAFETY: plain COM call.
        unsafe { cx.VSSetConstantBuffers(0, Some(&[None])) };
        drop(cx);
    });
    drop(ctx);
    drop(dev);
    refs::set_batch_for_test(None);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

#[test]
fn an_over_release_during_an_unbinds_last_release_is_ignored() {
    unbind_race(false);
}

#[test]
fn an_over_release_during_a_batched_unbinds_last_release_is_ignored_with_a_hook() {
    unbind_race(true);
}

/// A bound render target view the app has released, unbound on one thread (the references
/// the context keeps outside its holds: render targets, depth view, predicate, state object,
/// `drop_context_refs`, whatever the batch switch) while the app releases it past its count
/// on another.
#[test]
fn an_over_release_during_a_render_target_unbind_is_ignored() {
    let _devices = crate::com::test_devices::exclusive();
    let live = LIVE_DEVICES.load(Ordering::SeqCst);
    let _reset = HooksReset;
    let (dev, ctx) = device();
    let t = texture(&dev, D3D11_BIND_RENDER_TARGET);
    let mut v = None;
    // SAFETY: plain COM calls.
    unsafe {
        dev.CreateRenderTargetView(&t, None, Some(&mut v)).unwrap();
        ctx.OMSetRenderTargets(Some(&[v.clone()]), None);
    }
    let p = v.unwrap().into_raw() as usize;
    // SAFETY: the app's reference; only the context's remains.
    assert_eq!(unsafe { release(p) }, 0, "the app's last Release");
    let c = ctx.clone().into_raw() as usize;
    race_the_give_back("the render target unbind", p, move || {
        // SAFETY: the context reference handed over.
        let cx = unsafe { ID3D11DeviceContext::from_raw(c as *mut c_void) };
        // SAFETY: plain COM call.
        unsafe { cx.OMSetRenderTargets(None, None) };
        drop(cx);
    });
    drop(t);
    drop(ctx);
    drop(dev);
    assert_eq!(
        LIVE_DEVICES.load(Ordering::SeqCst),
        live,
        "every device freed"
    );
}

/// The red form of the give-back races above: each runs in a child process with the
/// deferred mark off (`refs::old_give_back`, the give-back as it was), and each must reach
/// the double free (exit 3 and its line), so the tests above are known to catch it.
#[test]
fn the_old_give_back_lets_the_double_free_through() {
    if refs::old_give_back() {
        return;
    }
    for name in [
        "an_over_release_during_the_last_views_give_back_is_ignored",
        "an_over_release_during_an_unbinds_last_release_is_ignored",
        "an_over_release_during_a_batched_unbinds_last_release_is_ignored_with_a_hook",
        "an_over_release_during_a_render_target_unbind_is_ignored",
        "an_over_release_during_a_nudges_last_give_back_is_ignored",
    ] {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                &format!("com::release_tests::{name}"),
                "--exact",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("VMMATE_REFS_TEST_OLD_GIVE_BACK", "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.code() == Some(3) && text.contains("refs red run:"),
            "{name} with the old give-back: {}\n{text}",
            out.status
        );
    }
}
