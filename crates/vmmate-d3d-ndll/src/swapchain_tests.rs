use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use crate::device::{Created, create_device, level};
use crate::dxgi::tests::{factory, put_iid};
use crate::exec::Executor;
use crate::recorder::{Async, Kick, Recorder};
use std::sync::atomic::{AtomicU32 as Counter, Ordering};
use std::sync::{Arc, Mutex};
use vmmate_gpucmd::{Any, Cmd, Ext};

const DESC: u32 = 0x13_0000;
const FULL: u32 = 0x13_0100;
const OUT: u32 = 0x13_0200;
const OUT2: u32 = 0x13_0210;
const IID: u32 = 0x13_0300;
const BUF: u32 = 0x13_1000;
const BAD: u32 = 0x13_8000;
const HWND: u32 = 0x0001_0040;

/// An executor that logs what it consumes; asynchronous ones complete fences only when the test
/// says so ([Logged::complete]), and count the fence waits the recorder blocks in (none may happen).
#[derive(Default)]
struct Logged {
    log: Arc<Mutex<Vec<String>>>,
    drain: Arc<Mutex<Option<Kick>>>,
    waits: Arc<Counter>,
    asynk: bool,
}

fn describe(a: &Any<'_>) -> String {
    match a {
        Any::Core(Cmd::Present {
            texture,
            hwnd,
            sync_interval,
            flags,
        }) => format!("Present {texture} {hwnd:#x} {sync_interval} {flags:#x}"),
        Any::Core(Cmd::CreateTexture2D { id, desc, .. }) => {
            format!(
                "CreateTexture2D {id} {}x{} {}",
                desc.width, desc.height, desc.bind_flags
            )
        }
        Any::Core(Cmd::Destroy { .. }) => "Destroy".into(),
        Any::Ext(Ext::PresentRegion {
            left,
            top,
            right,
            bottom,
        }) => format!("PresentRegion {left} {top} {right} {bottom}"),
        _ => "other".into(),
    }
}

impl Logged {
    fn asynk() -> Logged {
        Logged {
            asynk: true,
            ..Default::default()
        }
    }

    /// The GPU catches up: everything submitted completes.
    fn complete(&self) {
        if let Some(k) = self.drain.lock().unwrap().as_mut() {
            k();
        }
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.log.lock().unwrap())
            .into_iter()
            .filter(|s| s != "other")
            .collect()
    }
}

impl Executor for Logged {
    fn recorder(&self) -> Option<Recorder> {
        let mut r = Recorder::new_host()?;
        let log = self.log.clone();
        let k = r.drain_kick_with(move |a, _| log.lock().unwrap().push(describe(a)))?;
        *self.drain.lock().unwrap() = Some(k);
        let d = self.drain.clone();
        r.set_kick(Box::new(move || {
            if let Some(k) = d.lock().unwrap().as_mut() {
                k();
            }
        }));
        if self.asynk {
            let (w, d) = (self.waits.clone(), self.drain.clone());
            r.set_async(Async {
                kick: Box::new(|_| {}),
                wait: Box::new(move |_, _| {
                    w.fetch_add(1, Ordering::SeqCst);
                    if let Some(k) = d.lock().unwrap().as_mut() {
                        k();
                    }
                    0
                }),
            });
        }
        Some(r)
    }

    fn real(&self) -> bool {
        self.asynk
    }
}

fn words(w: &World, at: u32, x: &[u32]) {
    let b: Vec<u8> = x.iter().flat_map(|v| v.to_le_bytes()).collect();
    w.g.poke(at, &b);
}

fn handle(w: &World, face: u32) -> Handle {
    Handle(w.g.peek_u32(face + 8))
}

/// A DXGI_SWAP_CHAIN_DESC1 at DESC.
fn desc1(w: &World, width: u32, height: u32, count: u32, fx: u32, flags: u32) {
    words(
        w,
        DESC,
        &[width, height, 28, 0, 1, 0, 0x20, count, 0, fx, 0, flags],
    );
}

