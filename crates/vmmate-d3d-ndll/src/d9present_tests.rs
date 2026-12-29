//! D9N §6f S2c: CreateAdditionalSwapChain's native half and PRESENT_COMMIT on the mock guest, the
//! Present's frame-latency FENCE stop and its deferred kick, the removed signal, and the abandoned
//! Reset.
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::d9::private as pv;
use vmmate_d3d_w64abi::methods::METHODS;
use vmmate_d3d9::format::d3dfmt;
use vmmate_gpucmd::cmd::present_flags as pf;
use vmmate_gpucmd::{Any, Cmd};

use super::*;
use crate::calltls::CallTls;
use crate::d9dev::tests::{BLOCK, COMPANION, World9, params};
use crate::d9dev::{Create9, DEVTYPE_HAL, create, create_device};
use crate::d9state::tests::T;
use crate::exec::{Executor, take_kick};
use crate::recorder::{Async, Kick, Recorder};

const ESP: u32 = 0x13_8400;
const PP: u32 = 0x13_e000;
const OUT: u32 = 0x13_f000;
const REC: u32 = 0x13_e100;
const HWND: u32 = 0x0001_0042;

fn id(iface: &str, name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

fn poke(g: &crate::guest::Arena, at: u32, w: &[u32]) {
    let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(at, &b);
}

/// The S3 shim's forward: the row's id through PRIVATE_CALL with the app's stack.
fn forward(w: &World9, face: u32, iface: &str, name: &str, args: &[u32]) -> u32 {
    let mut words = vec![0xdead_beef, face];
    words.extend(args);
    poke(&w.g, ESP, &words);
    let r = crate::dispatch::call_via(w.t, &w.g, id(iface, name), ESP, None, true).unwrap();
    crate::d9arena::take_teardown(true);
    r
}

/// A private step with args[0] = arg.
fn step(w: &World9, face: u32, private: u16, arg: u32) -> crate::call::Res {
    poke(&w.g, ESP, &[0xdead_beef, face, arg]);
    let r = crate::d9dispatch::private(w.t, &w.g, private, ESP);
    crate::d9arena::take_teardown(true);
    r
}

/// A d9::present record at REC.
fn record(w: &World9, sc: u32, sync: u32, src: Option<[i32; 4]>, stretch: bool, frames: u32) {
    let mut r = [0u32; (d9::present::LEN / 4) as usize];
    let mut put = |off: u32, v: u32| r[(off / 4) as usize] = v;
    put(d9::present::SWAP_CHAIN, sc);
    put(d9::present::SYNC, sync);
    put(d9::present::HWND, HWND);
    if let Some(s) = src {
        put(d9::present::HAS_SRC, 1);
        for (i, v) in s.iter().enumerate() {
            put(d9::present::SRC + 4 * i as u32, *v as u32);
        }
    }
    put(d9::present::STRETCH, u32::from(stretch));
    put(d9::present::FRAMES, frames);
    poke(&w.g, REC, &r);
}

fn additional(w: &World9, dev: u32, pp: [u32; PP_WORDS]) -> (u32, u32) {
    poke(&w.g, PP, &pp);
    poke(&w.g, OUT, &[0xffff_ffff]);
    let r = forward(
        w,
        dev,
        "IDirect3DDevice9",
        "CreateAdditionalSwapChain",
        &[PP, OUT],
    );
    (r, w.g.peek_u32(OUT))
}

#[test]
fn an_additional_swap_chain_fills_its_size_and_holds_the_device() {
    let t = T::new();
    let (w, dev) = (&t.w, t.face);
    let mut pp = params();
    pp[0] = 0;
    pp[2] = 0;
    pp[3] = 0;
    pp[7] = 0;
    let before = w.count(dev);
    let (r, sc) = additional(w, dev, pp);
    assert_eq!(r, 0);
    assert_eq!(
        t.words(PP, 4),
        vec![1280, 480, d3dfmt::X8R8G8B8, 1],
        "NS-3: the window's client width (the test display), X8R8G8B8, one buffer, written back"
    );
    assert_eq!(w.count(sc), 1);
    assert_eq!(w.count(dev), before + 1, "it holds its device");
    let (h, peek) = w.t.resolve(&w.g, sc).unwrap();
    assert_eq!(peek.kind, Kind::SwapChain9);
    assert_eq!(
        forward(w, sc, "IDirect3DSwapChain9", "GetPresentParameters", &[OUT]),
        0
    );
    let got = t.words(OUT, PP_WORDS);
    assert_eq!(got[7], 0x1234, "a NULL device window is the focus window");
    assert_eq!(&got[..4], &[1280, 480, d3dfmt::X8R8G8B8, 1]);
    assert_eq!(
        t.call("GetNumberOfSwapChains", &[]),
        1,
        "com.rs counts the implicit one"
    );
    let (surfaces, auto_ds) = t.with(|g| match g.objs().get(h, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(s))) => (s.surfaces.len(), s.auto_ds.is_some()),
        _ => panic!("not a swap chain"),
    });
    assert_eq!(
        (surfaces, auto_ds),
        (1, false),
        "no automatic depth stencil"
    );
    assert_eq!(
        forward(w, sc, "IDirect3DSwapChain9", "GetBackBuffer", &[0, 0, OUT]),
        0
    );
    let bb = w.g.peek_u32(OUT);
    assert_eq!(w.app_release(bb), 0);
    assert_eq!(w.app_release(sc), 0);
    assert!(!t.live(h));
    assert_eq!(w.count(dev), before);
}

