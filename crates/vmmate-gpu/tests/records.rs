//! Texture records (`VMMATE_GPU_RECORDS`, docs/designs/metal4-encoding.md section 10): the
//! same frames with records on and off give the same pixels, records are sent only when a
//! texture changed, and each texture is declared once per render encoder.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, List};

const TEX_A: u32 = 40;
const SRV_A: u32 = 41;
const TEX_B: u32 = 42;
const SRV_B: u32 = 43;
const TEX_R: u32 = 44;
const SRV_R: u32 = 45;
const RTV_R: u32 = 46;
const SAMPLING_PS: u32 = 47;
const SMP: u32 = 48;

/// A rig with the canned scene, texture records `on`, a sampling pixel shader and three
/// 1x1 textures: A (200, 100, 40), B (10, 20, 30), R (render target and SRV).
fn rig(on: bool) -> Rig {
    let mut rig = Rig::new();
    rig.exec.set_texture_records(on);
    assert_eq!(
        rig.exec.texture_records(),
        on,
        "argument buffers tier 2 expected"
    );
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[1.0, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    let sampling = sampling_pixel_shader();
    let a = [200u8, 100, 40, 255];
    let b = [10u8, 20, 30, 255];
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: TEX_A,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 1, 1),
            row_pitch: 4,
            init: Data::Inline(&a),
        },
        Cmd::CreateView {
            id: SRV_A,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(TEX_A),
        },
        Cmd::CreateTexture2D {
            id: TEX_B,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 1, 1),
            row_pitch: 4,
            init: Data::Inline(&b),
        },
        Cmd::CreateView {
            id: SRV_B,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(TEX_B),
        },
        Cmd::CreateTexture2D {
            id: TEX_R,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 1, 1),
            row_pitch: 4,
            init: Data::Inline(&[0u8; 4]),
        },
        Cmd::CreateView {
            id: SRV_R,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(TEX_R),
        },
        Cmd::CreateView {
            id: RTV_R,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(TEX_R),
        },
        Cmd::CreateShader {
            id: SAMPLING_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&sampling),
        },
        Cmd::CreateSampler {
            id: SMP,
            desc: sampler_desc(0, 3), // point, clamp
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn quad(x: f32, y: f32, w: f32) -> [Viewport; 1] {
    [Viewport {
        x,
        y,
        width: w,
        height: w,
        min_depth: 0.0,
        max_depth: 1.0,
    }]
}

/// Pass 1 renders B's colour into R (a draw sampling B). Pass 2 (the window target)
/// draws four quadrants: A, B, R (written by pass 1: hazard-tracked through the
/// record's declaration) and an unbound slot (a zero texture); then A again with the
/// same view (no new record) and a quadrant re-bound to A. Returns the presented pixels.
fn frame(rig: &mut Rig) -> Vec<u8> {
    let state = PipelineState {
        ps: SAMPLING_PS,
        ..state()
    };
    let r_colors = [ColorAttachment {
        rtv: RTV_R,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let (va, vb, vr, vz) = (
        quad(0.0, 0.0, 8.0),
        quad(8.0, 0.0, 8.0),
        quad(0.0, 8.0, 8.0),
        quad(8.0, 8.0, 8.0),
    );
    // the whole 1x1 target: a triangle around the center covers its one pixel
    let v1 = quad(0.0, 0.0, 1.0);
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let before = rig.frames.len();
    let cmds = vec![
        Cmd::BeginPass {
            colors: List::Slice(&r_colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state },
        vp(&v1),
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&[SMP]),
        },
        srv(&[SRV_B]),
        draw,
        Cmd::EndPass,
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&[SMP]),
        },
        vp(&va),
        srv(&[SRV_A]),
        draw,
        vp(&vb),
        srv(&[SRV_B]),
        draw,
        vp(&vr),
        srv(&[SRV_R]),
        draw,
        vp(&vz),
        srv(&[0]),
        draw,
        // same texture twice in a row: the second draw sends no record
        vp(&va),
        srv(&[SRV_A]),
        draw,
        draw,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ];
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].pixels.clone()
}

fn srv(v: &[u32]) -> Cmd<'_> {
    Cmd::SetShaderResources {
        stage: ShaderStage::Pixel,
        start_slot: 0,
        views: List::Slice(v),
    }
}

fn vp(v: &[Viewport]) -> Cmd<'_> {
    Cmd::SetViewports {
        viewports: List::Slice(v),
    }
}

