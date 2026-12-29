use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use crate::guest::Arena;

const DESC: u32 = 0x13_0000;
const OUT: u32 = 0x13_0600;
const GOT: u32 = 0x13_0700;
const NAMES: u32 = 0x13_0a00;
const CODE: u32 = 0x13_0c00;

fn words(g: &Arena, at: u32, w: &[u32]) {
    let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    g.poke(at, &b);
}

fn read(g: &Arena, at: u32, n: usize) -> Vec<u32> {
    (0..n as u32).map(|i| g.peek_u32(at + 4 * i)).collect()
}

fn handle(w: &World, face: u32) -> Handle {
    Handle(w.g.peek_u32(face + 8))
}

/// A D3D11_BLEND_DESC with target 0 as given (enable, src, dst, op, srcA, dstA, opA, mask) and the
/// other seven zero.
fn blend(rt0: [u32; 8]) -> Vec<u32> {
    let mut d = vec![0u32; BLEND_WORDS];
    d[2..10].copy_from_slice(&rt0);
    d
}

const ALPHA_BLEND: [u32; 8] = [1, 5, 6, 1, 2, 1, 1, 0xf];

#[test]
fn identical_blend_states_are_one_object() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &blend(ALPHA_BLEND));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    let h = handle(&w, f);
    assert_eq!(w.t.peek(h).unwrap().kind, Kind::BlendState);
    get_desc(w.t, &w.g, h, 0, GOT).unwrap();
    let got = read(&w.g, GOT, BLEND_WORDS);
    for i in 0..8 {
        assert_eq!(
            got[2 + 8 * i..10 + 8 * i],
            ALPHA_BLEND,
            "target {i} copies target 0"
        );
    }
    get_desc(w.t, &w.g, h, 1, GOT).unwrap();
    let got1 = read(&w.g, GOT, BLEND1_WORDS);
    assert_eq!(
        got1[2..12],
        [1, 0, 5, 6, 1, 2, 1, 1, 4, 0xf],
        "LogicOp NOOP"
    );
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f, "the same object");
    assert_eq!(w.count(f), 2);
    words(&w.g, DESC, &got1);
    assert_eq!(
        create_blend_state1(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(
        w.g.peek_u32(OUT),
        f,
        "BlendState1 with the same description"
    );
    assert_eq!(w.count(f), 3);
    assert_eq!(w.count(c.device_face), 3, "one count on the device");
    for n in [2, 1, 0] {
        assert_eq!(w.app_release(f), n);
    }
    assert!(w.t.peek(h).is_none());
    words(&w.g, DESC, &blend(ALPHA_BLEND));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_ne!(
        handle(&w, w.g.peek_u32(OUT)),
        h,
        "a new object once it is gone"
    );
}

#[test]
fn disabled_blending_normalises_its_factors() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &blend([0, 5, 6, 1, 2, 1, 1, 0xf]));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    words(&w.g, DESC, &blend([0, 12, 12, 9, 2, 1, 1, 0xf]));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK),
        "invalid factors are ignored while disabled"
    );
    assert_eq!(w.g.peek_u32(OUT), f);
    get_desc(w.t, &w.g, handle(&w, f), 0, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 10)[2..], [0, 2, 1, 1, 2, 1, 1, 0xf]);
}

#[test]
fn blend_validation_and_null_out_as_com_rs() {
    let w = World::new();
    let c = w.device();
    let live = w.t.live();
    words(&w.g, DESC, &blend([1, 12, 6, 1, 2, 1, 1, 0xf]));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w.g, DESC, &blend([1, 5, 6, 6, 2, 1, 1, 0xf]));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "blend op 6"
    );
    words(&w.g, DESC, &blend([0, 5, 6, 1, 2, 1, 1, 0x1f]));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "write mask past 0xf"
    );
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w.g, DESC, &blend(ALPHA_BLEND));
    assert_eq!(
        create_blend_state(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::E_POINTER),
        "com.rs's OutRef::write on a null out"
    );
    assert_eq!(w.t.live(), live);
}