#[test]
fn an_additional_swap_chain_is_refused_where_com_rs_refuses_it() {
    let t = T::new();
    let (w, dev) = (&t.w, t.face);
    let ic = D3DERR_INVALIDCALL;
    let mut full = params();
    full[8] = 0;
    assert_eq!(additional(w, dev, full), (ic, 0), "NS-1: fullscreen");
    let mut bad = params();
    bad[6] = 0;
    assert_eq!(additional(w, dev, bad).0, ic, "NP-6: swap effect 0");
    poke(&w.g, BLOCK + d9::FS_WINDOW, &[HWND]);
    assert_eq!(
        additional(w, dev, params()),
        (ic, 0),
        "NS-2: a fullscreen device"
    );
    poke(&w.g, BLOCK + d9::FS_WINDOW, &[0]);
    assert_eq!(
        forward(
            w,
            dev,
            "IDirect3DDevice9",
            "CreateAdditionalSwapChain",
            &[0, OUT]
        ),
        ic
    );
    assert_eq!(
        forward(
            w,
            dev,
            "IDirect3DDevice9",
            "CreateAdditionalSwapChain",
            &[PP, 0]
        ),
        ic
    );
    let misrouted = crate::d9dispatch::misrouted();
    poke(&w.g, PP, &params());
    assert_eq!(
        t.call("CreateAdditionalSwapChain", &[PP, OUT]),
        ic,
        "through the method export it is misrouted"
    );
    assert_eq!(crate::d9dispatch::misrouted(), misrouted + 1);
    let (r, sc) = additional(w, dev, params());
    assert_eq!(r, 0);
    assert_eq!(step(w, dev, pv::RESET_PREPARE, 0), Ok(0));
    poke(&w.g, PP, &params());
    assert_eq!(
        step(w, dev, pv::RESET_REBUILD, PP),
        Ok(ic),
        "a D3D9 Reset waits for the additional swap chain (a DEFAULT-pool object)"
    );
    assert_eq!(step(w, dev, pv::RESET_FAILED, 0), Ok(0));
    assert_eq!(w.app_release(sc), 0);
    assert_eq!(step(w, dev, pv::RESET_PREPARE, 0), Ok(0));
    assert_eq!(step(w, dev, pv::RESET_REBUILD, PP), Ok(0));
    assert_eq!(step(w, dev, pv::RESET_SETTLE, 0), Ok(0));
}