fn px(p: &[u8], x: usize, y: usize) -> [u8; 4] {
    let i = (y * SIZE as usize + x) * 4;
    [p[i], p[i + 1], p[i + 2], p[i + 3]]
}

#[test]
fn texture_records_match_the_slot_path_pixel_for_pixel() {
    vmmate_gpulock::gpu_test_guard!();
    let mut slots = rig(false);
    let mut recs = rig(true);
    for round in 0..2 {
        let a = frame(&mut slots);
        let b = frame(&mut recs);
        // BGRA: A, B, R (= B rendered in pass 1), zero texture
        assert_eq!(px(&b, 4, 4), [40, 100, 200, 255], "round {round}: A");
        assert_eq!(px(&b, 12, 4), [30, 20, 10, 255], "round {round}: B");
        assert_eq!(
            px(&b, 4, 12),
            [30, 20, 10, 255],
            "round {round}: R after pass 1"
        );
        assert_eq!(a, b, "round {round}: records differ from slots");
    }
    let (s, r) = (slots.stats(), recs.stats());
    assert_eq!((s.records_sent, s.record_declares), (0, 0));
    // per frame: pass 1 one record; pass 2 A, B, R, zero, A (the repeated draw sends none)
    assert_eq!(r.records_sent, 2 * 6, "{r:?}");
    // per frame: B in pass 1; A, B, R, zero in pass 2 (A again is already declared)
    assert_eq!(r.record_declares, 2 * 5, "{r:?}");
    assert_eq!((s.draws, r.draws), (2 * 7, 2 * 7));
}

#[test]
fn texture_records_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["texture_records_match_the_slot_path_pixel_for_pixel"]);
}

const BUF: u32 = 60;
const SRV_BUF: u32 = 61;
const BUFFER_PS: u32 = 62;

fn f32s(v: [f32; 4]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// A typed buffer SRV (`Buffer<float4>`: a Metal texture buffer, i.e. a texture view of an
/// MTLBuffer) read through the record: pass 1 reads the initial contents, an
/// UpdateSubresource on the GPU timeline rewrites the buffer, pass 2 must read the new
/// contents (the record declares the view and its parent buffer: resident and
/// hazard-tracked). Returns the presented pixels.
fn buffer_frame(rig: &mut Rig, round: u32) -> Vec<u8> {
    let first = f32s([0.25, 0.5, 0.75, 1.0]);
    let second = f32s([1.0, 0.0, 0.5, 1.0]);
    if round == 0 {
        let ps = buffer_load_pixel_shader();
        rig.exec_cmds(&[
            Cmd::CreateShader {
                id: BUFFER_PS,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            },
            Cmd::CreateBuffer {
                id: BUF,
                desc: BufferDesc {
                    size: 16,
                    bind_flags: 8, // SHADER_RESOURCE
                    ..Default::default()
                },
                init: Data::Inline(&first),
            },
            Cmd::CreateView {
                id: SRV_BUF,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: BUF,
                    format: DXGI_R32G32B32A32_FLOAT,
                    dimension: 11, // BUFFEREX: first element 0, one element
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
    }
    let state = PipelineState {
        ps: BUFFER_PS,
        ..state()
    };
    let keep = [ColorAttachment {
        load: LoadAction::Load,
        ..COLORS[0]
    }];
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let (va, vb) = (quad(0.0, 0.0, 8.0), quad(8.0, 0.0, 8.0));
    let update = |data| Cmd::UpdateSubresource {
        id: BUF,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(data),
    };
    let (reset, rewrite) = (update(&first), update(&second));
    let bind = |colors| {
        vec![
            Cmd::BeginPass {
                colors,
                depth: DepthAttachment::default(),
            },
            Cmd::SetState { state },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS),
            },
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Vertex,
                slot: 0,
                buffer: VS_CB,
                offset: 0,
                size: 0,
            },
            srv(&[SRV_BUF]),
        ]
    };
    let before = rig.frames.len();
    let mut cmds = vec![reset];
    cmds.extend(bind(List::Slice(&COLORS)));
    cmds.extend([vp(&va), draw, Cmd::EndPass, rewrite]);
    cmds.extend(bind(List::Slice(&keep)));
    cmds.extend([
        vp(&vb),
        draw,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].pixels.clone()
}

#[test]
fn texture_records_read_buffer_srvs_after_gpu_updates() {
    vmmate_gpulock::gpu_test_guard!();
    let mut slots = rig(false);
    let mut recs = rig(true);
    for round in 0..2 {
        let a = buffer_frame(&mut slots, round);
        let b = buffer_frame(&mut recs, round);
        // BGRA: (0.25, 0.5, 0.75) then (1, 0, 0.5)
        assert_eq!(px(&b, 4, 4), [191, 128, 64, 255], "round {round}: first");
        assert_eq!(
            px(&b, 12, 4),
            [128, 0, 255, 255],
            "round {round}: rewritten"
        );
        assert_eq!(a, b, "round {round}: records differ from slots");
    }
    let r = recs.stats();
    // one record per pass; the view and its buffer declared once per pass
    assert_eq!(r.records_sent, 2 * 2, "{r:?}");
    assert_eq!(r.record_declares, 2 * 2, "{r:?}");
}

#[test]
fn texture_records_on_buffer_srvs_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["texture_records_read_buffer_srvs_after_gpu_updates"]);
}