#[test]
fn depth_stencil_states_normalise_and_validate() {
    let w = World::new();
    let c = w.device();
    // depth on (ALL, LESS), stencil off with junk faces and masks
    let d = [1, 1, 2, 0, 0x1234, 9, 9, 9, 0, 9, 9, 9, 0];
    words(&w.g, DESC, &d);
    assert_eq!(
        create_depth_stencil_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    get_desc(w.t, &w.g, handle(&w, f), 0, GOT).unwrap();
    assert_eq!(
        read(&w.g, GOT, DEPTH_WORDS),
        [1, 1, 2, 0, 0xffff, 1, 1, 1, 8, 1, 1, 1, 8]
    );
    words(&w.g, DESC, &[1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_depth_stencil_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f, "the same normalised description");
    assert_eq!(
        create_depth_stencil_state(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::S_OK),
        "com.rs: a null out is S_OK"
    );
    words(&w.g, DESC, &[1, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_depth_stencil_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "write mask 2"
    );
    words(&w.g, DESC, &[0, 1, 2, 1, 0xffff, 1, 1, 1, 9, 1, 1, 1, 8]);
    assert_eq!(
        create_depth_stencil_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "stencil func 9"
    );
}

#[test]
fn rasterizer_states_share_one_description_across_versions() {
    let w = World::new();
    let c = w.device();
    let d = [3, 2, 1, 7, 0.5f32.to_bits(), 1.0f32.to_bits(), 1, 0, 1, 0];
    words(&w.g, DESC, &d);
    assert_eq!(
        create_rasterizer_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    let h = handle(&w, f);
    words(&w.g, DESC, &[&d[..], &[0, 0]].concat());
    assert_eq!(
        create_rasterizer_state1(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f);
    assert_eq!(
        create_rasterizer_state2(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f);
    assert_eq!(w.count(f), 3);
    words(&w.g, GOT, &[0xee; 12]);
    get_desc(w.t, &w.g, h, 0, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 11), [&d[..], &[0xee]].concat());
    get_desc(w.t, &w.g, h, 2, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 12), [&d[..], &[0, 0]].concat());
    words(&w.g, DESC, &[&d[..], &[0, 1]].concat());
    assert_eq!(
        create_rasterizer_state2(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "conservative rasterization"
    );
    words(&w.g, DESC, &[1, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_rasterizer_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "fill mode 1"
    );
    words(&w.g, DESC, &d);
    assert_eq!(
        create_rasterizer_state(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::E_POINTER)
    );
}

#[test]
fn sampler_states_normalise_unused_fields() {
    let w = World::new();
    let c = w.device();
    let one = 1.0f32.to_bits();
    // linear, wrap, anisotropy and comparison and border unused
    let d = [0x15, 1, 1, 1, 0, 8, 4, one, one, one, one, 0, 0x7f7f_ffff];
    words(&w.g, DESC, &d);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    get_desc(w.t, &w.g, handle(&w, f), 0, GOT).unwrap();
    assert_eq!(
        read(&w.g, GOT, SAMPLER_WORDS),
        [0x15, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0x7f7f_ffff]
    );
    words(
        &w.g,
        DESC,
        &[0x15, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0x7f7f_ffff],
    );
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f);
    // two NaNs are one description
    words(
        &w.g,
        DESC,
        &[0x15, 1, 1, 1, 0x7fc0_0001, 0, 1, 0, 0, 0, 0, 0, 0],
    );
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let nan = w.g.peek_u32(OUT);
    words(
        &w.g,
        DESC,
        &[0x15, 1, 1, 1, 0xffc0_0000, 0, 1, 0, 0, 0, 0, 0, 0],
    );
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), nan);
    words(&w.g, DESC, &[0x15, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "address mode 0"
    );
    words(&w.g, DESC, &[0x55, 1, 1, 1, 0, 17, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::E_INVALIDARG),
        "anisotropy 17"
    );
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::E_INVALIDARG)
    );
    words(&w.g, DESC, &d);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, 0),
        Ok(hr::S_OK)
    );
}

#[test]
fn a_full_cache_drops_its_dead_entries() {
    let w = World::new();
    let c = w.device();
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let st = guard.device().unwrap();
        for i in 0..CACHE_CAP as u32 {
            st.states.0.insert(
                (Kind::SamplerState, i.to_le_bytes().into()),
                Handle::new(9000 + i, 1),
            );
        }
    }
    words(&w.g, DESC, &[0x15, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
    assert_eq!(guard.device().unwrap().states.0.len(), 1);
}

#[test]
fn a_bound_state_released_by_the_app_is_handed_out_again() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[0x15, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    let h = handle(&w, f);
    lock_of(w.t, c.device).unwrap().unwrap().objs().hold(h);
    assert_eq!(w.app_release(f), 0);
    assert_eq!(w.count(c.device_face), 2);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.g.peek_u32(OUT), f, "the bound object, from 0");
    assert_eq!(w.count(f), 1);
    assert_eq!(w.count(c.device_face), 3);
}

