use super::*;
use crate::call::Stop;
use crate::device::create_device;
use crate::device::level;
use crate::device::tests::World;
use crate::exec::Drain;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::{Asm, Sig, shader};

const CODE: u32 = 0x13_1000;
const DECL: u32 = 0x13_0000;
const NAME: u32 = 0x13_0100;
const STRIDES: u32 = 0x13_0180;
const OUT: u32 = 0x13_0200;

fn bytecode(kind: ShaderKind, major: u32, minor: u32, outs: &[Sig<'_>]) -> Vec<u8> {
    let mut a = Asm::new(kind, major, minor);
    a.ins("ret", &[]);
    shader(&[], outs, &a)
}

fn put(w: &World, code: &[u8]) -> u32 {
    w.g.poke(CODE, code);
    code.len() as u32
}

fn handle_of(w: &World, face: u32) -> Handle {
    Handle(w.g.peek_u32(face + 8))
}

/// (kind, id, stage, key) of the shader behind face.
fn shader_of(w: &World, dev: Handle, face: u32) -> (Kind, u32, ShaderStage, u64) {
    let h = handle_of(w, face);
    let mut guard = lock_of(w.t, dev).unwrap().unwrap();
    let objs = guard.objs();
    let (k, b) = objs.body(h).unwrap();
    match &b.obj {
        Obj::Shader(s) => (k, s.id, s.stage, s.key),
        _ => panic!("not a shader"),
    }
}

/// What the device's executor runs: (geometry, DXBC tessellation, stream output).
fn executes(w: &World, dev: Handle) -> (bool, bool, bool) {
    let mut guard = lock_of(w.t, dev).unwrap().unwrap();
    let (st, _) = parts(&mut guard).unwrap();
    let r = st.recorder.as_ref().unwrap();
    (
        r.executes_geometry(),
        r.executes_dxbc_tessellation(),
        r.executes_stream_output(),
    )
}

fn poke_words(w: &World, at: u32, words: &[u32]) {
    let b: Vec<u8> = words.iter().flat_map(|x| x.to_le_bytes()).collect();
    w.g.poke(at, &b);
}

#[test]
fn every_stage_makes_its_shader_kind() {
    let w = World::new();
    let c = w.device();
    let (geometry, tess, _) = executes(&w, c.device);
    for (kind, sk, major, wire, recorded) in [
        (
            Kind::VertexShader,
            ShaderKind::Vertex,
            4,
            ShaderStage::Vertex,
            true,
        ),
        (
            Kind::PixelShader,
            ShaderKind::Pixel,
            4,
            ShaderStage::Pixel,
            true,
        ),
        (
            Kind::ComputeShader,
            ShaderKind::Compute,
            5,
            ShaderStage::Compute,
            true,
        ),
        (
            Kind::HullShader,
            ShaderKind::Hull,
            5,
            ShaderStage::Hull,
            tess,
        ),
        (
            Kind::DomainShader,
            ShaderKind::Domain,
            5,
            ShaderStage::Domain,
            tess,
        ),
        (
            Kind::GeometryShader,
            ShaderKind::Geometry,
            4,
            ShaderStage::Geometry,
            geometry,
        ),
    ] {
        let code = bytecode(sk, major, 0, &[]);
        let len = put(&w, &code);
        assert_eq!(
            create_shader(w.t, &w.g, c.device, kind, CODE, len, OUT),
            Ok(hr::S_OK),
            "{kind:?}"
        );
        let face = w.g.peek_u32(OUT);
        let (k, id, stage, key) = shader_of(&w, c.device, face);
        assert_eq!((k, stage), (kind, wire));
        assert_eq!(id != 0, recorded, "{kind:?}: recorded as com.rs records it");
        assert_eq!(key, crate::recorder::dump_hash(&code));
        assert_eq!(w.count(face), 1);
        assert_eq!(w.count(c.device_face), 3, "app + context + shader");
        assert_eq!(w.app_release(face), 0);
        assert!(w.t.peek(handle_of(&w, face)).is_none());
    }
    assert_eq!(w.t.live(), 2);
}

#[test]
fn bytecode_is_checked_as_today() {
    let w = World::new();
    let c = w.device();
    let ps = bytecode(ShaderKind::Pixel, 4, 0, &[]);
    let len = put(&w, &ps);
    for (kind, code, len, why) in [
        (
            Kind::VertexShader,
            CODE,
            len,
            "a pixel shader as a vertex shader",
        ),
        (Kind::PixelShader, 0, len, "null code"),
        (Kind::PixelShader, CODE, 0, "no bytes"),
        (
            Kind::PixelShader,
            CODE,
            len - 4,
            "the container is longer than len",
        ),
        (
            Kind::PixelShader,
            CODE,
            16,
            "shorter than a container header",
        ),
        (Kind::InputLayout, CODE, len, "no shader kind"),
    ] {
        w.g.poke(OUT, &[0xaa; 4]);
        assert_eq!(
            create_shader(w.t, &w.g, c.device, kind, code, len, OUT),
            Ok(hr::E_INVALIDARG),
            "{why}"
        );
        if kind != Kind::InputLayout {
            assert_eq!(w.g.peek_u32(OUT), 0, "{why}: out cleared");
        }
    }
    w.g.poke(CODE, b"XXXX");
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::PixelShader, CODE, len, OUT),
        Ok(hr::E_INVALIDARG),
        "no DXBC magic"
    );
    put(&w, &ps);
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::PixelShader, CODE, len, 0),
        Ok(hr::S_FALSE),
        "validation only"
    );
    assert_eq!(
        create_shader(
            w.t,
            &w.g,
            c.device,
            Kind::PixelShader,
            0xffff_fff0,
            0x20,
            OUT
        ),
        Ok(hr::E_INVALIDARG),
        "off the 32-bit space"
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn feature_levels_limit_the_shader_models() {
    let w = World::new();
    let c = create_device(w.t, &w.g, &w.slab, &Drain, level::L10_0, 0, true).unwrap();
    let hs = bytecode(ShaderKind::Hull, 5, 0, &[]);
    let len = put(&w, &hs);
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::HullShader, CODE, len, OUT),
        Ok(hr::E_INVALIDARG),
        "no hull shaders at 10_0"
    );
    let vs41 = bytecode(ShaderKind::Vertex, 4, 1, &[]);
    let len = put(&w, &vs41);
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Ok(hr::E_INVALIDARG),
        "vs_4_1 needs 10_1"
    );
    let vs40 = bytecode(ShaderKind::Vertex, 4, 0, &[]);
    let len = put(&w, &vs40);
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Ok(hr::S_OK)
    );
}