struct Setup {
    w: World,
    dev: Created,
    f: dxgi::Created,
}

fn setup(exec: &dyn Executor) -> Setup {
    let w = World::new();
    let dev = create_device(w.t, &w.g, &w.slab, exec, level::L11_0, 0, true).unwrap();
    let f = factory(&w);
    Setup { w, dev, f }
}

impl Setup {
    fn chain(&self, count: u32, fx: u32, flags: u32) -> (u32, Handle) {
        let w = &self.w;
        desc1(w, 64, 32, count, fx, flags);
        assert_eq!(
            create_swap_chain_for_hwnd(
                w.t,
                &w.g,
                self.f.factory,
                self.dev.device_face,
                HWND,
                DESC,
                0,
                0,
                OUT
            ),
            Ok(hr::S_OK)
        );
        let face = w.g.peek_u32(OUT);
        (face, handle(w, face))
    }

    fn buffer(&self, sc: Handle, i: u32) -> u32 {
        let w = &self.w;
        put_iid(w, IID, "ID3D11Texture2D");
        assert_eq!(get_buffer(w.t, &w.g, sc, i, IID, OUT2), Ok(hr::S_OK));
        w.g.peek_u32(OUT2)
    }
}

#[test]
fn a_swap_chain_holds_its_device_and_factory() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (face, sc) = s.chain(2, effect::FLIP_DISCARD, 0);
    assert_eq!(w.t.peek(sc).unwrap().kind, Kind::SwapChain);
    assert_eq!(w.count(face), 1);
    assert_eq!(w.count(s.dev.device_face), 3, "app, context, swap chain");
    assert_eq!(w.count(s.f.face), 2, "app and swap chain");
    let b = s.buffer(sc, 0);
    let bh = handle(w, b);
    assert_eq!(w.count(b), 1);
    assert_eq!(w.app_release(b), 0);
    assert!(w.t.peek(bh).is_some(), "the swap chain holds its buffer");
    assert_eq!(w.app_release(face), 0);
    assert!(w.t.peek(sc).is_none());
    assert!(w.t.peek(bh).is_none(), "and its buffer with it");
    assert_eq!(w.count(s.f.face), 1);
    assert_eq!(w.count(s.dev.device_face), 2);
}

#[test]
fn a_factory_released_first_dies_with_its_last_swap_chain() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (face, _) = s.chain(1, effect::DISCARD, 0);
    assert_eq!(w.app_release(s.f.face), 1, "inline");
    assert!(w.t.peek(s.f.factory).is_some());
    assert_eq!(w.app_release(face), 0);
    assert!(
        w.t.peek(s.f.factory).is_none(),
        "the deferred crossing ran after the device lock"
    );
    assert_eq!(w.t.live(), 2, "device and context");
}

