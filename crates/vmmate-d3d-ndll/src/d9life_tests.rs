//! D9N §6f S2: the Release-to-0 cascade with textures released last, the bound-surface cycle and a
//! 4-thread stress of setters, Release and a rebuild of the bindings, on the mock guest.
use vmmate_d3d9::format::d3dfmt;

use crate::d3d9::core::pool;
use crate::d9dev::tests::BLOCK;
use crate::d9state::tests::T;
use crate::guest::Guest;

const OUT: u32 = 0x13_f000;

fn create_texture(t: &T) -> u32 {
    assert_eq!(
        t.call(
            "CreateTexture",
            &[64, 64, 0, 0, d3dfmt::A8R8G8B8, pool::MANAGED, OUT, 0]
        ),
        0
    );
    t.words(OUT, 1)[0]
}

#[test]
fn the_device_released_first_dies_with_its_last_texture() {
    let t = T::new();
    let tex: Vec<u32> = (0..3).map(|_| create_texture(&t)).collect();
    assert_eq!(t.call("SetTexture", &[0, tex[0]]), 0);
    assert_eq!(
        t.call("CreateVertexBuffer", &[256, 0, 0x2, pool::MANAGED, OUT, 0]),
        0
    );
    let vb = t.words(OUT, 1)[0];
    assert_eq!(t.call("SetStreamSource", &[0, vb, 0, 12]), 0);
    assert_eq!(
        t.w.app_release(vb),
        0,
        "its stream binding is an internal hold"
    );
    assert_eq!(t.w.app_release(t.face), 3, "the textures keep the device");
    assert!(t.live(t.dev));
    assert_eq!(t.w.app_release(tex[2]), 0);
    assert_eq!(t.w.app_release(tex[1]), 0);
    assert!(t.live(t.dev));
    assert_eq!(t.w.tail.take(), None);
    assert_eq!(t.w.app_release(tex[0]), 0);
    assert!(
        t.w.t.peek(t.dev).is_none(),
        "the last texture's Release destroyed the device"
    );
    assert_eq!(
        t.w.tail.take(),
        Some(BLOCK),
        "with the device's WAKE TEARDOWN"
    );
}

#[test]
fn a_device_kept_only_by_bound_app_surfaces_is_freed_by_its_release() {
    let t = T::new();
    let f = d3dfmt::A8R8G8B8;
    assert_eq!(
        t.call("CreateRenderTarget", &[64, 64, f, 0, 0, 0, OUT, 0]),
        0
    );
    let rt = t.words(OUT, 1)[0];
    assert_eq!(t.call("SetRenderTarget", &[1, rt]), 0);
    assert_eq!(t.w.count(rt), 2, "the binding's public count");
    let cross_at = t.w.g.peek_u32(t.face + 4) + vmmate_d3d_w64abi::d9::CROSS_AT;
    assert_eq!(
        t.w.g.peek_u32(cross_at),
        1,
        "one app surface bound: the thunk crosses at 1"
    );
    assert_eq!(t.w.app_release(rt), 1);
    // the app's last device reference: the thunk crosses at cross_at (1 bound app surface)
    let n = t.w.count(t.face);
    assert_eq!(n, 2, "the app's and the surface's");
    t.w.app_release(t.face);
    assert_eq!(t.w.count(t.face), 1);
    let left = t.w.call(2, &[t.face]);
    assert_eq!(left, 0, "the bindings went with the device");
    assert!(t.w.t.peek(t.dev).is_none());
    assert_eq!(t.w.tail.take(), Some(BLOCK));
}

fn id(iface: &str, name: &str) -> u16 {
    vmmate_d3d_w64abi::methods::METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16
}

/// One call on the thread's own stack area; a contended lock is taken again (the wait stub's
/// retry).
fn call_at(w: Shared<'_>, esp: u32, id: u16, words: &[u32]) -> u32 {
    let b: Vec<u8> = [0xdead_beef]
        .iter()
        .chain(words)
        .flat_map(|x: &u32| x.to_le_bytes())
        .collect();
    loop {
        w.g.poke(esp, &b);
        let r = crate::dispatch::call(w.t, w.g, id, esp, None);
        crate::d9arena::take_teardown(true);
        match r {
            Ok(r) => return r,
            Err(crate::call::Stop::Lock(_)) => std::thread::yield_now(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

/// The thunk's AddRef (+1) or Release (-1, crossing at 0) on face's count word.
fn thunk(w: Shared<'_>, esp: u32, face: u32, add: bool) {
    let at = w.g.peek_u32(face + 4);
    // SAFETY: the face's count word is an arena word (Arena::host).
    let c = unsafe { &*(w.g.host(at) as usize as *const std::sync::atomic::AtomicU32) };
    if add {
        c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    } else if c.fetch_sub(1, std::sync::atomic::Ordering::SeqCst) == 1 {
        call_at(w, esp, 2, &[face]);
    }
}

#[test]
fn four_threads_of_setters_releases_and_rebinds_keep_the_counts() {
    let t = T::new();
    let tex: Vec<u32> = (0..4).map(|_| create_texture(&t)).collect();
    let (dev, w) = (t.face, &t.w);
    // a World9 is one thread's; the threads share only its table and guest memory
    let shared = Shared { t: w.t, g: &w.g };
    std::thread::scope(|s| {
        for i in 0..4u32 {
            let tex = tex.clone();
            s.spawn(move || {
                let w = shared;
                let esp = 0x13_8100 + 0x100 * i;
                let set_texture = id("IDirect3DDevice9", "SetTexture");
                let set_rs = id("IDirect3DDevice9", "SetRenderState");
                for k in 0..200u32 {
                    let x = tex[((i + k) % 4) as usize];
                    thunk(w, esp, x, true);
                    assert_eq!(call_at(w, esp, set_texture, &[dev, i, x]), 0);
                    assert_eq!(call_at(w, esp, set_rs, &[dev, 7, k & 1]), 0);
                    if k % 5 == 0 {
                        assert_eq!(call_at(w, esp, set_texture, &[dev, i, 0]), 0);
                    }
                    thunk(w, esp, x, false);
                }
            });
        }
    });
    for &x in &tex {
        assert_eq!(t.w.count(x), 1, "the app's own reference is left");
    }
    for i in 0..4u32 {
        assert_eq!(t.call("SetTexture", &[i, 0]), 0);
    }
    let held: Vec<Option<u32>> = t.with(|g| {
        let objs = g.objs();
        objs.handles()
            .iter()
            .filter(|(_, k)| *k == crate::table::Kind::Texture9)
            .map(|(h, _)| objs.body(*h).map(|(_, b)| b.holds))
            .collect()
    });
    assert_eq!(held, vec![Some(0); 4]);
    for &x in &tex {
        assert_eq!(t.w.app_release(x), 0);
    }
    assert!(t.live(t.dev));
}

/// The parts of a World9 its threads share: its table and its guest memory, both Sync.
#[derive(Clone, Copy)]
struct Shared<'a> {
    t: &'static crate::table::Table,
    g: &'a crate::guest::Arena,
}
