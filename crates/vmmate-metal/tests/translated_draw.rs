//! End to end without Wine: hand-assembled SM4 DXBC (container, signatures, program,
//! checksum) -> msl::translate -> Metal pipeline -> draw -> exact pixel values. Exercises
//! the translator's interface contract: vertex inputs at [[attribute(register)]] matched
//! to a D3D-style input layout by semantic, VS->PS linkage by semantic, constant buffers
//! at buffer(16 + n) in both stages.
#![cfg(target_os = "macos")]

use vmmate_dxbc::msl::{CBUFFER_SLOT_BASE, translate};
use vmmate_metal::*;

/// (semantic, semantic index, system value, register, mask)
type Sig<'a> = &'a [(&'a str, u32, u32, u32, u8)];

/// ISGN/OSGN chunk payload (24-byte elements, float components).
fn signature(elems: Sig<'_>) -> Vec<u8> {
    let mut w: Vec<u32> = vec![elems.len() as u32, 8];
    let mut names = Vec::new();
    let names_base = 8 + 24 * elems.len();
    for &(name, index, sv, reg, mask) in elems {
        let off = (names_base + names.len()) as u32;
        w.extend([
            off,
            index,
            sv,
            3,
            reg,
            u32::from(mask) | (u32::from(mask) << 8),
        ]);
        names.extend_from_slice(name.as_bytes());
        names.push(0);
    }
    while names.len() % 4 != 0 {
        names.push(0xab);
    }
    let mut out: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
    out.extend(names);
    out
}

/// A program chunk; `words[1]` (length in tokens) is filled in.
fn program(mut words: Vec<u32>) -> Vec<u8> {
    words[1] = words.len() as u32;
    words.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// A DXBC container with a valid checksum.
fn container(chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let header = 32 + 4 * chunks.len();
    let mut out = vec![0u8; header];
    out[0..4].copy_from_slice(b"DXBC");
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[28..32].copy_from_slice(&(chunks.len() as u32).to_le_bytes());
    for (i, (tag, data)) in chunks.iter().enumerate() {
        let off = out.len() as u32;
        out[32 + 4 * i..36 + 4 * i].copy_from_slice(&off.to_le_bytes());
        out.extend_from_slice(*tag);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    let total = out.len() as u32;
    out[24..28].copy_from_slice(&total.to_le_bytes());
    let sum = vmmate_dxbc::checksum::dxbc(&out[20..]);
    out[4..20].copy_from_slice(&sum);
    out
}

const SV_POSITION: u32 = 1;
const SV_TARGET: u32 = 64;

/// vs_4_0: o0 = float4(v0.xy, 0, 1); o1 = v1 * cb0[0]
fn vertex_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0001_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, 1,                            // dcl_constant_buffer cb0[1]
        0x0500_0036, 0x0010_2032, 0, 0x0010_1046, 0,               // mov o0.xy, v0.xyxx
        0x0800_0036, 0x0010_20c2, 0, 0x0000_4e46, 0, 0, 0, 0x3f80_0000, // mov o0.zw, l(0,0,0,1)
        0x0800_0038, 0x0010_20f2, 1, 0x0010_1e46, 1, 0x0020_8e46, 0, 0, // mul o1, v1, cb0[0]
        0x0100_003e,                                                // ret
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[("POSITION", 0, 0, 0, 0x3), ("COLOR", 0, 0, 1, 0xf)]),
        ),
        (
            b"OSGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"SHDR", prog),
    ])
}

/// ps_4_0: o0 = v1 + cb0[0] (v1 = COLOR0 from the vertex shader, linked by semantic)
fn pixel_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, 1,                                  // dcl_constant_buffer cb0[1]
        0x0800_0000, 0x0010_20f2, 0, 0x0010_1e46, 1, 0x0020_8e46, 0, 0, // add o0, v1, cb0[0]
        0x0100_003e,                                                      // ret
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

