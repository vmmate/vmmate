//! Translator features against Apple's compiler and GPU: every catalog shader
//! (crates/vmmate-dxbc/tests/shaders) compiles, and pixel-affecting features draw
//! exact values.
#![cfg(target_os = "macos")]

#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;
mod support;

use support::*;
use vmmate_metal::*;

#[test]
fn every_catalog_shader_compiles_on_metal() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let mut failures = Vec::new();
    for (name, bytes) in shaders::all() {
        let t = vmmate_dxbc::msl::translate(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        if let Err(e) = dev.compile(&t.source).and_then(|l| l.function(t.entry)) {
            failures.push(format!("{name}: {e}\n--- msl ---\n{}", t.source));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Every opcode probe the translator accepts must also compile.
#[test]
fn every_accepted_opcode_probe_compiles_on_metal() {
    vmmate_gpulock::gpu_test_guard!();
    use shaders::probe::{Probe, probe};
    let _pool = Pool::new();
    let dev = device();
    let (mut ok, mut failures) = (0, Vec::new());
    for op in vmmate_dxbc::opcodes::OPCODES.iter() {
        let Probe::Shader(bytes) = probe(op) else {
            continue;
        };
        let Ok(t) = vmmate_dxbc::msl::translate(&bytes) else {
            continue;
        };
        match dev.compile(&t.source).and_then(|l| l.function(t.entry)) {
            Ok(_) => ok += 1,
            Err(e) => failures.push(format!("{}: {e}\n--- msl ---\n{}", op.name, t.source)),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    eprintln!("{ok} opcode probes compile");
}

#[test]
fn pixel_shader_sees_d3d_sv_position() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (_, vs) = compile(&dev, &shaders::fullscreen_vs_w(2.0));
    let (_, ps) = compile(&dev, &shaders::ps_position());
    let px = render(&dev, &vs, &ps, (8, 4), fullscreen);
    for y in 0..4 {
        for x in 0..8 {
            // xy = pixel center, z = z/w, w = clip-space w (not Metal's 1/w)
            assert_eq!(
                px[(y * 8 + x) as usize],
                [x as f32 + 0.5, y as f32 + 0.5, 0.25, 2.0],
                "pixel {x},{y}"
            );
        }
    }
}

#[test]
fn front_face_sample_index_and_primitive_id() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (_, vs) = compile(&dev, &shaders::fullscreen_vs());
    let (_, ps) = compile(&dev, &shaders::ps_system_values());
    // The full-screen triangle (bottom-left, bottom-right, top-left) is counter-clockwise
    // as seen on the render target: a back face for D3D's default rasterizer state
    // (FrontCounterClockwise = FALSE). Metal with its default winding
    // (MTLWindingClockwise) reports it as FRONT facing: the windings are evaluated with
    // opposite y orientation. Backend obligation (step 6): setFrontFacingWinding:
    // CounterClockwise for FrontCounterClockwise = FALSE (and Clockwise for TRUE), which
    // also makes cull modes match. This pins Metal's behaviour the backend relies on.
    let ccw = render(&dev, &vs, &ps, (4, 4), fullscreen);
    assert!(ccw.iter().all(|p| *p == [1.0, 0.0, 0.0, 0.0]), "{ccw:?}");
    let idx = dev.new_buffer_with_bytes(&words(&[0, 2, 1])).unwrap();
    let cw = render(&dev, &vs, &ps, (4, 4), |enc| {
        enc.draw_indexed(Primitive::Triangle, 3, IndexType::U32, &idx, 0, 1, 0, 0)
    });
    // sample index 0 (no MSAA), primitive id 0 (first primitive)
    assert!(cw.iter().all(|p| *p == [0.0, 0.0, 0.0, 0.0]), "{cw:?}");
}

/// Wine's d3d11 test_vertex_id (expected values verified on Windows): SV_VertexID is
/// the raw index for indexed draws (BaseVertexLocation not added) and a 0-based
/// counter for non-indexed draws (StartVertexLocation not added); SV_InstanceID
/// excludes StartInstanceLocation. Draw parameters are passed to Metal unchanged.
#[test]
fn vertex_and_instance_ids_match_d3d_semantics() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    // The point-list variant (writes [[point_size]]).
    let points = vmmate_dxbc::msl::Options {
        point_size: true,
        ..Default::default()
    };
    let (t, vs) = compile_with(&dev, &shaders::vs_vertex_id_points(), points);
    let (_, ps) = compile(&dev, &shaders::ps_color());
    assert_eq!(t.inputs.len(), 1);
    let attrs = [VertexAttribute {
        location: t.inputs[0].attribute,
        format: VertexFormat::UINT,
        buffer: 0,
        offset: 0,
    }];
    let layouts = [VertexLayout {
        buffer: 0,
        stride: 4,
        instance_step_rate: 0,
    }];
    let vb = dev
        .new_buffer_with_bytes(&words(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 5, 6, 7]))
        .unwrap();
    let ib = dev
        .new_buffer_with_bytes(&words(&[6, 7, 8, 0, 1, 2]))
        .unwrap();
    // Returns the written points as (ID, instance, vertex id).
    let run = |draw: &dyn Fn(&mut RenderEncoder)| {
        let px = render_with(&dev, &vs, &ps, (16, 2), &attrs, &layouts, |enc| {
            enc.set_vertex_buffer(0, &vb, 0);
            draw(enc);
        });
        let mut got: Vec<[u32; 3]> = px
            .iter()
            .enumerate()
            .filter(|(_, p)| p[0] >= 0.0)
            .map(|(i, p)| {
                // the point landed at (ID, instance)
                assert_eq!((p[0] as usize, p[1] as usize), (i % 16, i / 16));
                [p[0] as u32, p[1] as u32, p[2] as u32]
            })
            .collect();
        got.sort();
        got
    };
    // DrawInstanced(3, 2, 0, 0)
    assert_eq!(
        run(&|e| e.draw(Primitive::Point, 0, 3, 2, 0)),
        [
            [0, 0, 0],
            [0, 1, 0],
            [1, 0, 1],
            [1, 1, 1],
            [2, 0, 2],
            [2, 1, 2]
        ]
    );
    // DrawInstanced(3, 1, StartVertexLocation 3, StartInstanceLocation 16)
    assert_eq!(
        run(&|e| e.draw(Primitive::Point, 3, 3, 1, 16)),
        [[3, 0, 0], [4, 0, 1], [5, 0, 2]]
    );
    // DrawIndexedInstanced(3, 2, 0, 0, 0)
    assert_eq!(
        run(&|e| e.draw_indexed(Primitive::Point, 3, IndexType::U32, &ib, 0, 2, 0, 0)),
        [
            [6, 0, 6],
            [6, 1, 6],
            [7, 0, 7],
            [7, 1, 7],
            [8, 0, 8],
            [8, 1, 8]
        ]
    );
    // DrawIndexedInstanced(3, 1, StartIndexLocation 3, BaseVertexLocation 9,
    // StartInstanceLocation 7)
    assert_eq!(
        run(&|e| e.draw_indexed(Primitive::Point, 3, IndexType::U32, &ib, 12, 1, 9, 7)),
        [[5, 0, 0], [6, 0, 1], [7, 0, 2]]
    );
}

/// Sparse D3D input registers (v3, v17, v29) bound through the compact attribute
/// indices the translator reports, with formats chosen from the "input layout".
#[test]
fn sparse_vertex_inputs_draw_through_compact_attributes() {
    vmmate_gpulock::gpu_test_guard!();
    let _pool = Pool::new();
    let dev = device();
    let (t, vs) = compile(&dev, &shaders::vs_sparse_inputs());
    let (_, ps) = compile(&dev, &shaders::ps_color());
    // input layout: (semantic, index, format, byte offset), one interleaved buffer
    let layout = [
        ("POSITION", 0, VertexFormat::FLOAT2, 0),
        ("COLOR", 0, VertexFormat::UCHAR4_NORMALIZED, 8),
        ("TEXCOORD", 5, VertexFormat::UINT, 12),
    ];
    let attributes: Vec<VertexAttribute> = t
        .inputs
        .iter()
        .map(|i| {
            let e = layout
                .iter()
                .find(|e| e.0.eq_ignore_ascii_case(&i.semantic) && e.1 == i.semantic_index)
                .unwrap();
            VertexAttribute {
                location: i.attribute,
                format: e.2,
                buffer: 0,
                offset: e.3,
            }
        })
        .collect();
    let mut verts = Vec::new();
    for (x, y) in [(-1.0f32, -1.0f32), (3.0, -1.0), (-1.0, 3.0)] {
        verts.extend(floats(&[x, y]));
        verts.extend([255, 0, 255, 0]);
        verts.extend(2u32.to_le_bytes());
    }
    let vb = dev.new_buffer_with_bytes(&verts).unwrap();
    let px = render_with(
        &dev,
        &vs,
        &ps,
        (4, 4),
        &attributes,
        &[VertexLayout {
            buffer: 0,
            stride: 16,
            instance_step_rate: 0,
        }],
        |enc| {
            enc.set_vertex_buffer(0, &vb, 0);
            fullscreen(enc);
        },
    );
    // unorm (1, 0, 1, 0) + 0.25 * 2
    assert!(px.iter().all(|p| *p == [1.5, 0.5, 1.5, 0.5]), "{px:?}");
}
