use super::*;
use crate::call::Stop;
use crate::device::tests::World;
use crate::guest::Arena;
use crate::resource::{create_buffer, create_texture};

const DESC: u32 = 0x13_0000;
const VDESC: u32 = 0x13_0100;
const OUT: u32 = 0x13_0200;
const GOT: u32 = 0x13_0300;
const FOREIGN: u32 = 0x13_0800;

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

/// A Texture2D (width 8x8) with mips, array, format and bind; its face.
fn tex2d(w: &World, dev: Handle, mips: u32, array: u32, format: u32, bind: u32) -> u32 {
    words(
        &w.g,
        DESC,
        &[8, 8, mips, array, format, 1, 0, 0, bind, 0, 0],
    );
    assert_eq!(
        create_texture(w.t, &w.g, dev, 2, DESC, 0, OUT),
        Ok(hr::S_OK)
    );
    w.g.peek_u32(OUT)
}

fn holds(w: &World, dev: Handle, h: Handle) -> u32 {
    let mut guard = lock_of(w.t, dev).unwrap().unwrap();
    guard.objs().body(h).map_or(0, |(_, b)| b.holds)
}

fn view(w: &World, dev: Handle, h: Handle) -> (Sub, u32, viewdesc::View) {
    let mut guard = lock_of(w.t, dev).unwrap().unwrap();
    let objs = guard.objs();
    match objs.body(h).map(|(_, b)| &b.obj) {
        Some(Obj::View(v)) => (v.sub, v.id, v.view),
        _ => panic!("not a view"),
    }
}

#[test]
fn a_default_render_target_view_holds_its_texture() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    let th = handle(&w, tf);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, OUT),
        Ok(hr::S_OK)
    );
    let vf = w.g.peek_u32(OUT);
    let vh = handle(&w, vf);
    assert_eq!(w.t.peek(vh).unwrap().kind, Kind::Rtv);
    assert_eq!(w.count(vf), 1);
    assert_eq!(w.count(c.device_face), 4, "app + context + texture + view");
    assert_eq!(holds(&w, c.device, th), 1);
    let (sub, id, _) = view(&w, c.device, vh);
    assert_ne!(id, 0);
    assert_eq!(sub.mips, (0, 1));
    assert_eq!(sub.slices, (0, 1));
    assert_eq!(sub.planes, 1);
    get_desc(w.t, &w.g, vh, false, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 5), [28, 4, 0, 0, 0]);
    words(&w.g, GOT, &[9; 6]);
    get_desc(w.t, &w.g, vh, true, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 6), [28, 4, 0, 0, 0, 0], "plane slice 0");
    assert_eq!(w.app_release(tf), 0);
    assert!(w.t.peek(th).is_some(), "the view keeps its texture");
    assert_eq!(w.app_release(vf), 0);
    assert!(w.t.peek(vh).is_none());
    assert!(w.t.peek(th).is_none(), "and lets it go with it");
    assert_eq!(w.t.live(), 2);
}

#[test]
fn a_shader_resource_view_resolves_its_ranges() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 3, 4, 28, 0x8);
    // TEXTURE2DARRAY: MostDetailedMip 1, MipLevels -1, FirstArraySlice 1, ArraySize 2
    words(&w.g, VDESC, &[0, 5, 1, u32::MAX, 1, 2]);
    assert_eq!(
        create_shader_resource_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    let vh = handle(&w, w.g.peek_u32(OUT));
    get_desc(w.t, &w.g, vh, false, GOT).unwrap();
    assert_eq!(
        read(&w.g, GOT, 6),
        [28, 5, 1, 2, 1, 2],
        "format and MipLevels resolved"
    );
    get_desc(w.t, &w.g, vh, true, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 7), [28, 5, 1, 2, 1, 2, 0]);
    let (sub, _, v) = view(&w, c.device, vh);
    assert_eq!(sub.mips, (1, 3));
    assert_eq!(sub.slices, (1, 3));
    assert_eq!(v.dim, viewdesc::Dim::Tex2DArray);
    // a cube needs the CUBE misc flag
    words(&w.g, VDESC, &[28, 9, 0, 1]);
    assert_eq!(
        create_shader_resource_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.g.peek_u32(OUT), 0, "a failure clears out");
}