/// ps_4_0 declaring t0-t7 (every declared slot is bound) and returning t0.sample(s0, v1.xy).
fn eight_texture_pixel_shader() -> Vec<u8> {
    let mut prog = vec![0x0000_0040, 0, 0x0300_005a, 0x0010_6000, 0];
    for n in 0..8 {
        prog.extend([0x0400_1858, 0x0010_7000, n, 0x0000_5555]); // dcl_resource_texture2d
    }
    #[rustfmt::skip]
    prog.extend([
        0x0900_0045, 0x0010_20f2, 0, 0x0010_1046, 1,       // sample o0, v1.xyxx,
        0x0010_7e46, 0, 0x0010_6000, 0,                    //   t0.xyzw, s0
        0x0100_003e,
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
        (b"SHDR", program(prog)),
    ])
}

/// Executor CPU per draw with M of 8 pixel-shader textures changing every draw, texture
/// records on and off (interleaved rounds; printed, not gated). Release mode:
///   cargo test --release -p vmmate-gpu --test records -- --ignored --nocapture
#[test]
#[ignore = "benchmark"]
fn bench_texture_records() {
    vmmate_gpulock::gpu_test_guard!();
    const POOL: u32 = 16;
    const PS8: u32 = 90;
    let ps8 = eight_texture_pixel_shader();
    let mk = |on: bool| {
        let mut r = rig(on);
        let mut cmds = vec![Cmd::CreateShader {
            id: PS8,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps8),
        }];
        let texel = [9u8, 9, 9, 255];
        for i in 0..POOL {
            cmds.push(Cmd::CreateTexture2D {
                id: 100 + 2 * i,
                desc: tex_desc(DXGI_R8G8B8A8_UNORM, 1, 1),
                row_pitch: 4,
                init: Data::Inline(&texel),
            });
            cmds.push(Cmd::CreateView {
                id: 101 + 2 * i,
                kind: ViewKind::ShaderResource,
                desc: rtv_desc(100 + 2 * i),
            });
        }
        r.exec_cmds(&cmds);
        assert_eq!(r.take_errors(), vec![]);
        r
    };
    let mut rigs = [mk(false), mk(true)];
    let views: Vec<u32> = (0..POOL).map(|i| 101 + 2 * i).collect();
    let state = PipelineState { ps: PS8, ..state() };
    let frame = |rig: &mut Rig, draws: u32, passes: u32, m: u32| -> Duration {
        let mut cmds = Vec::new();
        let mut sets: Vec<[u32; 8]> = Vec::new();
        for d in 0..draws {
            let mut v = [0u32; 8];
            for (k, slot) in v.iter_mut().enumerate() {
                // slots below m change every draw, the rest stay
                let k = k as u32;
                *slot = views[((if k < m { d + k } else { k }) % POOL) as usize];
            }
            sets.push(v);
        }
        let per = draws / passes;
        for (d, set) in sets.iter().enumerate() {
            if (d as u32).is_multiple_of(per) {
                if d > 0 {
                    cmds.push(Cmd::EndPass);
                }
                cmds.push(Cmd::BeginPass {
                    colors: List::Slice(&COLORS),
                    depth: DepthAttachment::default(),
                });
                cmds.push(Cmd::SetState { state });
                cmds.push(Cmd::SetViewports {
                    viewports: List::Slice(&VIEWPORT),
                });
                cmds.push(Cmd::SetVertexBuffers {
                    start_slot: 0,
                    buffers: List::Slice(&VBS),
                });
                cmds.push(Cmd::SetConstantBuffer {
                    stage: ShaderStage::Vertex,
                    slot: 0,
                    buffer: VS_CB,
                    offset: 0,
                    size: 0,
                });
                cmds.push(Cmd::SetSamplers {
                    stage: ShaderStage::Pixel,
                    start_slot: 0,
                    samplers: List::Slice(&[SMP]),
                });
                cmds.push(Cmd::SetShaderResources {
                    stage: ShaderStage::Pixel,
                    start_slot: 0,
                    views: List::Slice(set),
                });
            } else if m > 0 {
                cmds.push(Cmd::SetShaderResources {
                    stage: ShaderStage::Pixel,
                    start_slot: 0,
                    views: List::Slice(&set[..m as usize]),
                });
            }
            cmds.push(Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            });
        }
        cmds.push(Cmd::EndPass);
        rig.push(&cmds);
        let t = Instant::now();
        rig.run();
        let d = t.elapsed();
        rig.exec.wait_idle(&rig.c);
        d
    };
    for (draws, passes, m) in [
        (2000, 1, 0),
        (2000, 1, 1),
        (2000, 1, 4),
        (2000, 1, 8),
        (2000, 20, 4),
        (2000, 200, 4),
    ] {
        let mut t = [Vec::new(), Vec::new()];
        for _round in 0..5 {
            for (i, r) in rigs.iter_mut().enumerate() {
                frame(r, draws, passes, m); // warm-up
                for _ in 0..10 {
                    t[i].push(frame(r, draws, passes, m));
                }
            }
        }
        let med = |v: &mut Vec<Duration>| {
            v.sort();
            v[v.len() / 2].as_nanos() as f64 / f64::from(draws)
        };
        let (a, b) = (med(&mut t[0]), med(&mut t[1]));
        eprintln!(
            "{draws} draws / {passes} passes / {m} of 8 textures changing per draw: \
             slots {a:.0} ns/draw, records {b:.0} ns/draw ({:+.0} %)",
            (b / a - 1.0) * 100.0
        );
    }
    for r in &rigs {
        assert_eq!(r.take_errors(), vec![]);
    }
    let s = rigs[1].stats();
    eprintln!(
        "records: sent {}, declared {}",
        s.records_sent, s.record_declares
    );
}

