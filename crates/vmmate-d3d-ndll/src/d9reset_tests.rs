//! D9N §6f S2b: the Reset steps on the mock guest: the RESETTING owner rule,
//! the D3D9 give-up and DEFAULT-pool check, the rebuilt swap chain, and D3D9Ex's L6 answer.
use vmmate_d3d_w64abi::d9::private as p;
use vmmate_d3d_w64abi::methods::METHODS;
use vmmate_d3d9::format::d3dfmt;

use super::*;
use crate::call::Stop;
use crate::d9dev::tests::{BLOCK, World9, params};
use crate::d9state::tests::{BUF, T};
use crate::guest::Arena;
use crate::table::Table;

const OUT: u32 = 0x13_f000;
const OUT2: u32 = 0x13_f010;
const WORD: u32 = BLOCK + d9::RESETTING;

fn id(iface: &str, name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

/// A private step through PRIVATE_CALL on this thread's own stack area.
fn step(t: &'static Table, g: &Arena, esp: u32, id: u16, face: u32, arg: u32) -> Res {
    let b: Vec<u8> = [0xdead_beef, face, arg]
        .iter()
        .flat_map(|x: &u32| x.to_le_bytes())
        .collect();
    g.poke(esp, &b);
    let r = crate::d9dispatch::private(t, g, id, esp);
    crate::d9arena::take_teardown(true);
    r
}

fn waits_on_resetting(g: &Arena, r: Res) -> bool {
    matches!(r, Err(Stop::Lock(c)) if c.word == g.host(WORD))
}

#[test]
fn a_reset_holds_other_threads_until_it_settles() {
    let t = T::new();
    let (tb, g, face) = (t.w.t, &t.w.g, t.face);
    assert_eq!(step(tb, g, 0x13_8100, p::RESET_PREPARE, face, 0), Ok(0));
    assert_eq!(g.peek_u32(WORD), BUSY);
    assert_eq!(
        t.call("SetRenderState", &[7, 1]),
        0,
        "the owner's own calls go ahead (its WndProc)"
    );
    std::thread::scope(|s| {
        s.spawn(|| {
            let r = step(tb, g, 0x13_8200, p::DRAIN, face, 0);
            assert!(waits_on_resetting(g, r), "{r:?}");
            let r = step(tb, g, 0x13_8200, p::RESET_SETTLE, face, 0);
            assert!(
                waits_on_resetting(g, r),
                "another thread's SETTLE waits too"
            );
        });
    });
    assert_eq!(g.peek_u32(WORD), BUSY);
    assert_eq!(step(tb, g, 0x13_8100, p::RESET_SETTLE, face, 0), Ok(0));
    assert_eq!(g.peek_u32(WORD), 0);
    std::thread::scope(|s| {
        s.spawn(|| assert_eq!(step(tb, g, 0x13_8200, p::DRAIN, face, 0), Ok(0)));
    });
}

#[test]
fn failed_clears_resetting_only_for_its_owner_and_a_nested_reset_is_refused() {
    let t = T::new();
    let (tb, g, face) = (t.w.t, &t.w.g, t.face);
    let me = 0x13_8100;
    assert_eq!(
        step(tb, g, me, p::RESET_FAILED, face, 0),
        Ok(0),
        "PREPARE failed before it took RESETTING: nothing to clear"
    );
    assert_eq!(g.peek_u32(WORD), 0);
    assert_eq!(step(tb, g, me, p::RESET_PREPARE, face, 0), Ok(0));
    assert_eq!(
        step(tb, g, me, p::RESET_PREPARE, face, 0),
        Ok(D3DERR_INVALIDCALL),
        "a nested Reset from the owner thread (its WndProc)"
    );
    assert_eq!(step(tb, g, me, p::RESET_FAILED, face, 0), Ok(0));
    assert_eq!(
        g.peek_u32(WORD),
        BUSY,
        "the nested Reset's FAILED keeps the outer one's RESETTING"
    );
    std::thread::scope(|s| {
        s.spawn(|| {
            let r = step(tb, g, 0x13_8200, p::RESET_PREPARE, face, 0);
            assert!(waits_on_resetting(g, r), "a second thread's Reset waits");
        });
    });
    assert_eq!(step(tb, g, me, p::RESET_FAILED, face, 0), Ok(0));
    assert_eq!(g.peek_u32(WORD), 0, "the owner's FAILED clears it");
    std::thread::scope(|s| {
        s.spawn(|| {
            let esp = 0x13_8200;
            assert_eq!(step(tb, g, esp, p::RESET_PREPARE, face, 0), Ok(0));
            assert_eq!(step(tb, g, esp, p::RESET_FAILED, face, 0), Ok(0));
        });
    });
    assert_eq!(g.peek_u32(WORD), 0);
}

#[test]
fn a_d3d9_reset_gives_up_bindings_waits_for_default_resources_and_rebuilds() {
    let t = T::new();
    let (tb, g, face) = (t.w.t, &t.w.g, t.face);
    let me = 0x13_8100;
    let fmt = d3dfmt::A8R8G8B8;
    assert_eq!(
        t.call("CreateTexture", &[64, 64, 1, 0, fmt, pool::DEFAULT, OUT, 0]),
        0
    );
    let tex = t.words(OUT, 1)[0];
    assert_eq!(
        t.call("CreateRenderTarget", &[64, 64, fmt, 0, 0, 1, OUT2, 0]),
        0
    );
    let rt = t.words(OUT2, 1)[0];
    assert_eq!(t.call("SetRenderTarget", &[1, rt]), 0);
    assert_eq!(t.call("SetTexture", &[0, tex]), 0);
    let rt_count = t.w.count(rt);
    assert_eq!(t.call("GetBackBuffer", &[0, 0, 0, OUT]), 0);
    let old_bb = t.words(OUT, 1)[0];
    assert_eq!(t.w.app_release(old_bb), 0);
    assert_eq!(step(tb, g, me, p::RESET_PREPARE, face, 0), Ok(0));
    assert_eq!(
        t.w.count(rt),
        rt_count - 1,
        "target 1's device reference is given up"
    );
    let mut pp = params();
    pp[0] = 320;
    pp[1] = 200;
    t.poke(BUF, &pp);
    assert_eq!(
        step(tb, g, me, p::RESET_REBUILD, face, BUF),
        Ok(D3DERR_INVALIDCALL),
        "the app holds DEFAULT-pool resources"
    );
    assert_eq!(t.w.app_release(tex), 0);
    assert_eq!(t.w.app_release(rt), 0);
    assert_eq!(step(tb, g, me, p::RESET_REBUILD, face, BUF), Ok(0));
    assert_eq!(step(tb, g, me, p::RESET_SETTLE, face, 0), Ok(0));
    assert_eq!(g.peek_u32(WORD), 0);
    assert_eq!(t.call("GetBackBuffer", &[0, 0, 0, OUT]), 0);
    let bb = t.words(OUT, 1)[0];
    assert_ne!(bb, old_bb, "a new back buffer");
    let desc = BUF + 0x100;
    assert_eq!(t.w.call(id("IDirect3DSurface9", "GetDesc"), &[bb, desc]), 0);
    assert_eq!(t.words(desc + 24, 2), [320, 200]);
    assert_eq!(t.w.app_release(bb), 0);
}

#[test]
fn a_d3d9ex_reset_keeps_its_resources_and_an_old_back_buffer_lives_on() {
    let w = World9::new();
    crate::d9arena::HOST_ARM.set(true);
    let c = w.device(true);
    let (tb, g, face) = (w.t, &w.g, c.face);
    let me = 0x13_8100;
    let dev = |name: &str, a: &[u32]| {
        let mut words = vec![face];
        words.extend(a);
        w.call(id("IDirect3DDevice9", name), &words)
    };
    let fmt = d3dfmt::A8R8G8B8;
    assert_eq!(
        dev("CreateTexture", &[64, 64, 1, 0, fmt, pool::DEFAULT, OUT, 0]),
        0
    );
    let tex = g.peek_u32(OUT);
    assert_eq!(dev("GetBackBuffer", &[0, 0, 0, OUT2]), 0);
    let old_bb = g.peek_u32(OUT2);
    assert_eq!(step(tb, g, me, p::RESET_PREPARE, face, 0), Ok(0));
    let mut pp = params();
    pp[0] = 320;
    pp[1] = 200;
    let b: Vec<u8> = pp.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(BUF, &b);
    assert_eq!(
        step(tb, g, me, p::RESET_REBUILD, face, BUF),
        Ok(0),
        "L6: no DEFAULT-pool check on D3D9Ex"
    );
    assert_eq!(step(tb, g, me, p::RESET_SETTLE, face, 0), Ok(0));
    assert_eq!(w.count(old_bb), 1, "the app's old back buffer lives on");
    assert_eq!(dev("GetBackBuffer", &[0, 0, 0, OUT2]), 0);
    assert_ne!(g.peek_u32(OUT2), old_bb);
    assert_eq!(w.app_release(old_bb), 0);
    assert_eq!(w.app_release(g.peek_u32(OUT2)), 0);
    assert_eq!(w.app_release(tex), 0);
}

#[test]
fn reset_while_a_back_buffers_release_is_pending_waits_for_the_crossing() {
    let t = T::new();
    let (tb, g, face) = (t.w.t, &t.w.g, t.face);
    let me = 0x13_8100;
    let device = t.w.count(t.face);
    assert_eq!(t.call("GetBackBuffer", &[0, 0, 0, OUT]), 0);
    let old_bb = t.words(OUT, 1)[0];
    let (old_h, _) = tb.resolve(g, old_bb).unwrap();
    let mut pp = params();
    pp[0] = 320;
    pp[1] = 200;
    t.poke(BUF, &pp);
    let left = t.w.app_release_and(old_bb, || {
        assert_eq!(step(tb, g, me, p::RESET_PREPARE, face, 0), Ok(0));
        assert_eq!(step(tb, g, me, p::RESET_REBUILD, face, BUF), Ok(0));
        assert!(t.live(old_h));
        assert_eq!(step(tb, g, me, p::RESET_SETTLE, face, 0), Ok(0));
    });
    assert_eq!(left, 0);
    assert!(!t.live(old_h));
    assert_eq!(t.w.count(t.face), device);
}
