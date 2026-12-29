//! D9N §6f S2 group 3: the Create* rows on the mock guest, with com.rs's answers.
use super::*;
use crate::d9state::tests::{BUF, T};

const OUT: u32 = 0x13_f000;

fn face(t: &T) -> u32 {
    t.words(OUT, 1)[0]
}

#[test]
fn textures_buffers_and_surfaces_are_made_with_one_public_count() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let dev_count = t.w.count(t.face);
    let fmt = d3dfmt::A8R8G8B8;
    assert_eq!(
        t.call("CreateTexture", &[64, 64, 0, 0, fmt, pool::MANAGED, OUT, 0]),
        0
    );
    let tex = face(&t);
    assert_ne!(tex, 0);
    assert_eq!(t.w.count(tex), 1);
    assert_eq!(
        t.w.count(t.face),
        dev_count + 1,
        "a child counts on its device"
    );
    assert_eq!(
        t.call("CreateTexture", &[64, 64, 0, 0, fmt, pool::MANAGED, 0, 0]),
        hr::E_POINTER
    );
    assert_eq!(
        t.call(
            "CreateTexture",
            &[64, 64, 0, 0, 0x1234, pool::MANAGED, OUT, 0]
        ),
        ic
    );
    assert_eq!(
        t.call("CreateCubeTexture", &[32, 1, 0, fmt, pool::DEFAULT, OUT, 0]),
        0
    );
    assert_eq!(
        t.call(
            "CreateVolumeTexture",
            &[16, 16, 4, 1, 0, fmt, pool::SYSTEMMEM, OUT, 0]
        ),
        0
    );
    assert_eq!(
        t.call("CreateVertexBuffer", &[256, 0, 0, pool::MANAGED, OUT, 0]),
        0
    );
    assert_eq!(
        t.call("CreateVertexBuffer", &[0, 0, 0, pool::MANAGED, OUT, 0]),
        ic
    );
    assert_eq!(
        t.call(
            "CreateIndexBuffer",
            &[256, 0, d3dfmt::INDEX16, pool::DEFAULT, OUT, 0]
        ),
        0
    );
    assert_eq!(
        t.call("CreateIndexBuffer", &[256, 0, fmt, pool::DEFAULT, OUT, 0]),
        ic
    );
    assert_eq!(
        t.call("CreateRenderTarget", &[64, 64, fmt, 0, 0, 1, OUT, 0]),
        0
    );
    assert_eq!(
        t.call("CreateRenderTarget", &[64, 64, fmt, 4, 0, 0, OUT, 0]),
        D3DERR_NOTAVAILABLE
    );
    assert_eq!(
        t.call(
            "CreateDepthStencilSurface",
            &[64, 64, d3dfmt::D24S8, 0, 0, 0, OUT, 0]
        ),
        0
    );
    assert_eq!(
        t.call(
            "CreateOffscreenPlainSurface",
            &[64, 64, fmt, pool::SYSTEMMEM, OUT, 0]
        ),
        0
    );
    let s = face(&t);
    assert_eq!(t.w.app_release(s), 0);
    assert_eq!(t.w.app_release(tex), 0);
}

#[test]
fn a_shared_handle_follows_oc9() {
    let t = T::new();
    let fmt = d3dfmt::A8R8G8B8;
    t.poke(BUF, &[0]);
    t.poke(OUT, &[0xdead_beef]);
    assert_eq!(
        t.call(
            "CreateTexture",
            &[64, 64, 1, 0, fmt, pool::DEFAULT, OUT, BUF]
        ),
        D3DERR_INVALIDCALL,
        "no shared resources without D3D9Ex"
    );
    assert_eq!(face(&t), 0, "the out pointer is NULL after the refusal");
    assert_eq!(
        t.call("CreateVertexBuffer", &[64, 0, 0, pool::DEFAULT, OUT, BUF]),
        D3DERR_NOTAVAILABLE
    );
}

