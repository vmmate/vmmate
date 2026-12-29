use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use crate::guest::Arena;

const DESC: u32 = 0x13_0000;
const INIT: u32 = 0x13_0100;
const DATA: u32 = 0x13_1000;
const OUT: u32 = 0x13_0200;

fn words(g: &Arena, at: u32, w: &[u32]) {
    let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(at, &b);
}

fn live_kind(w: &World, face: u32) -> Option<Kind> {
    w.t.peek(Handle(w.g.peek_u32(face + 8))).map(|p| p.kind)
}

#[test]
fn a_buffer_with_initial_data() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[256, 0, 0x1, 0, 0, 0]);
    words(&w.g, INIT, &[DATA, 0, 0]);
    w.g.poke(DATA, &[7; 256]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, INIT, OUT),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    assert_eq!(live_kind(&w, face), Some(Kind::Buffer));
    assert_eq!(w.count(face), 1);
    assert_eq!(w.count(c.device_face), 3, "app + context + buffer");
    let h = Handle(w.g.peek_u32(face + 8));
    get_desc(w.t, &w.g, h, 0x13_0300).unwrap();
    assert_eq!(w.g.peek(0x13_0300, 24), w.g.peek(DESC, 24));
    assert_eq!(w.app_release(face), 0);
    assert!(w.t.peek(h).is_none());
}

#[test]
fn buffer_descriptions_are_checked_as_today() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[0, 0, 0x1, 0, 0, 0]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "size 0"
    );
    words(&w.g, DESC, &[64, 1, 0x1, 0, 0, 0]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "IMMUTABLE needs data"
    );
    words(&w.g, DESC, &[64, 0, 0x1, 0, 0x2, 0]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "shared"
    );
    words(&w.g, DESC, &[64, 0, 0x1, 0, 0, 0]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, 0),
        Ok(hr::S_FALSE),
        "validation only"
    );
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, 0, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), 2, "device and context only");
}

#[test]
fn faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    w.g.unmap(0x13_8000, 0x1000);
    words(&w.g, DESC, &[256, 0, 0x1, 0, 0, 0]);
    assert!(matches!(
        create_buffer(w.t, &w.g, c.device, 0x13_8000, 0, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    words(&w.g, INIT, &[0x13_7f80, 0, 0]);
    assert!(matches!(
        create_buffer(w.t, &w.g, c.device, DESC, INIT, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000 && !f.write
    ));
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.t.live(), 2);
}

#[test]
fn a_foreign_or_stale_device_is_refused() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[64, 0, 0x1, 0, 0, 0]);
    let (ctx, _) = c.context.unwrap();
    assert_eq!(
        create_buffer(w.t, &w.g, ctx, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "not a device"
    );
    assert_eq!(
        create_buffer(w.t, &w.g, Handle::new(900, 1), DESC, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn a_mipmapped_texture2d_array_with_data() {
    let w = World::new();
    let c = w.device();
    // 8x4 R8G8B8A8_UNORM (28), 0 mips (= 4), 2 slices, DEFAULT, SRV
    words(&w.g, DESC, &[8, 4, 0, 2, 28, 1, 0, 0, 0x8, 0, 0]);
    let mut sd = vec![];
    let mut at = DATA;
    for _slice in 0..2 {
        for (mw, mh) in [(8u32, 4u32), (4, 2), (2, 1), (1, 1)] {
            sd.extend([at, mw * 4 + 16, 0]);
            at += (mw * 4 + 16) * mh;
        }
    }
    words(&w.g, INIT, &sd);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 2, DESC, INIT, OUT),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    assert_eq!(live_kind(&w, face), Some(Kind::Texture2D));
    let h = Handle(w.g.peek_u32(face + 8));
    get_desc(w.t, &w.g, h, 0x13_0300).unwrap();
    let mut expect = w.g.peek(DESC, 44);
    expect[8..12].copy_from_slice(&4u32.to_le_bytes());
    assert_eq!(w.g.peek(0x13_0300, 44), expect, "MipLevels 0 resolved");
    // three faces: the D3D11 chain, IDXGIResource1, IDXGISurface1
    for i in 1..3 {
        assert_eq!(w.g.peek_u32(face + 16 * i + 8), h.0);
    }
}

#[test]
fn textures_1d_and_3d() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[64, 1, 1, 28, 0, 0x8, 0, 0]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 1, DESC, 0, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(live_kind(&w, w.g.peek_u32(OUT)), Some(Kind::Texture1D));
    words(&w.g, DESC, &[4, 4, 4, 1, 28, 0, 0x8, 0, 0]);
    words(&w.g, INIT, &[DATA, 16, 64]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 3, DESC, INIT, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(live_kind(&w, w.g.peek_u32(OUT)), Some(Kind::Texture3D));
    words(&w.g, DESC, &[4096, 4, 4, 1, 28, 0, 0x8, 0, 0]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 3, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "3D past 2048"
    );
}

#[test]
fn uncovered_textures_are_refused() {
    let w = World::new();
    let c = w.device();
    // GDI compatible
    words(&w.g, DESC, &[8, 8, 1, 1, 87, 1, 0, 0, 0x28, 0, 0x200]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 2, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    // NV12
    words(&w.g, DESC, &[8, 8, 1, 1, 103, 1, 0, 0, 0x8, 0, 0]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 2, DESC, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn a_pitch_walking_off_the_32_bit_space_is_invalid() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[8, 4, 1, 1, 28, 1, 0, 0, 0x8, 0, 0]);
    words(&w.g, INIT, &[DATA, 0x8000_0000, 0]);
    assert_eq!(
        create_texture(w.t, &w.g, c.device, 2, DESC, INIT, OUT),
        Ok(hr::E_INVALIDARG)
    );
}