#[test]
fn faults_stop_before_anything_is_created() {
    let w = World::new();
    let c = w.device();
    let vs = bytecode(ShaderKind::Vertex, 4, 0, &[]);
    let len = put(&w, &vs);
    w.g.unmap(CODE + 40, 4);
    assert!(matches!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Err(Stop::Av(f)) if f.addr == CODE + 40 && !f.write
    ));
    let w = World::new();
    let c = w.device();
    put(&w, &vs);
    w.g.unmap(CODE, 4);
    assert!(matches!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Err(Stop::Av(f)) if f.addr == CODE
    ));
    let w = World::new();
    let c = w.device();
    put(&w, &vs);
    w.g.protect(OUT, 4);
    assert!(matches!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Err(Stop::Av(f)) if f.addr == OUT && f.write
    ));
    assert_eq!(w.t.live(), 2);
}

#[test]
fn a_foreign_or_stale_device_is_refused() {
    let w = World::new();
    let c = w.device();
    let vs = bytecode(ShaderKind::Vertex, 4, 0, &[]);
    let len = put(&w, &vs);
    let (ctx, _) = c.context.unwrap();
    assert_eq!(
        create_shader(w.t, &w.g, ctx, Kind::VertexShader, CODE, len, OUT),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_shader(
            w.t,
            &w.g,
            Handle::new(900, 1),
            Kind::VertexShader,
            CODE,
            len,
            OUT
        ),
        Ok(hr::E_INVALIDARG)
    );
    assert_eq!(
        create_geometry_shader_with_stream_output(
            w.t,
            &w.g,
            Handle::new(900, 1),
            CODE,
            len,
            0,
            0,
            0,
            0,
            0,
            OUT
        ),
        Ok(hr::E_INVALIDARG)
    );
}

/// A vertex shader writing POSITION and one stream-0 entry streaming all four components.
fn so_setup(w: &World) -> u32 {
    let vs = bytecode(
        ShaderKind::Vertex,
        4,
        0,
        &[Sig::f("POSITION", 0, 0, 0, 0xf)],
    );
    let len = put(w, &vs);
    w.g.poke(NAME, b"POSITION\0");
    poke_words(w, DECL, &[0, NAME, 0, 4 << 8]);
    poke_words(w, STRIDES, &[16]);
    len
}

const NO_RASTER: u32 = sodecl::NO_RASTERIZED_STREAM;