/// ST-2: a pipeline change keeps the bound constant buffers (Metal keeps an encoder's buffer
/// bindings), so a frame that switches shaders between draws binds as many constant buffers
/// as the same frame without the switches.
#[test]
fn a_shader_switch_resends_no_constant_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(false);
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let v = quad(0.0, 0.0, 16.0);
    let sampling = PipelineState {
        ps: SAMPLING_PS,
        ..state()
    };
    let mut frame_binds = |switch: bool| {
        let before = rig.stats().cb_binds;
        let mid = if switch { sampling } else { state() };
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState { state: state() },
            vp(&v),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS),
            },
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Vertex,
                slot: 0,
                buffer: VS_CB,
                offset: 0,
                size: 0,
            },
            // the canned pixel shader reads cb0 (the sampling one reads none)
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Pixel,
                slot: 0,
                buffer: VS_CB,
                offset: 0,
                size: 0,
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&[SMP]),
            },
            srv(&[SRV_A]),
            draw,
            Cmd::SetState { state: mid },
            draw,
            Cmd::SetState { state: state() },
            draw,
            Cmd::EndPass,
            Cmd::Present {
                texture: RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        rig.stats().cb_binds - before
    };
    let plain = frame_binds(false);
    let switched = frame_binds(true);
    assert!(plain >= 1, "a frame binds the vertex shader's buffer");
    assert_eq!(switched, plain, "shader switches resent a constant buffer");
}

const PS_BIG: u32 = 50;
const PS_CB: u32 = 51;
const TEX_VS: u32 = 52;
const ZERO_CB: u32 = 53;

/// vs_4_0: o0 = float4(v0.xy, 0, 1); o1 = t0.ld(0, 0) (a vertex stage that reads a texture).
fn texture_vertex_shader() -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0001_0040, 0,
        0x0400_1858, 0x0010_7000, 0, 0x0000_5555,              // dcl_resource_texture2d t0
        0x0500_0036, 0x0010_2032, 0, 0x0010_1046, 0,           // mov o0.xy, v0.xy
        0x0800_0036, 0x0010_20c2, 0, 0x0000_4e46, 0, 0, 0, 0x3f80_0000,
        0x0a00_002d, 0x0010_20f2, 1, 0x0000_4002, 0, 0, 0, 0,  // ld o1.xyzw, l(0, 0, 0, 0),
        0x0010_7e46, 0,                                        //   t0.xyzw
        0x0100_003e,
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