#[test]
fn view1_descriptions_carry_a_plane_slice() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 2, 28, 0xa8);
    let live = w.t.live();
    // SRV1 TEXTURE2DARRAY: mip 0, levels 1, first 0, size 2, plane 1
    words(&w.g, VDESC, &[28, 5, 0, 1, 0, 2, 1]);
    assert_eq!(
        create_shader_resource_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "not a planar texture"
    );
    words(&w.g, VDESC, &[28, 4, 0, 1]);
    assert_eq!(
        create_render_target_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    words(&w.g, VDESC, &[28, 4, 0, 1, 0, 0]);
    assert_eq!(
        create_unordered_access_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(w.t.live(), live);
    words(&w.g, VDESC, &[28, 5, 0, 1, 1, 0, 0]);
    assert_eq!(
        create_unordered_access_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    let vh = handle(&w, w.g.peek_u32(OUT));
    get_desc(w.t, &w.g, vh, true, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 6), [28, 5, 0, 1, 1, 0]);
    words(&w.g, VDESC, &[28, 4, 0, 0]);
    assert_eq!(
        create_render_target_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    words(&w.g, VDESC, &[0, 5, 0, 1, 0, 2, 0]);
    assert_eq!(
        create_shader_resource_view1(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
}

#[test]
fn a_depth_stencil_view_names_the_planes_it_writes() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 45, 0x40);
    // TEXTURE2D, READ_ONLY_STENCIL
    words(&w.g, VDESC, &[45, 3, 2, 0, 0, 0]);
    assert_eq!(
        create_depth_stencil_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    let vh = handle(&w, w.g.peek_u32(OUT));
    let (sub, _, _) = view(&w, c.device, vh);
    assert_eq!(sub.planes, 1);
    get_desc(w.t, &w.g, vh, false, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 6), [45, 3, 2, 0, 0, 0]);
    words(&w.g, VDESC, &[45, 7, 0, 0, 0, 0]);
    assert_eq!(
        create_depth_stencil_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "no such DSV dimension"
    );
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "no RENDER_TARGET bind flag"
    );
}

#[test]
fn an_unordered_access_view_of_a_structured_buffer() {
    let w = World::new();
    let c = w.device();
    words(&w.g, DESC, &[256, 0, 0x88, 0, 0x40, 16]);
    assert_eq!(
        create_buffer(w.t, &w.g, c.device, DESC, 0, OUT),
        Ok(hr::S_OK)
    );
    let bf = w.g.peek_u32(OUT);
    words(&w.g, VDESC, &[0, 1, 2, 8, 0]);
    assert_eq!(
        create_unordered_access_view(w.t, &w.g, c.device, bf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    let vh = handle(&w, w.g.peek_u32(OUT));
    get_desc(w.t, &w.g, vh, false, GOT).unwrap();
    assert_eq!(read(&w.g, GOT, 5), [0, 1, 2, 8, 0]);
    let (sub, _, _) = view(&w, c.device, vh);
    assert_eq!(sub.mips, (0, u32::MAX), "a buffer view is taken whole");
    assert_eq!(
        create_shader_resource_view(w.t, &w.g, c.device, bf, 0, OUT),
        Ok(hr::S_OK),
        "the default SRV of a structured buffer"
    );
    words(&w.g, VDESC, &[0, 1, 2, 64, 0]);
    assert_eq!(
        create_unordered_access_view(w.t, &w.g, c.device, bf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "past the end"
    );
}

#[test]
fn back_buffers_take_the_srgb_cast() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    words(&w.g, VDESC, &[29, 4, 0, 0, 0]);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "an ordinary texture's format is fixed"
    );
    {
        let mut guard = lock_of(w.t, c.device).unwrap().unwrap();
        let mut objs = guard.objs();
        match objs.get_mut(handle(&w, tf), Kind::Texture2D) {
            Some(Obj::Texture(x)) => x.backbuffer = true,
            _ => panic!("texture"),
        }
    }
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::S_OK)
    );
    words(&w.g, VDESC, &[29, 4, 0, 1, 0, 0]);
    assert_eq!(
        create_shader_resource_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "not for shader resource views"
    );
}