#[test]
fn stream_output_from_a_vertex_shader() {
    let w = World::new();
    let c = w.device();
    let len = so_setup(&w);
    let (_, _, so) = executes(&w, c.device);
    assert_eq!(
        create_geometry_shader_with_stream_output(
            w.t, &w.g, c.device, CODE, len, DECL, 1, STRIDES, 1, NO_RASTER, OUT
        ),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    let (k, id, stage, _) = shader_of(&w, c.device, face);
    assert_eq!((k, stage), (Kind::GeometryShader, ShaderStage::Geometry));
    assert_eq!(
        id != 0,
        so,
        "a stream-output object when the executor runs them"
    );
    assert_eq!(w.app_release(face), 0);
    assert_eq!(w.t.live(), 2);
}

#[test]
fn stream_output_declarations_are_checked_as_today() {
    let w = World::new();
    let c = w.device();
    let len = so_setup(&w);
    let call = |decl, n, strides, n_strides, rasterized, out| {
        create_geometry_shader_with_stream_output(
            w.t, &w.g, c.device, CODE, len, decl, n, strides, n_strides, rasterized, out,
        )
    };
    assert_eq!(
        call(0, 0, 0, 0, NO_RASTER, OUT),
        Ok(hr::E_INVALIDARG),
        "a vertex shader without a declaration"
    );
    assert_eq!(
        call(DECL, 513, 0, 0, NO_RASTER, OUT),
        Ok(hr::E_INVALIDARG),
        "too many entries"
    );
    assert_eq!(
        call(DECL, 1, STRIDES, 5, NO_RASTER, OUT),
        Ok(hr::E_INVALIDARG),
        "too many strides"
    );
    assert_eq!(
        call(DECL, 0, 0, 0, NO_RASTER, OUT),
        Ok(hr::E_INVALIDARG),
        "declared without entries"
    );
    assert_eq!(
        call(DECL, 1, 0, 0, 4, OUT),
        Ok(hr::E_INVALIDARG),
        "rasterized stream 4"
    );
    w.g.poke(NAME, b"NORMAL\0\0\0");
    assert_eq!(
        call(DECL, 1, 0, 0, NO_RASTER, OUT),
        Ok(hr::E_INVALIDARG),
        "not in the signature"
    );
    w.g.poke(NAME, b"POSITION\0");
    assert_eq!(
        call(DECL, 1, 0, 0, NO_RASTER, 0),
        Ok(hr::S_FALSE),
        "validation only"
    );
    assert_eq!(w.t.live(), 2);
}

#[test]
fn stream_output_faults_stop_before_anything_is_created() {
    for (bad, write) in [
        (DECL + 4, false),
        (NAME, false),
        (STRIDES, false),
        (OUT, true),
    ] {
        let w = World::new();
        let c = w.device();
        let len = so_setup(&w);
        if write {
            w.g.protect(bad, 4);
        } else {
            w.g.unmap(bad, 4);
        }
        assert!(
            matches!(
                create_geometry_shader_with_stream_output(
                    w.t, &w.g, c.device, CODE, len, DECL, 1, STRIDES, 1, NO_RASTER, OUT
                ),
                Err(Stop::Av(f)) if f.addr == bad && f.write == write
            ),
            "{bad:#x}"
        );
        assert_eq!(w.t.live(), 2);
    }
}

#[test]
fn bad_bytecode_is_refused_before_the_declaration_is_read() {
    let w = World::new();
    let c = w.device();
    let ps = bytecode(ShaderKind::Pixel, 4, 0, &[]);
    let len = put(&w, &ps);
    w.g.unmap(DECL, 16);
    assert_eq!(
        create_geometry_shader_with_stream_output(
            w.t, &w.g, c.device, CODE, len, DECL, 1, 0, 0, NO_RASTER, OUT
        ),
        Ok(hr::E_INVALIDARG)
    );
}

#[test]
fn a_geometry_shader_without_a_declaration_is_a_plain_one() {
    let w = World::new();
    let c = w.device();
    let (geometry, _, _) = executes(&w, c.device);
    let gs = bytecode(ShaderKind::Geometry, 4, 0, &[]);
    let len = put(&w, &gs);
    for (rasterized, recorded) in [(0, geometry), (NO_RASTER, false)] {
        assert_eq!(
            create_geometry_shader_with_stream_output(
                w.t, &w.g, c.device, CODE, len, 0, 0, 0, 0, rasterized, OUT
            ),
            Ok(hr::S_OK)
        );
        let face = w.g.peek_u32(OUT);
        let (k, id, _, _) = shader_of(&w, c.device, face);
        assert_eq!(k, Kind::GeometryShader);
        assert_eq!(id != 0, recorded, "rasterized {rasterized:#x}");
        assert_eq!(w.app_release(face), 0);
    }
    assert_eq!(w.t.live(), 2);
}

#[test]
fn shaders_die_with_their_device() {
    let w = World::new();
    let c = w.device();
    let (_, ctx_face) = c.context.unwrap();
    let vs = bytecode(ShaderKind::Vertex, 4, 0, &[]);
    let len = put(&w, &vs);
    assert_eq!(
        create_shader(w.t, &w.g, c.device, Kind::VertexShader, CODE, len, OUT),
        Ok(hr::S_OK)
    );
    let face = w.g.peek_u32(OUT);
    let h = handle_of(&w, face);
    lock_of(w.t, c.device).unwrap().unwrap().objs().hold(h);
    assert_eq!(w.app_release(face), 0);
    assert!(w.t.peek(h).is_some(), "a binding keeps it");
    assert_eq!(w.app_release(ctx_face), 0);
    assert_eq!(w.app_release(c.device_face), 0);
    assert!(w.t.peek(h).is_none());
    assert_eq!(w.t.live(), 0);
}