fn ps_cb(buffer: u32) -> Cmd<'static> {
    Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 0,
        buffer,
        offset: 0,
        size: 0,
    }
}

/// ST-2 with pixels: a pixel shader declaring 64 bytes of cb0 reads a 16-byte buffer through
/// a padded copy. Across a switch to a texture-record shader and back the copy stays bound,
/// and an update of the buffer between two draws of one state reaches the second draw.
#[test]
fn padded_constant_buffers_survive_shader_switches_and_follow_updates() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(true);
    let big = pixel_shader_with_cb_size(4);
    let white = floats(&[1.0, 1.0, 1.0, 1.0]);
    let black = floats(&[-1.0, -1.0, -1.0, -1.0]);
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: PS_BIG,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&big),
        },
        Cmd::CreateBuffer {
            id: PS_CB,
            desc: BufferDesc {
                size: 16,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(&white),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let (q1, q2, q3, q4) = (
        quad(0.0, 0.0, 8.0),
        quad(8.0, 0.0, 8.0),
        quad(0.0, 8.0, 8.0),
        quad(8.0, 8.0, 8.0),
    );
    let big_state = PipelineState {
        ps: PS_BIG,
        ..state()
    };
    let before = rig.frames.len();
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: big_state },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        ps_cb(PS_CB),
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&[SMP]),
        },
        srv(&[SRV_A]),
        vp(&q1),
        draw,
        Cmd::SetState {
            state: PipelineState {
                ps: SAMPLING_PS,
                ..state()
            },
        },
        vp(&q2),
        draw,
        Cmd::SetState { state: big_state },
        vp(&q3),
        draw,
        Cmd::UpdateSubresource {
            id: PS_CB,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&black),
        },
        vp(&q4),
        draw,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let p = rig.frames[before].pixels.clone();
    assert_eq!(px(&p, 4, 4), [255, 255, 255, 255], "before the switch");
    assert_eq!(
        px(&p, 12, 4),
        [40, 100, 200, 255],
        "the record shader samples A"
    );
    assert_eq!(px(&p, 4, 12), [255, 255, 255, 255], "after the switch back");
    assert_eq!(
        px(&p, 12, 12)[..3],
        [0, 0, 0],
        "the updated buffer reached the draw"
    );
}

/// ST-3: a texture rendered in one pass (fragment stage) and read by the next pass's vertex
/// stage through its texture record: the record declares it for the vertex stage, so the
/// vertex reads wait for the writer and see its colour.
#[test]
fn a_vertex_record_reads_what_the_previous_pass_rendered() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(true);
    let vs = texture_vertex_shader();
    let zero = floats(&[0.0, 0.0, 0.0, 0.0]);
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: TEX_VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: ZERO_CB,
            desc: BufferDesc {
                size: 16,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(&zero),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let r_colors = [ColorAttachment {
        rtv: RTV_R,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let (v1, full) = (quad(0.0, 0.0, 1.0), quad(0.0, 0.0, 16.0));
    for round in 0..2 {
        let before = rig.frames.len();
        rig.exec_cmds(&[
            // pass 1: R = B (a pixel record samples B)
            Cmd::BeginPass {
                colors: List::Slice(&r_colors),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    ps: SAMPLING_PS,
                    ..state()
                },
            },
            vp(&v1),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS),
            },
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Vertex,
                slot: 0,
                buffer: VS_CB,
                offset: 0,
                size: 0,
            },
            Cmd::SetSamplers {
                stage: ShaderStage::Pixel,
                start_slot: 0,
                samplers: List::Slice(&[SMP]),
            },
            srv(&[SRV_B]),
            draw,
            Cmd::EndPass,
            // pass 2: the vertex stage reads R; the pixel shader passes its colour on
            Cmd::BeginPass {
                colors: List::Slice(&COLORS),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState {
                state: PipelineState {
                    vs: TEX_VS,
                    ..state()
                },
            },
            vp(&full),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS),
            },
            Cmd::SetShaderResources {
                stage: ShaderStage::Vertex,
                start_slot: 0,
                views: List::Slice(&[SRV_R]),
            },
            ps_cb(ZERO_CB),
            draw,
            Cmd::EndPass,
            Cmd::Present {
                texture: RT,
                hwnd: HWND,
                sync_interval: 0,
                flags: 0,
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let p = rig.frames[before].pixels.clone();
        assert_eq!(
            px(&p, 8, 8),
            [30, 20, 10, 255],
            "round {round}: R as rendered"
        );
    }
}