#[test]
fn declarations_and_shaders_are_read_to_their_end() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    // POSITION float3 at 0, then D3DDECL_END
    t.poke(BUF, &[0x0000_0000, 0x0000_0002, 0x0000_00ff, 0x0000_0011]);
    assert_eq!(t.call("CreateVertexDeclaration", &[BUF, OUT]), 0);
    assert_ne!(face(&t), 0);
    assert_eq!(t.call("CreateVertexDeclaration", &[0, OUT]), ic);
    assert_eq!(t.call("CreateVertexDeclaration", &[BUF, 0]), ic);
    t.poke(BUF, &[0xfffe_0200, 0x0000_ffff]);
    assert_eq!(t.call("CreateVertexShader", &[BUF, OUT]), 0);
    assert_eq!(
        t.call("CreatePixelShader", &[BUF, OUT]),
        ic,
        "a vertex shader"
    );
    t.poke(BUF + 0x40, &[0xffff_0200, 0x0000_ffff]);
    assert_eq!(t.call("CreatePixelShader", &[BUF + 0x40, OUT]), 0);
    assert_eq!(t.call("CreateVertexShader", &[0, OUT]), ic);
    // no end token before the end of guest memory: refused, never read past it
    let n = 0x200;
    let junk: Vec<u32> = vec![0x0100_0001; n];
    t.poke(BUF, &junk);
    let _ = t.call("CreateVertexShader", &[BUF, OUT]);
}

#[test]
fn queries_and_state_blocks() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    assert_eq!(
        t.call("CreateQuery", &[8, 0]),
        0,
        "a NULL out asks for support"
    );
    assert_eq!(t.call("CreateQuery", &[1, 0]), D3DERR_NOTAVAILABLE);
    assert_eq!(t.call("CreateQuery", &[8, OUT]), 0);
    assert_eq!(t.call("CreateStateBlock", &[7, OUT]), ic);
    assert_eq!(t.call("CreateStateBlock", &[1, 0]), ic);
    let (tex, tf) = t.texture();
    assert_eq!(t.call("SetTexture", &[0, tf]), 0);
    assert_eq!(t.holds(tex), Some(1));
    assert_eq!(t.call("CreateStateBlock", &[1, OUT]), 0);
    assert_eq!(
        t.holds(tex),
        Some(2),
        "the block holds the texture it captured"
    );
    let sbf = face(&t);
    assert_eq!(t.call("EndStateBlock", &[OUT]), ic, "not recording");
    assert_eq!(t.call("BeginStateBlock", &[]), 0);
    assert_eq!(t.call("BeginStateBlock", &[]), ic);
    assert_eq!(t.call("CreateStateBlock", &[1, OUT]), ic, "recording");
    assert_eq!(t.call("SetTexture", &[1, tf]), 0);
    assert_eq!(t.holds(tex), Some(3), "the recording holds it");
    assert_eq!(t.call("EndStateBlock", &[0]), ic);
    assert_eq!(t.call("EndStateBlock", &[OUT]), 0);
    assert_eq!(t.holds(tex), Some(3), "the hold moved to the block");
    assert_eq!(t.w.app_release(face(&t)), 0);
    assert_eq!(t.holds(tex), Some(2));
    assert_eq!(t.w.app_release(sbf), 0);
    assert_eq!(t.holds(tex), Some(1));
}

#[test]
fn a_converted_declaration_reads_its_record_up_to_its_length() {
    let t = T::new();
    let ic = D3DERR_INVALIDCALL;
    let rec = BUF + 0x100;
    let conv = |els: u32, len: u32, out: u32| {
        t.poke(rec, &[els, len, out]);
        t.with(|guard| create_converted_decl(&t.w.g, guard, &[rec]).unwrap())
    };
    t.poke(BUF, &[0x0000_0000, 0x0000_0002, 0x0000_00ff, 0x0000_0011]);
    t.poke(OUT, &[0]);
    assert_eq!(conv(BUF, 16, OUT), 0);
    assert_ne!(face(&t), 0);
    assert_eq!(
        t.with(|guard| create_converted_decl(&t.w.g, guard, &[0]).unwrap()),
        ic
    );
    assert_eq!(conv(0, 16, OUT), ic);
    assert_eq!(conv(BUF, 16, 0), ic);
    assert_eq!(conv(BUF, 0, OUT), ic);
    assert_eq!(
        conv(BUF, 12, OUT),
        ic,
        "a length that is not whole elements"
    );
    assert_eq!(
        conv(BUF, (fvf::DECL_READ_MAX as u32 + 1) * 8, OUT),
        ic,
        "more elements than a declaration holds"
    );
    assert_ne!(
        conv(BUF, 8, OUT),
        0,
        "the end element lies past the length: never read"
    );
}