fn floats(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// A D3D11_INPUT_ELEMENT_DESC subset: semantic, index, format, slot, byte offset.
struct InputElement(&'static str, u32, VertexFormat, u32, u32);

/// Match the input layout to the translated shader's inputs by semantic (what step 6 does
/// at CreateInputLayout / draw time).
fn vertex_attributes(
    inputs: &[(String, u32, u32, u32)],
    layout: &[InputElement],
) -> Vec<VertexAttribute> {
    inputs
        .iter()
        .map(|(sem, index, reg, _)| {
            let e = layout
                .iter()
                .find(|e| e.0.eq_ignore_ascii_case(sem) && e.1 == *index)
                .unwrap_or_else(|| panic!("input layout lacks {sem}{index}"));
            VertexAttribute {
                location: *reg,
                format: e.2,
                buffer: e.3,
                offset: e.4,
            }
        })
        .collect()
}

#[test]
fn translated_dxbc_shaders_draw_exact_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let (vs_bc, ps_bc) = (vertex_shader(), pixel_shader());
    let vs_t = translate(&vs_bc).expect("vs translates");
    let ps_t = translate(&ps_bc).expect("ps translates");
    assert_eq!(
        vs_t.vertex_inputs,
        vec![("POSITION".into(), 0, 0, 3), ("COLOR".into(), 0, 1, 3)]
    );

    let dev = Device::system_default().expect("Metal device");
    let compile = |src: &str, entry: &str| {
        dev.compile(src)
            .and_then(|l| l.function(entry))
            .unwrap_or_else(|e| panic!("{e}\n--- msl ---\n{src}"))
    };
    let vs = compile(&vs_t.source, vs_t.entry);
    let ps = compile(&ps_t.source, ps_t.entry);

    // interleaved POSITION (float2) + COLOR (float4), 24-byte stride, slot 0
    let layout = [
        InputElement("POSITION", 0, VertexFormat::FLOAT2, 0, 0),
        InputElement("COLOR", 0, VertexFormat::FLOAT4, 0, 8),
    ];
    let attributes = vertex_attributes(&vs_t.vertex_inputs, &layout);
    let fmt = PixelFormat::Rgba8Unorm;
    let pipe = dev
        .new_render_pipeline(&PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &[Some(fmt)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &attributes,
            layouts: &[VertexLayout {
                buffer: 0,
                stride: 24,
                instance_step_rate: 0,
            }],
        })
        .unwrap_or_else(|e| {
            panic!(
                "{e}\n--- vs ---\n{}\n--- ps ---\n{}",
                vs_t.source, ps_t.source
            )
        });

    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
         0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
         0.0,  0.5,  0.4, 0.2, 0.5, 1.0,
    ]);
    let verts = dev.new_buffer_with_bytes(&verts).unwrap();
    let vs_cb0 = dev
        .new_buffer_with_bytes(&floats(&[0.5, 1.0, 1.0, 1.0]))
        .unwrap();
    let ps_cb0 = floats(&[0.0, 0.4, -0.3, 0.0]);
    let target = dev
        .new_texture_2d(
            fmt,
            16,
            16,
            TextureUsage::RENDER_TARGET,
            StorageMode::Shared,
        )
        .unwrap();
    let queue = dev.new_queue().unwrap();

    let mut cb = queue.command_buffer();
    {
        let enc = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &target,
            load: Load::Clear([0.0, 0.0, 0.0, 1.0]),
            layers: vmmate_metal::Layers::SINGLE,
        })]));
        enc.set_pipeline(&pipe);
        enc.set_viewport(0.0, 0.0, 16.0, 16.0, 0.0, 1.0);
        enc.set_vertex_buffer(0, &verts, 0);
        enc.set_vertex_buffer(CBUFFER_SLOT_BASE, &vs_cb0, 0);
        enc.set_fragment_bytes(CBUFFER_SLOT_BASE, &ps_cb0);
        enc.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    cb.commit();
    cb.wait().unwrap();

    let px = |x: u32, y: u32| {
        let mut p = [0u8; 4];
        target.read((x, y, 1, 1), &mut p, 4).unwrap();
        p
    };
    // color (0.4, 0.2, 0.5, 1) * vs cb0 (0.5, 1, 1, 1) + ps cb0 (0, 0.4, -0.3, 0)
    // = (0.2, 0.6, 0.2, 1.0) -> (51, 153, 51, 255)
    assert_eq!(px(8, 8), [51, 153, 51, 255], "center");
    assert_eq!(px(0, 0), [0, 0, 0, 255], "clear");
    assert_eq!(px(15, 15), [0, 0, 0, 255], "clear");
}

/// Real OBS shaders from the (optional, gitignored) corpus: a full-screen triangle built
/// from SV_VertexID (no vertex buffers) and a pixel shader returning cb0[0].
#[test]
fn obs_fullscreen_vertex_id_and_solid_color_shaders_fill_the_target() {
    vmmate_gpulock::gpu_test_guard!();
    let corpus = vmmate_dxbc::tests_support::corpus();
    let find = |name: &str| {
        corpus
            .iter()
            .find(|(p, _)| p.file_name().is_some_and(|f| f == name))
            .map(|(_, b)| b.clone())
    };
    let (Some(vs_bc), Some(ps_bc)) = (
        find("vs-a71e098b3409e7c4.dxbc"),
        find("ps-dff371854852b572.dxbc"),
    ) else {
        eprintln!("OBS corpus shaders absent; skipped");
        return;
    };
    let _pool = Pool::new();
    let (vs_t, ps_t) = (translate(&vs_bc).unwrap(), translate(&ps_bc).unwrap());
    assert!(vs_t.vertex_inputs.is_empty());
    let dev = Device::system_default().expect("Metal device");
    let vs = dev
        .compile(&vs_t.source)
        .unwrap()
        .function(vs_t.entry)
        .unwrap();
    let ps = dev
        .compile(&ps_t.source)
        .unwrap()
        .function(ps_t.entry)
        .unwrap();
    let fmt = PixelFormat::Bgra8Unorm;
    let pipe = dev
        .new_render_pipeline(&PipelineDesc {
            vertex: &vs,
            fragment: Some(&ps),
            colors: &[Some(fmt)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })
        .unwrap();
    let (w, h) = (33u32, 17u32);
    let target = dev
        .new_texture_2d(fmt, w, h, TextureUsage::RENDER_TARGET, StorageMode::Shared)
        .unwrap();
    let queue = dev.new_queue().unwrap();
    let mut cb = queue.command_buffer();
    {
        let enc = cb.render_pass(&RenderPass::colors(&[Some(ColorTarget {
            texture: &target,
            load: Load::DontCare,
            layers: vmmate_metal::Layers::SINGLE,
        })]));
        enc.set_pipeline(&pipe);
        enc.set_fragment_bytes(CBUFFER_SLOT_BASE, &floats(&[0.2, 0.6, 1.0, 0.4]));
        enc.draw(Primitive::Triangle, 0, 3, 1, 0);
    }
    cb.commit();
    cb.wait().unwrap();
    let pixels = target.read_all().unwrap();
    // RGBA (0.2, 0.6, 1.0, 0.4) stored as BGRA
    for (i, p) in pixels.chunks(4).enumerate() {
        assert_eq!(
            p,
            [255, 153, 51, 102],
            "pixel {}, {}",
            i as u32 % w,
            i as u32 / w
        );
    }
}