#[test]
fn descriptions_are_checked_as_today() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let mk = |out| {
        create_swap_chain_for_hwnd(
            w.t,
            &w.g,
            s.f.factory,
            s.dev.device_face,
            HWND,
            DESC,
            0,
            0,
            out,
        )
    };
    let live = w.t.live();
    for (count, fx) in [(1, 2), (0, 0), (17, 0), (1, effect::FLIP_DISCARD)] {
        desc1(w, 64, 32, count, fx, 0);
        assert_eq!(mk(OUT), Ok(hr::DXGI_ERROR_INVALID_CALL), "{count} {fx}");
    }
    desc1(w, 64, 32, 1, 0, 0);
    assert_eq!(mk(0), Ok(hr::DXGI_ERROR_INVALID_CALL), "retval guard");
    desc1(w, 64, 32, 1, 0, FLAG_GDI_COMPATIBLE);
    assert_eq!(mk(OUT), Ok(hr::E_INVALIDARG), "GDI buffers stay i686");
    desc1(w, 64, 32, 1, 0, 0);
    assert_eq!(
        create_swap_chain_for_hwnd(w.t, &w.g, s.f.factory, 0, HWND, DESC, 0, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_swap_chain_for_hwnd(w.t, &w.g, s.f.factory, s.f.face, HWND, DESC, 0, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "a factory is no device"
    );
    assert_eq!(
        create_swap_chain_for_hwnd(
            w.t,
            &w.g,
            s.dev.device,
            s.dev.device_face,
            HWND,
            DESC,
            0,
            0,
            OUT
        ),
        Ok(hr::E_INVALIDARG),
        "this is not a factory"
    );
    assert_eq!(w.t.live(), live);
}

#[test]
fn desc_and_desc1_round_trip() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    desc1(w, 0, 0, 2, effect::SEQUENTIAL, FLAG_WAITABLE);
    words(w, DESC + 8, &[0]);
    assert_eq!(
        create_swap_chain_for_hwnd(
            w.t,
            &w.g,
            s.f.factory,
            s.dev.device_face,
            HWND,
            DESC,
            0,
            0,
            OUT
        ),
        Ok(hr::S_OK)
    );
    let sc = handle(w, w.g.peek_u32(OUT));
    assert_eq!(get_desc1(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    let d: Vec<u32> = (0..12).map(|i| w.g.peek_u32(BUF + 4 * i)).collect();
    assert_eq!(
        d,
        [1280, 720, 87, 0, 1, 0, 0x20, 2, 0, 1, 0, FLAG_WAITABLE],
        "the client size and BGRA8 filled in"
    );
    assert_eq!(get_desc(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    let d: Vec<u32> = (0..15).map(|i| w.g.peek_u32(BUF + 4 * i)).collect();
    assert_eq!(
        d,
        [
            1280,
            720,
            60,
            1,
            87,
            0,
            0,
            1,
            0,
            0x20,
            2,
            HWND,
            1,
            1,
            FLAG_WAITABLE
        ]
    );
    assert_eq!(get_hwnd(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), HWND);
    for f in [get_desc, get_desc1, get_hwnd, get_last_present_count] {
        assert_eq!(f(w.t, &w.g, sc, 0), Ok(hr::DXGI_ERROR_INVALID_CALL));
    }
}

#[test]
fn the_legacy_creation_and_fullscreen_state() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    // DXGI_SWAP_CHAIN_DESC: mode (w, h, 60/1, format, 0, 0), samples, usage, count, window,
    // Windowed FALSE, DISCARD, flags
    words(
        w,
        DESC,
        &[64, 32, 60, 1, 28, 0, 0, 1, 0, 0x20, 1, HWND, 0, 0, 0],
    );
    assert_eq!(
        create_swap_chain(w.t, &w.g, s.f.factory, s.dev.device_face, DESC, OUT),
        Ok(hr::S_OK)
    );
    let sc = handle(w, w.g.peek_u32(OUT));
    assert_eq!(get_desc(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(
        w.g.peek_u32(BUF + 48),
        1,
        "starts windowed; the i686 shim enters fullscreen afterwards"
    );
    assert_eq!(get_fullscreen_state(w.t, &w.g, sc, OUT2, 0), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 0);
    assert_eq!(
        set_fullscreen_state(w.t, &w.g, sc, 1, s.f.face),
        Ok(hr::E_INVALIDARG),
        "a target that is no output"
    );
    assert_eq!(get_containing_output(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    let o = w.g.peek_u32(OUT2);
    assert_eq!(w.t.peek(handle(w, o)).unwrap().kind, Kind::Output);
    assert_eq!(set_fullscreen_state(w.t, &w.g, sc, 1, o), Ok(hr::S_OK));
    assert_eq!(get_desc(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF + 48), 0, "now fullscreen");
    assert_eq!(get_fullscreen_state(w.t, &w.g, sc, OUT2, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 1);
    assert_eq!(w.g.peek_u32(BUF), o);
    assert_eq!(w.count(o), 2);
    assert_eq!(
        set_fullscreen_state(w.t, &w.g, sc, 0, o),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "leaving fullscreen with a non-null target is refused"
    );
    assert_eq!(get_fullscreen_state(w.t, &w.g, sc, OUT2, 0), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 1, "still fullscreen after refusal");
    assert_eq!(set_fullscreen_state(w.t, &w.g, sc, 0, 0), Ok(hr::S_OK));
    assert_eq!(get_fullscreen_state(w.t, &w.g, sc, OUT2, 0), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 0);
    assert_eq!(get_containing_output(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF), o, "the same output while it lives");
    assert_eq!(
        create_swap_chain(w.t, &w.g, s.f.factory, s.dev.device_face, DESC, 0),
        Ok(hr::E_POINTER)
    );
    assert_eq!(
        create_swap_chain(w.t, &w.g, s.f.factory, s.dev.device_face, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn get_buffer_hands_out_the_held_buffers() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (_, sc) = s.chain(2, effect::SEQUENTIAL, 0);
    let b0 = s.buffer(sc, 0);
    assert_eq!(s.buffer(sc, 0), b0);
    assert_eq!(w.count(b0), 2);
    let h0 = handle(w, b0);
    {
        let mut guard = lock_of(w.t, h0).unwrap().unwrap();
        match guard.objs().get(h0, Kind::Texture2D) {
            Some(Obj::Texture(x)) => {
                assert!(x.backbuffer);
                assert_eq!((x.desc.width, x.desc.height, x.desc.bind), (64, 32, 0x28));
            }
            _ => panic!("not a texture"),
        }
    }
    let b1 = s.buffer(sc, 1);
    assert_ne!(b1, b0);
    put_iid(w, IID, "ID3D11Texture2D");
    assert_eq!(
        get_buffer(w.t, &w.g, sc, 2, IID, OUT2),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "past the count"
    );
    put_iid(w, IID, "IDXGISurface");
    assert_eq!(get_buffer(w.t, &w.g, sc, 0, IID, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), b0 + 32, "the surface face");
    let (_, discard) = s.chain(1, effect::DISCARD, 0);
    assert_eq!(
        get_buffer(w.t, &w.g, discard, 1, IID, OUT2),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    put_iid(w, IID, "IDXGIFactory");
    assert_eq!(
        get_buffer(w.t, &w.g, discard, 0, IID, OUT2),
        Ok(hr::E_NOINTERFACE)
    );
    assert_eq!(w.g.peek_u32(OUT2), 0);
    assert_eq!(
        get_buffer(w.t, &w.g, discard, 0, 0, OUT2),
        Ok(hr::E_POINTER)
    );
    let made = s.buffer(discard, 0);
    assert_eq!(
        w.count(made),
        1,
        "made by the failed call, kept for this one"
    );
}

#[test]
fn resize_buffers_waits_for_every_reference() {
    let ex = Logged::default();
    let s = setup(&ex);
    let w = &s.w;
    let (_, sc) = s.chain(2, effect::FLIP_DISCARD, 0);
    let b = s.buffer(sc, 0);
    let bh = handle(w, b);
    assert_eq!(
        resize_buffers(w.t, &w.g, sc, 0, 128, 64, 0, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "the app holds the buffer"
    );
    assert_eq!(w.app_release(b), 0);
    lock_of(w.t, bh).unwrap().unwrap().objs().hold(bh);
    assert_eq!(
        resize_buffers(w.t, &w.g, sc, 0, 128, 64, 0, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "a view or binding holds it"
    );
    lock_of(w.t, bh).unwrap().unwrap().objs().unhold(bh);
    assert_eq!(
        resize_buffers(w.t, &w.g, sc, 1, 128, 64, 0, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL),
        "flip needs 2"
    );
    assert_eq!(
        resize_buffers(w.t, &w.g, sc, 3, 128, 64, 10, 0),
        Ok(hr::S_OK)
    );
    assert!(w.t.peek(bh).is_none(), "the old buffer is gone");
    let b = s.buffer(sc, 0);
    assert_eq!(
        crate::resource::get_desc(w.t, &w.g, handle(w, b), BUF),
        Ok(())
    );
    assert_eq!((w.g.peek_u32(BUF), w.g.peek_u32(BUF + 4)), (128, 64));
    assert_eq!(w.g.peek_u32(BUF + 16), 10, "the new format");
    assert_eq!(get_desc1(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF + 28), 3);
    lock_of(w.t, sc)
        .unwrap()
        .unwrap()
        .device()
        .unwrap()
        .recorder
        .as_mut()
        .unwrap()
        .flush();
    assert_eq!(
        ex.take(),
        [
            "CreateTexture2D 1 64x32 40",
            "Destroy",
            "CreateTexture2D 2 128x64 40"
        ],
        "the old buffer destroyed before the new one is made"
    );
    assert_eq!(
        resize_buffers(w.t, &w.g, sc, 0, 0, 0, 0, FLAG_GDI_COMPATIBLE),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn present_records_the_back_buffer_into_the_window() {
    let ex = Logged::default();
    let s = setup(&ex);
    let w = &s.w;
    let (_, sc) = s.chain(2, effect::FLIP_DISCARD, 0);
    assert_eq!(present(w.t, &w.g, sc, 1, PRESENT_TEST, 0), Ok(hr::S_OK));
    assert!(ex.take().is_empty(), "a test Present records nothing");
    assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Ok(hr::S_OK));
    let stretch = wire_flags(0, 0);
    let renamed = pf::with_flip(stretch, pf::FLIP_RENAME);
    assert_eq!(
        ex.take(),
        [
            "CreateTexture2D 1 64x32 40".to_string(),
            format!("Present 1 {HWND:#x} 1 {renamed:#x}")
        ],
        "the back buffer made at the first Present, renamed (FLIP_DISCARD)"
    );
    // Present1 with a dirty rectangle: the region hint first, and the copy from then on
    words(w, BUF, &[1, BUF + 0x100, 0, 0]);
    words(w, BUF + 0x100, &[2, 3, 10, 12]);
    assert_eq!(present(w.t, &w.g, sc, 0, 0, BUF), Ok(hr::S_OK));
    assert_eq!(
        ex.take(),
        [
            "PresentRegion 2 3 10 12".to_string(),
            format!("Present 1 {HWND:#x} 0 {stretch:#x}")
        ]
    );
    words(w, BUF, &[1, BUF + 0x100, BUF + 0x200, 0]);
    assert_eq!(present(w.t, &w.g, sc, 0, 0, BUF), Ok(hr::S_OK));
    assert_eq!(ex.take().len(), 1, "a scroll rectangle presents everything");
    assert_eq!(get_last_present_count(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 3);
    assert_eq!(get_frame_statistics(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(BUF), 3);
    assert_eq!(w.g.peek_u32(BUF + 4), 60, "queued for the current vblank");
    assert_eq!(w.g.peek_u32(BUF + 8), 60);
    assert_eq!(get_frame_statistics(w.t, &w.g, sc, 0), Ok(hr::E_INVALIDARG));
}

#[test]
fn a_buffer_made_by_present_keeps_the_device_count_balanced() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let live = w.t.live();
    let (face, sc) = s.chain(1, effect::DISCARD, 0);
    let device = w.count(s.dev.device_face);
    assert_eq!(present(w.t, &w.g, sc, 0, 0, 0), Ok(hr::S_OK));
    assert_eq!(w.count(s.dev.device_face), device);
    let b = s.buffer(sc, 0);
    assert_eq!(w.count(s.dev.device_face), device + 1, "the app's buffer");
    assert_eq!(w.app_release(b), 0);
    assert_eq!(w.count(s.dev.device_face), device);
    assert_eq!(w.app_release(face), 0);
    assert_eq!(w.t.live(), live, "the buffer went with its swap chain");

    let (face, sc) = s.chain(1, effect::DISCARD, 0);
    assert_eq!(present(w.t, &w.g, sc, 0, 0, 0), Ok(hr::S_OK));
    assert_eq!(w.t.live(), live + 2, "the swap chain and its buffer");
    assert_eq!(w.app_release(face), 0);
    assert_eq!(w.t.live(), live, "so did one the app never got");
    assert_eq!(w.count(s.dev.device_face), device - 1);
}

/// The parity cases (present_flags::parity) through this swap chain: each Present carries the
/// buffer model com.rs's swap chain carries for the same calls (its com/flipmodel_tests).
#[test]
fn parity_cases_carry_the_same_flip_model_as_com() {
    use pf::parity::{CASES, Call};
    for (n, &(fx, count, calls)) in CASES.iter().enumerate() {
        let ex = Logged::default();
        let s = setup(&ex);
        let w = &s.w;
        let (_, sc) = s.chain(count, fx, 0);
        for (k, c) in calls.iter().enumerate() {
            let (want, params) = match *c {
                Call::Present(want) => (want, 0),
                Call::Dirty(want) => {
                    words(w, BUF, &[1, BUF + 0x100, 0, 0]);
                    words(w, BUF + 0x100, &[2, 3, 10, 12]);
                    (want, BUF)
                }
                Call::GetBuffer(i, ok) => {
                    put_iid(w, IID, "ID3D11Texture2D");
                    let r = get_buffer(w.t, &w.g, sc, i, IID, OUT2);
                    assert_eq!(r == Ok(hr::S_OK), ok, "case {n} call {k}: GetBuffer({i})");
                    if ok {
                        w.app_release(w.g.peek_u32(OUT2));
                    }
                    continue;
                }
                Call::Resize => {
                    assert_eq!(
                        resize_buffers(w.t, &w.g, sc, 0, 64, 32, 0, 0),
                        Ok(hr::S_OK),
                        "case {n} call {k}"
                    );
                    continue;
                }
            };
            ex.take();
            assert_eq!(present(w.t, &w.g, sc, 0, 0, params), Ok(hr::S_OK));
            let flags = ex
                .take()
                .iter()
                .find_map(|l| {
                    let f = l.strip_prefix("Present ")?.rsplit(' ').next()?;
                    u32::from_str_radix(f.trim_start_matches("0x"), 16).ok()
                })
                .expect("a Present recorded");
            assert_eq!(pf::flip(flags), want, "case {n} call {k}");
        }
    }
}

#[test]
fn a_discard_swap_chain_presents_everything() {
    let ex = Logged::default();
    let s = setup(&ex);
    let w = &s.w;
    let (_, sc) = s.chain(1, effect::DISCARD, 0);
    words(w, BUF, &[1, BUF + 0x100, 0, 0]);
    words(w, BUF + 0x100, &[2, 3, 10, 12]);
    assert_eq!(present(w.t, &w.g, sc, 0, 0, BUF), Ok(hr::S_OK));
    assert!(ex.take().iter().all(|c| !c.starts_with("PresentRegion")));
}

#[test]
fn present_never_blocks_on_the_frame_latency() {
    let ex = Logged::asynk();
    let s = setup(&ex);
    let w = &s.w;
    let (_, sc) = s.chain(2, effect::FLIP_DISCARD, 0);
    for _ in 0..3 {
        assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Ok(hr::S_OK));
    }
    let first = 1;
    assert_eq!(
        present(w.t, &w.g, sc, 1, 0, 0),
        Err(Stop::Fence(first, 0)),
        "a 4th frame in flight would wait for the 1st"
    );
    assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Err(Stop::Fence(first, 0)));
    ex.complete();
    let before = ex
        .take()
        .iter()
        .filter(|c| c.starts_with("Present "))
        .count();
    assert_eq!(before, 3, "the stopped calls recorded nothing");
    assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Ok(hr::S_OK), "the retry");
    assert_eq!(ex.waits.load(Ordering::SeqCst), 0, "no blocking wait");
    // the device's latency (IDXGIDevice1::SetMaximumFrameLatency) bounds it
    lock_of(w.t, sc)
        .unwrap()
        .unwrap()
        .device()
        .unwrap()
        .max_latency = 1;
    ex.complete();
    assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Ok(hr::S_OK));
    assert!(matches!(
        present(w.t, &w.g, sc, 1, 0, 0),
        Err(Stop::Fence(..))
    ));
    ex.complete();
    assert_eq!(present(w.t, &w.g, sc, 1, 0, 0), Ok(hr::S_OK));
    assert_eq!(ex.waits.load(Ordering::SeqCst), 0);
    assert_eq!(get_last_present_count(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 6);
}

#[test]
fn waitable_swap_chains_have_their_own_latency() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (_, plain) = s.chain(2, effect::FLIP_DISCARD, 0);
    assert_eq!(
        set_maximum_frame_latency(w.t, plain, 2),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    assert_eq!(
        get_maximum_frame_latency(w.t, &w.g, plain, OUT2),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
    let (_, sc) = s.chain(2, effect::FLIP_DISCARD, FLAG_WAITABLE);
    assert_eq!(get_maximum_frame_latency(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 1, "DXGI starts them at 1");
    assert_eq!(set_maximum_frame_latency(w.t, sc, 4), Ok(hr::S_OK));
    assert_eq!(get_maximum_frame_latency(w.t, &w.g, sc, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), 4);
    for n in [0, 17] {
        assert_eq!(
            set_maximum_frame_latency(w.t, sc, n),
            Ok(hr::DXGI_ERROR_INVALID_CALL)
        );
    }
    assert_eq!(get_frame_latency_waitable_object(w.t, sc), Ok(0));
    assert_eq!(gpu_frames(0, None, false), 3);
    assert_eq!(gpu_frames(2, Some(1), false), 2, "LQ1 off: the device's");
    assert_eq!(gpu_frames(0, Some(1), true), 2, "LQ1: at least 2");
}

#[test]
fn parents_and_devices() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (_, sc) = s.chain(1, effect::DISCARD, 0);
    put_iid(w, IID, "IDXGIFactory2");
    assert_eq!(get_parent(w.t, &w.g, sc, IID, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), s.f.face);
    assert_eq!(w.count(s.f.face), 3);
    put_iid(w, IID, "IUnknown");
    assert_eq!(get_device(w.t, &w.g, sc, IID, OUT2), Ok(hr::S_OK));
    assert_eq!(w.g.peek_u32(OUT2), s.dev.device_face);
    assert_eq!(w.count(s.dev.device_face), 4);
    put_iid(w, IID, "IDXGIDevice");
    assert_eq!(get_device(w.t, &w.g, sc, IID, OUT2), Ok(hr::S_OK));
    assert_eq!(
        w.g.peek_u32(OUT2),
        s.dev.device_face + 16,
        "the IDXGIDevice face"
    );
    assert_eq!(get_parent(w.t, &w.g, sc, 0, OUT2), Ok(hr::E_POINTER));
    assert_eq!(
        get_containing_output(w.t, &w.g, sc, 0),
        Ok(hr::DXGI_ERROR_INVALID_CALL)
    );
}

#[test]
fn guest_faults_stop_before_anything_is_made() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let (_, sc) = s.chain(2, effect::FLIP_DISCARD, 0);
    w.g.unmap(BAD, 0x1000);
    w.g.protect(0x13_0400, 4);
    let ro = 0x13_0400;
    let live = w.t.live();
    let f = s.f.factory;
    let dev = s.dev.device_face;
    assert!(matches!(
        create_swap_chain_for_hwnd(w.t, &w.g, f, dev, HWND, BAD, 0, 0, OUT),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
    desc1(w, 64, 32, 2, effect::FLIP_DISCARD, 0);
    assert!(matches!(
        create_swap_chain_for_hwnd(w.t, &w.g, f, dev, HWND, DESC, BAD, 0, OUT),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        create_swap_chain_for_hwnd(w.t, &w.g, f, dev, HWND, DESC, 0, 0, ro),
        Err(Stop::Av(x)) if x.write
    ));
    assert!(matches!(
        create_swap_chain(w.t, &w.g, f, dev, BAD, OUT),
        Err(Stop::Av(_))
    ));
    words(w, FULL, &[60, 1, 0, 0, 1]);
    assert_eq!(
        create_swap_chain_for_hwnd(w.t, &w.g, f, BAD, HWND, DESC, FULL, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "an unreadable device is not ours"
    );
    put_iid(w, IID, "ID3D11Texture2D");
    assert!(matches!(
        get_buffer(w.t, &w.g, sc, 0, BAD, OUT2),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        get_buffer(w.t, &w.g, sc, 0, IID, ro),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        present(w.t, &w.g, sc, 0, 0, BAD),
        Err(Stop::Av(_))
    ));
    words(w, BUF, &[2, BAD - 16, 0, 0]);
    assert!(matches!(
        present(w.t, &w.g, sc, 0, 0, BUF),
        Err(Stop::Av(x)) if x.addr == BAD
    ));
    assert_eq!(w.t.live(), live, "no buffer was made");
    for f in [
        get_desc,
        get_desc1,
        get_frame_statistics,
        get_containing_output,
    ] {
        assert!(matches!(f(w.t, &w.g, sc, BAD), Err(Stop::Av(_))));
    }
    assert!(matches!(
        get_fullscreen_state(w.t, &w.g, sc, BAD, 0),
        Err(Stop::Av(_))
    ));
    assert!(matches!(
        get_parent(w.t, &w.g, sc, BAD, OUT2),
        Err(Stop::Av(_))
    ));
}

#[test]
fn stale_swap_chains_are_refused() {
    let s = setup(&crate::exec::Drain);
    let w = &s.w;
    let stale = Handle::new(900, 1);
    assert_eq!(present(w.t, &w.g, stale, 0, 0, 0), Ok(hr::E_INVALIDARG));
    assert_eq!(
        resize_buffers(w.t, &w.g, stale, 0, 0, 0, 0, 0),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        get_buffer(w.t, &w.g, s.dev.device, 0, 0, 0),
        Ok(hr::E_INVALIDARG),
        "a device is no swap chain"
    );
}

#[test]
fn get_containing_output_locks_the_devices_adapter_in_its_own_factory() {
    let w = World::new();
    let f1 = factory(&w);
    assert_eq!(
        dxgi::enum_adapters(w.t, &w.g, f1.factory, 0, OUT),
        Ok(hr::S_OK)
    );
    let a1_face = w.g.peek_u32(OUT);
    let a1 = handle(&w, a1_face);
    assert_eq!(dxgi::enum_outputs(w.t, &w.g, a1, 0, OUT2), Ok(hr::S_OK));
    let o1_face = w.g.peek_u32(OUT2);
    let dev = crate::device::create_device_owning(
        w.t,
        &w.g,
        &w.slab,
        &crate::exec::Drain,
        level::L11_0,
        0,
        false,
        None,
        Some(a1),
    )
    .unwrap();
    let f2 = factory(&w);
    desc1(&w, 64, 32, 2, effect::FLIP_DISCARD, 0);
    assert_eq!(
        create_swap_chain_for_hwnd(
            w.t,
            &w.g,
            f2.factory,
            dev.device_face,
            HWND,
            DESC,
            0,
            0,
            OUT
        ),
        Ok(hr::S_OK)
    );
    let sc = handle(&w, w.g.peek_u32(OUT));
    assert_eq!(get_containing_output(w.t, &w.g, sc, BUF), Ok(hr::S_OK));
    assert_eq!(
        w.g.peek_u32(BUF),
        o1_face,
        "uses the device's adapter from factory 1, not factory 2"
    );
    assert_eq!(w.count(o1_face), 2);
}