/// An executor whose fences complete only when the test says so, logging the Presents it
/// consumes; its async kick defers the window's kick as MacDevice's does.
/// A Present the executor consumed: texture, window, sync interval, flags.
type Presented = (u32, u64, u32, u32);

#[derive(Default)]
struct Paced {
    log: Arc<Mutex<Vec<Presented>>>,
    drain: Arc<Mutex<Option<Kick>>>,
    waits: Arc<AtomicU32>,
}

unsafe extern "C" fn no_kick(_: u64) {}

impl Paced {
    fn complete(&self) {
        if let Some(k) = self.drain.lock().unwrap().as_mut() {
            k();
        }
    }

    fn presents(&self) -> Vec<Presented> {
        std::mem::take(&mut *self.log.lock().unwrap())
    }
}

impl Executor for Paced {
    fn recorder(&self) -> Option<Recorder> {
        let mut r = Recorder::new_host()?;
        let log = self.log.clone();
        let k = r.drain_kick_with(move |a, _| {
            if let Any::Core(Cmd::Present {
                texture,
                hwnd,
                sync_interval,
                flags,
            }) = a
            {
                log.lock()
                    .unwrap()
                    .push((*texture, *hwnd, *sync_interval, *flags));
            }
        })?;
        *self.drain.lock().unwrap() = Some(k);
        let d = self.drain.clone();
        r.set_kick(Box::new(move || {
            if let Some(k) = d.lock().unwrap().as_mut() {
                k();
            }
        }));
        let (w, d) = (self.waits.clone(), self.drain.clone());
        r.set_async(Async {
            kick: Box::new(|hwnd| {
                if hwnd != 0 {
                    crate::exec::defer_kick(7, hwnd as u32, no_kick);
                }
            }),
            wait: Box::new(move |_, _| {
                w.fetch_add(1, Ordering::SeqCst);
                if let Some(k) = d.lock().unwrap().as_mut() {
                    k();
                }
                0
            }),
        });
        Some(r)
    }

    fn real(&self) -> bool {
        true
    }
}

fn paced_device(w: &World9, ex: &Paced, is_ex: bool) -> (Handle, u32) {
    let c = create_device(
        w.t,
        &w.g,
        &w.slab,
        ex,
        Create9 {
            block: BLOCK,
            companion: COMPANION,
            ex: is_ex,
            creation: [0, DEVTYPE_HAL, 0x1234, create::HARDWARE_VERTEXPROCESSING],
            params: params(),
            gpu: None,
        },
    )
    .unwrap();
    (c.device, c.face)
}

fn back_buffer_id(w: &World9, dev: Handle, sc: Option<Handle>) -> u32 {
    let mut g = w.t.lock(w.t.peek(dev).unwrap().domain);
    let (d, objs) = parts(&mut g).unwrap();
    let sc = sc.unwrap_or(d.swap_chains[0]);
    match objs.get(sc, Kind::SwapChain9) {
        Some(Obj::D9(Obj9::SwapChain(s))) => s.buffers[0].id,
        _ => panic!("not a swap chain"),
    }
}

