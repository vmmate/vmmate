//! D9N §6f S2 group 4: resource methods on the mock guest.
use super::*;
use crate::d3d9::core::{pool, usage};
use crate::d9state::tests::{BUF, T};

const OUT: u32 = 0x13_f000;
const OUT2: u32 = 0x13_f010;

fn create_texture(t: &T, levels: u32, pool_: u32) -> u32 {
    assert_eq!(
        t.call(
            "CreateTexture",
            &[64, 64, levels, 0, d3dfmt::A8R8G8B8, pool_, OUT, 0]
        ),
        0
    );
    t.words(OUT, 1)[0]
}

fn tcall(t: &T, face: u32, iface: &str, name: &str, args: &[u32]) -> u32 {
    let id = vmmate_d3d_w64abi::methods::METHODS
        .iter()
        .position(|m| m.iface == iface && m.name == name)
        .unwrap() as u16;
    let mut w = vec![face];
    w.extend(args);
    t.w.call(id, &w)
}

#[test]
fn a_level_surface_counts_on_its_texture_and_dies_with_it() {
    let t = T::new();
    let tex = create_texture(&t, 0, pool::MANAGED);
    assert_eq!(
        tcall(&t, tex, "IDirect3DBaseTexture9", "GetLevelCount", &[]),
        7
    );
    assert_eq!(
        tcall(&t, tex, "IDirect3DTexture9", "GetSurfaceLevel", &[7, OUT2]),
        D3DERR_INVALIDCALL
    );
    assert_eq!(
        tcall(&t, tex, "IDirect3DTexture9", "GetSurfaceLevel", &[1, OUT2]),
        0
    );
    let s = t.words(OUT2, 1)[0];
    assert_eq!(t.w.count(tex), 2, "the level's AddRef is the texture's");
    assert_eq!(
        tcall(&t, tex, "IDirect3DTexture9", "GetSurfaceLevel", &[1, OUT2]),
        0
    );
    assert_eq!(t.words(OUT2, 1)[0], s, "the same level object");
    assert_eq!(t.w.count(tex), 3);
    assert_eq!(tcall(&t, s, "IDirect3DSurface9", "GetDesc", &[BUF]), 0);
    assert_eq!(
        t.words(BUF, 8),
        vec![d3dfmt::A8R8G8B8, 1, 0, pool::MANAGED, 0, 0, 32, 32]
    );
    // HOST_ARM's CPU copies are host memory above 4 GiB, which no guest pointer reaches: the lock
    // is refused and undone (a second lock would be refused as already locked otherwise)
    for _ in 0..2 {
        assert_eq!(
            tcall(&t, s, "IDirect3DSurface9", "LockRect", &[OUT2, 0, 0]),
            hr::E_OUTOFMEMORY
        );
    }
    assert_eq!(t.w.app_release(s), 2);
    assert_eq!(t.w.app_release(s), 1);
    let dev = t.w.count(t.face);
    assert_eq!(t.w.app_release(tex), 0);
    assert_eq!(
        t.w.count(t.face),
        dev - 1,
        "the texture and its level are gone"
    );
}

#[test]
fn private_data_priority_and_type() {
    let t = T::new();
    let tex = create_texture(&t, 1, pool::MANAGED);
    t.poke(BUF, &[1, 2, 3, 4]);
    t.poke(BUF + 0x20, &[0xaabb_ccdd, 0x1122_3344]);
    assert_eq!(
        tcall(
            &t,
            tex,
            "IDirect3DResource9",
            "SetPrivateData",
            &[BUF, BUF + 0x20, 8, 0]
        ),
        0
    );
    t.poke(OUT, &[4]);
    assert_eq!(
        tcall(
            &t,
            tex,
            "IDirect3DResource9",
            "GetPrivateData",
            &[BUF, BUF + 0x40, OUT]
        ),
        D3DERR_MOREDATA
    );
    assert_eq!(t.words(OUT, 1)[0], 8);
    assert_eq!(
        tcall(
            &t,
            tex,
            "IDirect3DResource9",
            "GetPrivateData",
            &[BUF, BUF + 0x40, OUT]
        ),
        0
    );
    assert_eq!(t.words(BUF + 0x40, 2), vec![0xaabb_ccdd, 0x1122_3344]);
    assert_eq!(
        tcall(&t, tex, "IDirect3DResource9", "FreePrivateData", &[BUF]),
        0
    );
    assert_eq!(
        tcall(&t, tex, "IDirect3DResource9", "FreePrivateData", &[BUF]),
        D3DERR_NOTFOUND
    );
    assert_eq!(tcall(&t, tex, "IDirect3DResource9", "SetPriority", &[5]), 0);
    assert_eq!(tcall(&t, tex, "IDirect3DResource9", "GetPriority", &[]), 5);
    assert_eq!(tcall(&t, tex, "IDirect3DResource9", "GetType", &[]), 3);
    let def = create_texture(&t, 1, pool::DEFAULT);
    assert_eq!(tcall(&t, def, "IDirect3DResource9", "SetPriority", &[5]), 0);
    assert_eq!(
        tcall(&t, def, "IDirect3DResource9", "GetPriority", &[]),
        0,
        "OP-1: not kept"
    );
}