#[test]
fn state_faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    let live = w.t.live();
    w.g.unmap(0x13_8000, 0x1000);
    let at = 0x13_8000 - 8;
    words(&w.g, at, &[1, 1]);
    type F = fn(&Table, &Arena, Handle, u32, u32) -> Res;
    let calls: [F; 7] = [
        create_blend_state,
        create_blend_state1,
        create_depth_stencil_state,
        create_rasterizer_state,
        create_rasterizer_state1,
        create_rasterizer_state2,
        create_sampler_state,
    ];
    for f in calls {
        assert!(matches!(
            f(w.t, &w.g, c.device, at, OUT),
            Err(Stop::Av(f)) if f.addr == 0x13_8000 && !f.write
        ));
    }
    w.g.protect(0x13_0400, 4);
    words(&w.g, DESC, &[0x15, 1, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    assert!(matches!(
        create_sampler_state(w.t, &w.g, c.device, DESC, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.t.live(), live);
    assert_eq!(
        create_sampler_state(w.t, &w.g, c.device, DESC, OUT),
        Ok(hr::S_OK)
    );
    assert!(matches!(
        get_desc(w.t, &w.g, handle(&w, w.g.peek_u32(OUT)), 0, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
}

// ---- input layouts

/// Two elements: POSITION R32G32B32_FLOAT at 0, TEXCOORD1 R32G32_FLOAT appended, per instance.
fn layout(g: &Arena) {
    g.poke(NAMES, b"POSITION\0TEXCOORD\0");
    words(
        g,
        DESC,
        &[NAMES, 0, 6, 0, 0, 0, 0, NAMES + 9, 1, 16, 0, u32::MAX, 1, 2],
    );
    g.poke(CODE, &[0x44; 32]);
}

#[test]
fn an_input_layout() {
    let w = World::new();
    let c = w.device();
    layout(&w.g);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, OUT),
        Ok(hr::S_OK)
    );
    let f = w.g.peek_u32(OUT);
    let h = handle(&w, f);
    assert_eq!(w.t.peek(h).unwrap().kind, Kind::InputLayout);
    assert_eq!(w.count(c.device_face), 3);
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        match guard.objs().get(h, Kind::InputLayout) {
            Some(Obj::InputLayout(l)) => assert_ne!(l.id, 0),
            _ => panic!("input layout"),
        }
    }
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, 0, 0, 0, 0, OUT),
        Ok(hr::S_OK),
        "an empty layout"
    );
    // a semantic name with no NUL in 64 bytes is cut at 64
    w.g.poke(NAMES, &[b'A'; 80]);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 1, 0, 0, OUT),
        Ok(hr::S_OK)
    );
    assert_eq!(w.app_release(f), 0);
    assert!(w.t.peek(h).is_none());
}

#[test]
fn input_layouts_are_checked_as_today() {
    let w = World::new();
    let c = w.device();
    layout(&w.g);
    let live = w.t.live();
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 33, CODE, 32, OUT),
        Ok(hr::E_INVALIDARG),
        "more than 32"
    );
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, 0),
        Ok(hr::S_FALSE)
    );
    words(&w.g, DESC + 12, &[32]);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, OUT),
        Ok(hr::E_INVALIDARG),
        "slot 32"
    );
    words(&w.g, DESC + 12, &[0, 2]);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, OUT),
        Ok(hr::E_INVALIDARG),
        "a float at offset 2"
    );
    words(&w.g, DESC + 8, &[0, 0, 0]);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, OUT),
        Ok(hr::E_INVALIDARG),
        "not a vertex format"
    );
    assert_eq!(w.g.peek_u32(OUT), 0);
    layout(&w.g);
    assert_eq!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, 0xffff_fff0, 32, OUT),
        Ok(hr::E_INVALIDARG),
        "bytecode off the 32-bit space"
    );
    assert_eq!(w.t.live(), live);
}

#[test]
fn input_layout_faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    layout(&w.g);
    let live = w.t.live();
    w.g.unmap(0x13_8000, 0x1000);
    assert!(matches!(
        create_input_layout(w.t, &w.g, c.device, 0x13_8000 - 28, 2, CODE, 32, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    words(&w.g, DESC, &[0x13_8000]);
    assert!(matches!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    layout(&w.g);
    assert!(matches!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, 0x13_7ff0, 32, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        create_input_layout(w.t, &w.g, c.device, DESC, 2, CODE, 32, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.t.live(), live);
}