#[test]
fn present_commit_records_the_core_present_and_defers_its_kick() {
    let w = World9::new();
    let ex = Paced::default();
    let (dev, face) = paced_device(&w, &ex, false);
    let bb = back_buffer_id(&w, dev, None);
    take_kick(CallTls::here());
    record(&w, 0, 2, None, true, 3);
    assert_eq!(step(&w, face, pv::PRESENT_COMMIT, REC), Ok(0));
    let k = take_kick(CallTls::here()).expect("the window's kick waits for the call's end");
    assert_eq!((k.handle, k.hwnd), (7, HWND));
    ex.complete();
    assert_eq!(
        ex.presents(),
        vec![(
            bb,
            u64::from(HWND),
            2,
            pf::with_scaling(0, pf::SCALE_STRETCH)
        )],
        "what Core::present records for the back buffer"
    );
    let mut pp = params();
    pp[7] = HWND;
    poke(&w.g, PP, &pp);
    poke(&w.g, OUT, &[0]);
    assert_eq!(
        forward(
            &w,
            face,
            "IDirect3DDevice9",
            "CreateAdditionalSwapChain",
            &[PP, OUT]
        ),
        0
    );
    let sc = w.g.peek_u32(OUT);
    let sch = w.t.resolve(&w.g, sc).unwrap().0;
    record(&w, sc, 9, None, false, 3);
    assert_eq!(step(&w, face, pv::PRESENT_COMMIT, REC), Ok(0));
    take_kick(CallTls::here());
    ex.complete();
    assert_eq!(
        ex.presents(),
        vec![(
            back_buffer_id(&w, dev, Some(sch)),
            u64::from(HWND),
            4,
            pf::with_scaling(0, pf::SCALE_NONE)
        )],
        "the additional swap chain's back buffer, sync at most 4, 1:1"
    );
    record(&w, 0x13_7000, 1, None, true, 3);
    assert_eq!(
        step(&w, face, pv::PRESENT_COMMIT, REC),
        Ok(D3DERR_INVALIDCALL),
        "a face that is no swap chain of this device"
    );
    assert_eq!(ex.waits.load(Ordering::SeqCst), 0);
}

#[test]
fn present_commit_never_blocks_on_the_frame_latency() {
    let w = World9::new();
    let ex = Paced::default();
    let (_, face) = paced_device(&w, &ex, false);
    record(&w, 0, 1, None, true, 2);
    for _ in 0..2 {
        assert_eq!(step(&w, face, pv::PRESENT_COMMIT, REC), Ok(0));
        take_kick(CallTls::here());
    }
    let r = step(&w, face, pv::PRESENT_COMMIT, REC);
    assert!(matches!(r, Err(Stop::Fence(_, _))), "{r:?}");
    assert!(take_kick(CallTls::here()).is_none(), "nothing recorded");
    ex.complete();
    assert_eq!(ex.presents().len(), 2);
    assert_eq!(step(&w, face, pv::PRESENT_COMMIT, REC), Ok(0), "the retry");
    take_kick(CallTls::here());
    assert_eq!(ex.waits.load(Ordering::SeqCst), 0, "no blocking wait");
}

#[test]
fn a_removed_device_is_marked_and_presents_lost() {
    let w = World9::new();
    let ex = Paced::default();
    let (dev, face) = paced_device(&w, &ex, false);
    {
        let mut g = w.t.lock(w.t.peek(dev).unwrap().domain);
        let (d, _) = parts(&mut g).unwrap();
        let (base, len) = d.recorder.as_ref().unwrap().ring_memory();
        // SAFETY: the recorder's own ring, alive while the device is.
        let c = unsafe { vmmate_gpucmd::Consumer::attach(base, len) }.unwrap();
        c.set_gpu_removed();
    }
    assert_eq!(w.g.peek_u32(BLOCK + d9::REMOVED), 0);
    poke(&w.g, ESP, &[0xdead_beef, face, 7, 1]);
    let set_rs = id("IDirect3DDevice9", "SetRenderState");
    let r = crate::dispatch::call(w.t, &w.g, set_rs, ESP, None);
    crate::d9arena::take_teardown(true);
    assert_eq!(r, Ok(0));
    assert_eq!(
        w.g.peek_u32(BLOCK + d9::REMOVED),
        1,
        "any call marks it for TestCooperativeLevel"
    );
    poke(&w.g, BLOCK + d9::REMOVED, &[0]);
    record(&w, 0, 1, None, true, 3);
    assert_eq!(
        step(&w, face, pv::PRESENT_COMMIT, REC),
        Ok(D3DERR_DEVICELOST)
    );
    assert_eq!(w.g.peek_u32(BLOCK + d9::REMOVED), 1);
    assert!(take_kick(CallTls::here()).is_none());
    ex.complete();
    assert!(ex.presents().is_empty());
}