#[test]
fn a_static_buffer_locks_and_describes_itself() {
    let t = T::new();
    assert_eq!(
        t.call("CreateVertexBuffer", &[256, 0, 0x2, pool::MANAGED, OUT, 0]),
        0
    );
    let vb = t.words(OUT, 1)[0];
    // HOST_ARM: a host pointer above 4 GiB is refused and the lock undone
    for _ in 0..2 {
        assert_eq!(
            tcall(&t, vb, "IDirect3DVertexBuffer9", "Lock", &[0, 0, OUT2, 0]),
            hr::E_OUTOFMEMORY
        );
    }
    assert_eq!(
        tcall(&t, vb, "IDirect3DVertexBuffer9", "GetDesc", &[BUF]),
        0
    );
    assert_eq!(
        t.words(BUF, 6),
        vec![d3dfmt::VERTEXDATA, 6, 0, pool::MANAGED, 256, 0x2]
    );
    assert_eq!(
        tcall(&t, vb, "IDirect3DVertexBuffer9", "Lock", &[0, 0, 0, 0]),
        D3DERR_INVALIDCALL
    );
}

#[test]
fn back_buffer_surfaces_answer_their_swap_chain_as_container() {
    let t = T::new();
    assert_eq!(
        t.call("GetRenderTarget", &[0, OUT]),
        0,
        "the implicit back buffer is bound"
    );
    let bb = t.words(OUT, 1)[0];
    let (r, _) = t.w.qi(bb, "IDirect3DSwapChain9");
    assert_eq!(r, hr::E_NOINTERFACE, "a surface is no swap chain");
    let v = crate::iids::IIDS
        .iter()
        .find(|(n, _)| *n == "IDirect3DSwapChain9")
        .unwrap()
        .1;
    let mut b = Vec::new();
    b.extend(((v >> 96) as u32).to_le_bytes());
    b.extend(((v >> 80) as u16).to_le_bytes());
    b.extend(((v >> 64) as u16).to_le_bytes());
    b.extend((v as u64).to_be_bytes());
    t.w.g.poke(BUF, &b);
    assert_eq!(
        tcall(&t, bb, "IDirect3DSurface9", "GetContainer", &[BUF, OUT2]),
        0
    );
    assert_ne!(t.words(OUT2, 1)[0], 0);
}

#[test]
fn exposing_a_level_from_zero_counts_on_its_texture() {
    let t = T::new();
    let dev = t.w.count(t.face);
    for case in 0..3 {
        assert_eq!(
            t.call(
                "CreateTexture",
                &[
                    64,
                    64,
                    1,
                    usage::RENDERTARGET,
                    d3dfmt::A8R8G8B8,
                    pool::DEFAULT,
                    OUT,
                    0,
                ]
            ),
            0
        );
        let tex = t.words(OUT, 1)[0];
        let tex_h = t.w.t.resolve(&t.w.g, tex).unwrap().0;
        assert_eq!(
            tcall(&t, tex, "IDirect3DTexture9", "GetSurfaceLevel", &[0, OUT2]),
            0
        );
        let lvl = t.words(OUT2, 1)[0];
        let lvl_h = t.w.t.resolve(&t.w.g, lvl).unwrap().0;
        assert_eq!(t.call("SetTexture", &[0, tex]), 0);
        assert_eq!(t.w.app_release(tex), 1);
        assert_eq!(t.w.app_release(lvl), 0);
        assert_eq!(t.w.count(tex), 0);
        assert_eq!(t.w.count(t.face), dev);
        match case {
            0 => {
                assert_eq!(tcall(&t, lvl, "IUnknown", "AddRef", &[]), 1);
                assert_eq!(t.w.count(t.face), dev + 1);
                assert_eq!(t.w.app_release(lvl), 0);
            }
            1 => {
                assert_eq!(t.w.qi(lvl, "IDirect3DSurface9"), (hr::S_OK, lvl));
                assert_eq!(t.w.count(t.face), dev + 1);
                assert_eq!(t.w.app_release(lvl), 0);
            }
            _ => {
                assert_eq!(t.call("SetRenderTarget", &[1, lvl]), 0);
                assert_eq!(t.w.count(t.face), dev + 1);
                assert_eq!(t.call("SetRenderTarget", &[1, 0]), 0);
            }
        }
        assert_eq!(t.call("SetTexture", &[0, 0]), 0);
        assert!(!t.live(tex_h), "case {case}");
        assert!(!t.live(lvl_h), "case {case}");
        assert_eq!(t.w.count(t.face), dev, "case {case}");
    }
}

#[test]
fn unbinding_while_a_level_release_is_pending_waits_for_the_crossing() {
    let t = T::new();
    let dev = t.w.count(t.face);
    let tex = create_texture(&t, 1, pool::MANAGED);
    let tex_h = t.w.t.resolve(&t.w.g, tex).unwrap().0;
    assert_eq!(
        tcall(&t, tex, "IDirect3DTexture9", "GetSurfaceLevel", &[0, OUT2]),
        0
    );
    let lvl = t.words(OUT2, 1)[0];
    let lvl_h = t.w.t.resolve(&t.w.g, lvl).unwrap().0;
    assert_eq!(t.call("SetTexture", &[0, tex]), 0);
    assert_eq!(t.w.app_release(tex), 1);
    let left = t.w.app_release_and(lvl, || {
        assert_eq!(t.call("SetTexture", &[0, 0]), 0);
        assert!(t.live(tex_h));
    });
    assert_eq!(left, 0);
    assert!(!t.live(tex_h));
    assert!(!t.live(lvl_h));
    assert_eq!(t.w.count(t.face), dev);
}