#[test]
fn bad_resources_are_invalid_and_null_out_validates() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    let live = w.t.live();
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, 0, 0, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, FOREIGN, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "an i686 or foreign object"
    );
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, c.device_face, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "not a resource"
    );
    words(&w.g, VDESC, &[28, 0, 0, 0, 0]);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, VDESC, OUT),
        Ok(hr::E_INVALIDARG),
        "UNKNOWN dimension"
    );
    let other = w.device();
    assert_eq!(
        create_render_target_view(w.t, &w.g, other.device, tf, 0, OUT),
        Ok(hr::E_INVALIDARG),
        "another device's texture"
    );
    let live = live + 2;
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, 0),
        Ok(hr::S_FALSE)
    );
    assert_eq!(w.t.live(), live);
}

#[test]
fn faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    let live = w.t.live();
    w.g.unmap(0x13_8000, 0x1000);
    assert!(matches!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0x13_8000, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000 && !f.write
    ));
    assert!(matches!(
        create_shader_resource_view1(w.t, &w.g, c.device, tf, 0x13_7ff0, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    assert!(matches!(
        create_render_target_view(w.t, &w.g, c.device, 0x13_8000, 0, OUT),
        Err(Stop::Av(f)) if f.addr == 0x13_8000
    ));
    w.g.protect(0x13_0400, 4);
    assert!(matches!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(w.t.live(), live);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, OUT),
        Ok(hr::S_OK)
    );
    let vh = handle(&w, w.g.peek_u32(OUT));
    assert!(matches!(
        get_desc(w.t, &w.g, vh, false, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert!(matches!(
        get_resource(w.t, &w.g, vh, 0x13_0400),
        Err(Stop::Av(f)) if f.write
    ));
    assert_eq!(
        w.count(tf),
        1,
        "no reference taken by a faulting GetResource"
    );
}

#[test]
fn get_resource_hands_out_the_resource_with_a_reference() {
    let w = World::new();
    let c = w.device();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, OUT),
        Ok(hr::S_OK)
    );
    let vf = w.g.peek_u32(OUT);
    get_resource(w.t, &w.g, handle(&w, vf), GOT).unwrap();
    assert_eq!(w.g.peek_u32(GOT), tf, "the D3D11 chain's face");
    assert_eq!(w.count(tf), 2);
    assert_eq!(w.app_release(tf), 1);
    assert_eq!(w.app_release(tf), 0);
    assert_eq!(w.count(c.device_face), 3, "app + context + view");
    get_resource(w.t, &w.g, handle(&w, vf), GOT).unwrap();
    assert_eq!(w.count(tf), 1, "from 0");
    assert_eq!(w.count(c.device_face), 4, "it counts on its device again");
}

#[test]
fn a_device_destroyed_with_views_frees_them() {
    let w = World::new();
    let c = w.device();
    let (_, ctx_face) = c.context.unwrap();
    let tf = tex2d(&w, c.device, 1, 1, 28, 0x28);
    assert_eq!(
        create_render_target_view(w.t, &w.g, c.device, tf, 0, OUT),
        Ok(hr::S_OK)
    );
    let vf = w.g.peek_u32(OUT);
    assert_eq!(w.app_release(tf), 0);
    assert_eq!(w.app_release(ctx_face), 0);
    assert_eq!(w.app_release(c.device_face), 1, "the view still counts");
    assert_eq!(w.app_release(vf), 0);
    assert_eq!(w.t.live(), 0);
}