#[test]
fn a_d3d9ex_present_after_a_mode_change_says_so() {
    let w = World9::new();
    let c = w.create(BLOCK, true, params()).unwrap();
    record(&w, 0, 1, None, true, 0);
    assert_eq!(step(&w, c.face, pv::PRESENT_COMMIT, REC), Ok(0));
    poke(&w.g, BLOCK + d9::FS_FLAGS, &[d9::fs_flags::MODE_CHANGED]);
    assert_eq!(
        step(&w, c.face, pv::PRESENT_COMMIT, REC),
        Ok(S_PRESENT_MODE_CHANGED)
    );
    poke(&w.g, BLOCK + d9::FS_SEQ, &[1]);
    assert_eq!(
        step(&w, c.face, pv::PRESENT_COMMIT, REC),
        Ok(D3DERR_DEVICELOST),
        "an FsBlock that never settles answers lost"
    );
    assert_eq!(removed_hr(true), D3DERR_DEVICEHUNG);
}

#[test]
fn a_reset_whose_owner_thread_exited_frees_the_other_threads() {
    let t = T::new();
    let (w, face) = (&t.w, t.face);
    let shared = (w.t, &w.g);
    let abandoned = crate::d9reset::abandoned_resets();
    std::thread::scope(|s| {
        s.spawn(|| {
            let (tb, g) = shared;
            poke(g, 0x13_8800, &[0xdead_beef, face, 0]);
            assert_eq!(
                crate::d9dispatch::private(tb, g, pv::RESET_PREPARE, 0x13_8800),
                Ok(0)
            );
        });
    });
    assert_ne!(w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    // the scope ends when the closure returns; the thread's TLS (its tag) goes a moment later, so
    // this thread retries as the wait stub's bounded wait would
    let t0 = std::time::Instant::now();
    let r = loop {
        match step(w, face, pv::DRAIN, 0) {
            Err(Stop::Lock(_)) if t0.elapsed() < std::time::Duration::from_secs(5) => {
                std::thread::sleep(std::time::Duration::from_millis(1))
            }
            r => break r,
        }
    };
    assert_eq!(r, Ok(0), "no LOCK wait on a gone owner");
    assert_eq!(w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    assert_eq!(crate::d9reset::abandoned_resets(), abandoned + 1);
    assert_eq!(step(w, face, pv::RESET_PREPARE, 0), Ok(0));
    assert_ne!(w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    assert_eq!(
        w.app_release(face),
        0,
        "the owner releases the device mid-Reset"
    );
    assert_eq!(
        w.g.peek_u32(BLOCK + d9::RESETTING),
        0,
        "the device's death clears RESETTING and wakes its waiters"
    );
}

/// The assumption behind the abandoned-Reset clear: a Rust TLS destructor runs when a Wine thread
/// exits. Wine ends every thread that leaves by ExitThread, by returning or by TerminateThread
/// through pthread_exit_wrapper -> pthread_exit (dlls/ntdll/unix/thread.c exit_thread and
/// abort_thread; the threads ExitProcess parks never run again), from a nested frame and not by
/// returning from the start routine. On macOS pthread_exit runs the thread's TSD and TLV
/// destructors before a joiner wakes, so the owner's tag is on GONE once pthread_join returns.
#[cfg(target_os = "macos")]
#[test]
fn a_reset_owner_that_leaves_through_pthread_exit_as_wine_threads_do_is_seen_gone() {
    use std::ffi::c_void;
    unsafe extern "C" {
        fn pthread_create(
            t: *mut usize,
            attr: *const c_void,
            f: extern "C" fn(*mut c_void) -> *mut c_void,
            arg: *mut c_void,
        ) -> i32;
        fn pthread_join(t: usize, ret: *mut *mut c_void) -> i32;
        fn pthread_exit(v: *mut c_void) -> !;
    }
    struct Owner<'a> {
        tb: &'static Table,
        g: &'a crate::guest::Arena,
        face: u32,
        hr: AtomicU32,
    }
    #[inline(never)]
    fn leave() -> ! {
        // SAFETY: ends this raw pthread as Wine's pthread_exit_wrapper does; no Rust frame above
        // it holds anything that needs a drop.
        unsafe { pthread_exit(std::ptr::null_mut()) }
    }
    extern "C" fn owner(arg: *mut c_void) -> *mut c_void {
        // SAFETY: the Owner the test keeps alive until pthread_join returns.
        let o = unsafe { &*(arg as *const Owner<'_>) };
        poke(o.g, 0x13_8800, &[0xdead_beef, o.face, 0]);
        let hr =
            crate::d9dispatch::private(o.tb, o.g, pv::RESET_PREPARE, 0x13_8800).unwrap_or(u32::MAX);
        o.hr.store(hr, Ordering::SeqCst);
        leave()
    }
    let t = T::new();
    let (w, face) = (&t.w, t.face);
    let abandoned = crate::d9reset::abandoned_resets();
    let o = Owner {
        tb: w.t,
        g: &w.g,
        face,
        hr: AtomicU32::new(1),
    };
    let mut th = 0usize;
    // SAFETY: a plain pthread with default attributes; o outlives it (joined below).
    let rc = unsafe {
        pthread_create(
            &mut th,
            std::ptr::null(),
            owner,
            std::ptr::from_ref(&o) as *mut c_void,
        )
    };
    assert_eq!(rc, 0);
    // SAFETY: the thread made above, joined once.
    assert_eq!(unsafe { pthread_join(th, std::ptr::null_mut()) }, 0);
    assert_eq!(o.hr.load(Ordering::SeqCst), 0, "the owner took RESETTING");
    assert_ne!(w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    assert_eq!(
        step(w, face, pv::DRAIN, 0),
        Ok(0),
        "no LOCK wait: the tag's destructor ran in pthread_exit, before the join returned"
    );
    assert_eq!(w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    assert_eq!(crate::d9reset::abandoned_resets(), abandoned + 1);
}

/// Run method id on this thread's stack until it does not tail to a LOCK wait (another thread's
/// Reset or a held device lock), as the wait stub re-issues it.
fn call_at(w: (&'static Table, &crate::guest::Arena), esp: u32, id: u16, words: &[u32]) -> u32 {
    let mut b = vec![0xdead_beef];
    b.extend(words);
    loop {
        poke(w.1, esp, &b);
        let r = crate::dispatch::call(w.0, w.1, id, esp, None);
        crate::d9arena::take_teardown(true);
        match r {
            Ok(r) => return r,
            Err(Stop::Lock(_)) => std::thread::yield_now(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

fn step_at(
    w: (&'static Table, &crate::guest::Arena),
    esp: u32,
    private: u16,
    face: u32,
    arg: u32,
) -> u32 {
    loop {
        poke(w.1, esp, &[0xdead_beef, face, arg]);
        let r = crate::d9dispatch::private(w.0, w.1, private, esp);
        crate::d9arena::take_teardown(true);
        match r {
            Ok(r) => return r,
            Err(Stop::Lock(_)) => std::thread::yield_now(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The thunk's AddRef (+1) or Release (-1, crossing at 0).
fn thunk(w: (&'static Table, &crate::guest::Arena), esp: u32, face: u32, add: bool) {
    let at = w.1.peek_u32(face + 4);
    // SAFETY: the face's count word is an arena word (Arena::host).
    let c = unsafe { &*(w.1.host(at) as usize as *const AtomicU32) };
    if add {
        c.fetch_add(1, Ordering::SeqCst);
    } else if c.fetch_sub(1, Ordering::SeqCst) == 1 {
        call_at(w, esp, 2, &[face]);
    }
}

#[test]
fn four_threads_of_setters_draws_releases_and_resets_keep_the_counts() {
    let t = T::new();
    let tex: Vec<u32> = (0..3)
        .map(|_| {
            assert_eq!(
                t.call(
                    "CreateTexture",
                    &[
                        64,
                        64,
                        1,
                        0,
                        d3dfmt::A8R8G8B8,
                        crate::d3d9::core::pool::MANAGED,
                        OUT,
                        0
                    ]
                ),
                0
            );
            t.words(OUT, 1)[0]
        })
        .collect();
    let (dev, w) = (t.face, (t.w.t, &t.w.g));
    poke(&t.w.g, PP, &params());
    let resets = AtomicU32::new(0);
    std::thread::scope(|s| {
        s.spawn(|| {
            let esp = 0x13_8100;
            for k in 0..60 {
                assert_eq!(step_at(w, esp, pv::RESET_PREPARE, dev, 0), 0);
                if k % 4 == 0 {
                    // the app's WndProc re-entering Reset on the owner thread
                    assert_eq!(
                        step_at(w, esp, pv::RESET_PREPARE, dev, 0),
                        D3DERR_INVALIDCALL
                    );
                    assert_eq!(step_at(w, esp, pv::RESET_FAILED, dev, 0), 0);
                    assert_ne!(
                        w.1.peek_u32(BLOCK + d9::RESETTING),
                        0,
                        "the nested Reset's FAILED leaves the outer one's RESETTING"
                    );
                }
                if step_at(w, esp, pv::RESET_REBUILD, dev, PP) == 0 {
                    assert_eq!(step_at(w, esp, pv::RESET_SETTLE, dev, 0), 0);
                    resets.fetch_add(1, Ordering::Relaxed);
                } else {
                    assert_eq!(step_at(w, esp, pv::RESET_FAILED, dev, 0), 0);
                }
            }
        });
        for i in 1..4u32 {
            let tex = tex.clone();
            s.spawn(move || {
                let esp = 0x13_8100 + 0x100 * i;
                let (set_texture, set_rs, draw, get_bb) = (
                    id("IDirect3DDevice9", "SetTexture"),
                    id("IDirect3DDevice9", "SetRenderState"),
                    id("IDirect3DDevice9", "DrawPrimitive"),
                    id("IDirect3DDevice9", "GetBackBuffer"),
                );
                let out = 0x13_f100 + 0x10 * i;
                for k in 0..150u32 {
                    let x = tex[((i + k) % 3) as usize];
                    thunk(w, esp, x, true);
                    assert_eq!(call_at(w, esp, set_texture, &[dev, i, x]), 0);
                    assert_eq!(call_at(w, esp, set_rs, &[dev, 7, k & 1]), 0);
                    let r = call_at(w, esp, draw, &[dev, 4, 0, 1]);
                    assert!(r == 0 || r == D3DERR_INVALIDCALL, "{r:#x}");
                    if k % 7 == 0 {
                        assert_eq!(call_at(w, esp, get_bb, &[dev, 0, 0, 0, out]), 0);
                        thunk(w, esp, w.1.peek_u32(out), false);
                    }
                    if k % 5 == 0 {
                        assert_eq!(call_at(w, esp, set_texture, &[dev, i, 0]), 0);
                    }
                    thunk(w, esp, x, false);
                }
            });
        }
    });
    assert_eq!(t.w.g.peek_u32(BLOCK + d9::RESETTING), 0);
    assert!(
        resets.load(Ordering::Relaxed) > 0,
        "some Resets went through"
    );
    for i in 0..4u32 {
        assert_eq!(t.call("SetTexture", &[i, 0]), 0);
    }
    for &x in &tex {
        assert_eq!(t.w.count(x), 1, "the app's own reference is left");
    }
    let (held, implicit): (Vec<Option<u32>>, usize) = t.with(|g| {
        let objs = g.objs();
        let held = objs
            .handles()
            .iter()
            .filter(|(_, k)| *k == Kind::Texture9)
            .map(|(h, _)| objs.body(*h).map(|(_, b)| b.holds))
            .collect();
        let surfaces = objs
            .handles()
            .iter()
            .filter(|(_, k)| *k == Kind::Surface9)
            .count();
        (held, surfaces)
    });
    assert_eq!(held, vec![Some(0); 3]);
    assert_eq!(
        implicit, 2,
        "only the current back buffer and depth stencil are left: every Reset's old ones went"
    );
    for &x in &tex {
        assert_eq!(t.w.app_release(x), 0);
    }
    assert!(t.live(t.dev));
}
