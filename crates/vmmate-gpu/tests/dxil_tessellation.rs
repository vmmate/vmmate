//! DXIL tessellation (protocol 1.20, `Ext::SetTessShaders`; docs/designs/d3d12.md 12.22):
//! the vertex shader and the hull shader's two functions as compute kernels, the domain
//! shader as a post-tessellation vertex function. HLSL in
//! crates/vmmate-dxil/tests/tess/gpu.hlsl (DXC). Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const TVS: u32 = 600;
const TPS: u32 = 601;
const TLAYOUT: u32 = 602;
const HS_TRI: u32 = 603;
const DS_TRI: u32 = 604;
const HS_QUAD: u32 = 605;
const DS_QUAD: u32 = 606;
const TRI_VB: u32 = 607;
const QUAD_VB: u32 = 608;
const QUAD_IB: u32 = 609;
const CULL_NONE: u32 = 610;
const OFF: u64 = 4096;

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/tess/{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn buffer(id: u32, bytes: &[u8], bind_flags: u32) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: bytes.len() as u32,
            bind_flags,
            ..Default::default()
        },
        init: Data::Inline(bytes),
    }
}

fn shader(id: u32, stage: ShaderStage, bytes: &[u8]) -> Cmd<'_> {
    Cmd::CreateShader {
        id,
        stage,
        dxbc: Data::Inline(bytes),
    }
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    #[rustfmt::skip]
    let tri = floats(&[
        // two patches side by side, clockwise on screen (bottom-left, top, bottom-right)
        -1.0, -1.0,  1.0, 0.0, 0.0, 1.0,
        -0.5,  1.0,  0.0, 1.0, 0.0, 1.0,
         0.0, -1.0,  0.0, 0.0, 1.0, 1.0,
         0.0, -1.0,  1.0, 0.0, 0.0, 1.0,
         0.5,  1.0,  0.0, 1.0, 0.0, 1.0,
         1.0, -1.0,  0.0, 0.0, 1.0, 1.0,
    ]);
    #[rustfmt::skip]
    let quad = floats(&[
        // p0 top-left, p1 top-right, p2 bottom-left, p3 bottom-right; p1's color is the tint
        -1.0,  1.0,  0.0, 0.0, 0.0, 1.0,
         1.0,  1.0,  1.0, 0.0, 1.0, 1.0,
        -1.0, -1.0,  0.0, 0.0, 0.0, 1.0,
         1.0, -1.0,  0.0, 0.0, 0.0, 1.0,
         9.0,  9.0,  9.0, 9.0, 9.0, 9.0,
    ]);
    let idx: Vec<u8> = [0u16, 1, 2, 3]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let vs = cso("vs");
    let (ps, ht, dt, hq, dq) = (
        cso("ps"),
        cso("hs_tri"),
        cso("ds_tri"),
        cso("hs_quad"),
        cso("ds_quad"),
    );
    rig.exec_cmds(&[
        shader(TVS, ShaderStage::Vertex, &vs),
        shader(TPS, ShaderStage::Pixel, &ps),
        shader(HS_TRI, ShaderStage::Hull, &ht),
        shader(DS_TRI, ShaderStage::Domain, &dt),
        shader(HS_QUAD, ShaderStage::Hull, &hq),
        shader(DS_QUAD, ShaderStage::Domain, &dq),
        Cmd::CreateInputLayout {
            id: TLAYOUT,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(&vs),
        },
        buffer(TRI_VB, &tri, 1),
        buffer(QUAD_VB, &quad, 1),
        buffer(QUAD_IB, &idx, 2),
        Cmd::CreateRasterizerState {
            id: CULL_NONE,
            desc: RasterizerDesc {
                fill: 3,
                cull: 1,
                depth_clip: true,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn pixels(rig: &mut Rig) -> Vec<[u8; 4]> {
    let len = u64::from(SIZE * SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: RT,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.heap[OFF as usize..(OFF + len) as usize]
        .chunks(4)
        .map(|c| c.try_into().unwrap())
        .collect()
}

fn at(p: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
    p[(y * SIZE + x) as usize]
}

/// One pass (cleared blue): the tessellation pair, factors `(edges, inside, mode)` in b0 of
/// both hull and domain stages, then `draw`.
#[allow(
    clippy::too_many_arguments,
    reason = "one pass's operands, each used once"
)]
fn pass(
    rig: &mut Rig,
    hs: u32,
    ds: u32,
    vb: u32,
    topology: u32,
    factors: &[f32; 8],
    draw: Cmd<'_>,
    indexed: bool,
) {
    pass_with(rig, hs, ds, vb, topology, factors, draw, indexed, &[]);
}

/// [`pass`] with `pre` sent in the pass before the draw (heap tables).
#[allow(
    clippy::too_many_arguments,
    reason = "one pass's operands, each used once"
)]
fn pass_with(
    rig: &mut Rig,
    hs: u32,
    ds: u32,
    vb: u32,
    topology: u32,
    factors: &[f32; 8],
    draw: Cmd<'_>,
    indexed: bool,
    pre: &[Any<'_>],
) {
    pass_draws(rig, hs, ds, vb, topology, factors, &[draw], indexed, pre);
}

/// [`pass_with`] with several draws in the pass.
#[allow(
    clippy::too_many_arguments,
    reason = "one pass's operands, each used once"
)]
fn pass_draws(
    rig: &mut Rig,
    hs: u32,
    ds: u32,
    vb: u32,
    topology: u32,
    factors: &[f32; 8],
    draws: &[Cmd<'_>],
    indexed: bool,
    pre: &[Any<'_>],
) {
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: vb,
        stride: 24,
        offset: 0,
    }];
    let cb = floats(factors);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: TVS,
                ps: TPS,
                input_layout: TLAYOUT,
                topology,
                rasterizer: RASTER.with(|r| r.get()),
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Hull,
            slot: 0,
            bytes: &cb,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Domain,
            slot: 0,
            bytes: &cb,
        },
    ]);
    if indexed {
        rig.exec_cmds(&[Cmd::SetIndexBuffer {
            buffer: QUAD_IB,
            format: 57, // R16_UINT
            offset: 0,
        }]);
    }
    rig.exec_cmds(pre);
    rig.exec_cmds(&[Ext::SetTessShaders { hs, ds }]);
    rig.exec_cmds(draws);
    rig.exec_cmds(&[Cmd::EndPass]);
}

const BLUE: [u8; 4] = [0, 0, 255, 255];

thread_local! {
    /// The rasterizer state of [`pass`] (0: D3D's default, back faces culled).
    static RASTER: std::cell::Cell<u32> = const { std::cell::Cell::new(CULL_NONE) };
}

fn dump(p: &[[u8; 4]]) -> String {
    p.chunks(SIZE as usize)
        .map(|r| {
            r.iter()
                .map(|c| {
                    if *c == BLUE {
                        '.'
                    } else if c[0] > c[1] {
                        'r'
                    } else if c[1] > 0 {
                        'g'
                    } else {
                        'x'
                    }
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn draw(n: u32) -> Cmd<'static> {
    Cmd::Draw {
        vertex_count: n,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    }
}

/// Two triangle patches (integer partitioning, factors 3): SV_DomainLocation is
/// barycentric with u weighting control point 0 (the DS colors pixels by it), patches cover
/// their triangles, and the patch constant function's SV_PrimitiveID / input / output
/// control point reads reach the domain shader (mode 1).
#[test]
fn dxil_triangle_patches_tessellate() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    pass(
        &mut rig,
        HS_TRI,
        DS_TRI,
        TRI_VB,
        35,
        &[3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0],
        draw(6),
        false,
    );
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    // near control point 0 (bottom-left of the left patch): u ~ 1 -> red dominates
    let bl = at(&p, 1, 14);
    assert!(bl[0] > 150 && bl[1] < 100, "near p0: {bl:?}");
    // near p1 (top of the left patch, x ~ 3, y ~ 3): green dominates
    let top = at(&p, 3, 3);
    assert!(top[1] > 150 && top[0] < 100, "near p1: {top:?}");
    // outside both patches: the clear color
    assert_eq!(at(&p, 15, 0), BLUE);
    assert!(rig.stats().tess_draws >= 1);
    // mode 1: red = 0.25 * ip[0].r + 0.25 * op[2].g + 0.5 * SV_PrimitiveID
    let mut fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1); // mode (uint 1)
    pass(&mut rig, HS_TRI, DS_TRI, TRI_VB, 35, &fac, draw(6), false);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    // left patch: 0.25 * 1 + 0.25 * 0 + 0 = 0.25 -> 64; right patch: 0.25 + 0.5 = 0.75 -> 191
    let (l, r) = (at(&p, 4, 12), at(&p, 12, 12));
    assert!((60..=68).contains(&l[0]) && l[1] == 0, "left patch: {l:?}");
    assert!(
        (187..=195).contains(&r[0]) && r[1] == 0,
        "right patch: {r:?}"
    );
}

/// Edge factors of 0 or NaN cull the patch (D3D); negative ones too.
#[test]
fn dxil_zero_and_nan_factors_cull() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    for bad in [0.0, f32::NAN, -2.0] {
        pass(
            &mut rig,
            HS_TRI,
            DS_TRI,
            TRI_VB,
            35,
            &[bad, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0],
            draw(6),
            false,
        );
        assert_eq!(rig.take_errors(), vec![]);
        let p = pixels(&mut rig);
        assert!(p.iter().all(|&c| c == BLUE), "factor {bad}: patches drawn");
    }
}

/// A quad patch (fractional odd), indexed: SV_DomainLocation (u along p0 -> p1, v along
/// p0 -> p2) and a patch constant (p1's color) reach the domain shader; a trailing partial
/// patch is not drawn.
#[test]
fn dxil_quad_patch_tessellates_indexed() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let d = Cmd::DrawIndexed {
        index_count: 4,
        instance_count: 1,
        start_index: 0,
        base_vertex: 0,
        start_instance: 0,
    };
    pass(
        &mut rig,
        HS_QUAD,
        DS_QUAD,
        QUAD_VB,
        36,
        &[4.0, 4.0, 4.0, 4.0, 4.0, 4.0, 0.0, 0.0],
        d,
        true,
    );
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    // top-left: (u, v) ~ (0, 0); top-right: u ~ 1; bottom-left: v ~ 1
    let (tl, tr, bl) = (at(&p, 0, 0), at(&p, 15, 0), at(&p, 0, 15));
    assert!(tl[0] < 20 && tl[1] < 20, "top-left {tl:?}");
    assert!(tr[0] > 235 && tr[1] < 20, "top-right {tr:?}");
    assert!(bl[0] < 20 && bl[1] > 235, "bottom-left {bl:?}");
    let mut fac = [4.0, 4.0, 4.0, 4.0, 4.0, 4.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1);
    let d = Cmd::DrawIndexed {
        index_count: 4,
        instance_count: 1,
        start_index: 0,
        base_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, HS_QUAD, DS_QUAD, QUAD_VB, 36, &fac, d, true);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_eq!(at(&p, 8, 8), [255, 0, 255, 255], "the tint (p1's color)");
}

/// D3D's output winding: `triangle_cw` patches drawn clockwise on screen survive D3D's
/// default back-face culling (Metal's tessellator winds the other way for the same domain
/// coordinates: the pipeline flips it), for both domains.
#[test]
fn dxil_tessellated_triangles_keep_d3d_winding() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    RASTER.with(|r| r.set(0));
    pass(
        &mut rig,
        HS_TRI,
        DS_TRI,
        TRI_VB,
        35,
        &[3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0],
        draw(6),
        false,
    );
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_ne!(at(&p, 4, 12), BLUE, "triangle patch culled:\n{}", dump(&p));
    let d = Cmd::DrawIndexed {
        index_count: 4,
        instance_count: 1,
        start_index: 0,
        base_vertex: 0,
        start_instance: 0,
    };
    pass(
        &mut rig,
        HS_QUAD,
        DS_QUAD,
        QUAD_VB,
        36,
        &[4.0, 4.0, 4.0, 4.0, 4.0, 4.0, 0.0, 0.0],
        d,
        true,
    );
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_ne!(at(&p, 8, 8), BLUE, "quad patch culled:\n{}", dump(&p));
}

/// The tessellation tests under Metal's API validation layer (every buffer argument of the
/// kernels and the post-tessellation vertex function bound, factor buffer sizes).
/// Scratch comes from a ring (M1 of the tess2 review): small draws share chunks that come
/// back once their command buffer completed, and a command buffer whose tessellated draws
/// pass the scratch budget (256 MiB) is committed early instead of growing.
#[test]
fn tessellation_scratch_is_ringed_and_budgeted() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let fac = [1.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let inst = |n: u32| Cmd::Draw {
        vertex_count: 6,
        instance_count: n,
        start_vertex: 0,
        start_instance: 0,
    };
    // 6 frames of 12 passes of 4000 instances (8000 patches) each
    const FRAMES: u64 = 6;
    let mut made = Vec::new();
    for _ in 0..FRAMES {
        for _ in 0..12 {
            pass(
                &mut rig,
                HS_TRI,
                DS_TRI,
                TRI_VB,
                35,
                &fac,
                inst(4000),
                false,
            );
        }
        assert_eq!(rig.take_errors(), vec![]);
        let p = pixels(&mut rig);
        assert_ne!(at(&p, 4, 12), BLUE, "patches drawn");
        made.push(rig.stats().tess_scratch_made);
    }
    assert!(made[0] >= 1, "{made:?}");
    // Later frames reuse the completed frames' chunks: the chunks made stay within what one
    // frame needs with no reuse inside it (RING_CHUNK 8 MiB; the chunk being filled carries
    // over, and its tail is too short for a draw). Frame 1's own count is no bound: each pass
    // commits, so a GPU that finishes passes early hands chunks back within the frame and
    // frame 1 makes fewer than a later frame the GPU runs behind ([3, 4, 5] seen), and the
    // count may still rise towards the bound after frame 3. Over 6 frames a leak of a chunk
    // per frame passes the bound from any start (the bound is at most 4 chunks above frame
    // 1's count here), so the bound on the last frame is the leak check.
    let per_draw = rig.stats().tess_scratch_bytes / (12 * FRAMES);
    let per_chunk = (8u64 << 20) / per_draw;
    assert!(per_chunk >= 1, "a draw fits a chunk: {per_draw}");
    let frame = 12u64.div_ceil(per_chunk) + 1;
    assert!(
        made[FRAMES as usize - 1] <= frame,
        "chunks grow per frame: {made:?}, one frame {frame}"
    );
    eprintln!("tess ring: chunks made per frame {made:?}, one frame's bound {frame}");
    // one pass of 12 draws of ~25 MiB of scratch each: past the budget, committed early
    let before = rig.stats().tess_budget_commits;
    let draws: Vec<Cmd<'_>> = (0..12).map(|_| inst(50_000)).collect();
    pass_draws(
        &mut rig,
        HS_TRI,
        DS_TRI,
        TRI_VB,
        35,
        &fac,
        &draws,
        false,
        &[],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_ne!(at(&p, 4, 12), BLUE);
    let s = rig.stats();
    assert!(s.tess_draws >= 48, "{s:?}");
    assert!(s.tess_budget_commits > before, "no early commit: {s:?}");
}

/// Many small tessellated draws (about 1.1 MiB of scratch each, below the ring's 8 MiB chunks)
/// in one pass: the ring shares chunks, early commits hand completed ones back, and scratch
/// in flight stays under the cap (tess.rs IN_FLIGHT_CAP), so the chunks made stay bounded
/// by the cap, not by the draws.
#[test]
fn tessellation_small_draws_keep_the_ring_bounded() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let fac = [1.0, 1.0, 1.0, 0.0, 1.0, 0.0, 0.0, 0.0];
    let draws: Vec<Cmd<'_>> = (0..640)
        .map(|_| Cmd::Draw {
            vertex_count: 6,
            instance_count: 3000,
            start_vertex: 0,
            start_instance: 0,
        })
        .collect();
    let mut made = Vec::new();
    for _ in 0..2 {
        pass_draws(
            &mut rig,
            HS_TRI,
            DS_TRI,
            TRI_VB,
            35,
            &fac,
            &draws,
            false,
            &[],
        );
        assert_eq!(rig.take_errors(), vec![]);
        let p = pixels(&mut rig);
        assert_ne!(at(&p, 4, 12), BLUE, "patches drawn");
        made.push(rig.stats().tess_scratch_made);
    }
    // (command buffers here end at the executor's encoder limit before the 256 MiB budget;
    // whether the in-flight cap waits depends on the GPU's pace: tess_ring_waits not asserted)
    let s = rig.stats();
    // the cap in chunks (tess.rs IN_FLIGHT_CAP 512 MiB / RING_CHUNK 8 MiB), the chunk being
    // filled and one of retirement lag
    let cap = (512 / 8) + 2;
    assert!(
        made[0] <= cap,
        "chunks made {made:?} past the cap {cap}: {s:?}"
    );
    // the second pass runs on the first one's chunks (kept free: tess.rs RING_FREE)
    assert!(made[1] <= made[0] + 2, "chunks grow per pass: {made:?}");
}

#[test]
fn tessellation_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "dxil_triangle_patches_tessellate",
        "dxil_zero_and_nan_factors_cull",
        "dxil_quad_patch_tessellates_indexed",
        "dxil_tessellated_triangles_keep_d3d_winding",
        "a_hull_shader_writing_a_heap_uav_is_not_hoisted",
        "hoisted_prepasses_unbind_the_previous_draws_slots",
    ]);
}

/// Heap ranges in the tessellation stages (protocol 1.20): the patch-constant function (hull
/// stage heaps, bound in the compute pre-pass) reads record `mode`, the domain shader (domain
/// stage heaps, on the render vertex stage) record `mode + 1`; without the stages' heap tables
/// (no heap) both read the null record (zeros).
#[test]
fn dxil_tessellation_stages_read_heap_ranges() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
    const HS_H: u32 = 620;
    const DS_H: u32 = 621;
    const HEAP: u32 = 622;
    const TINT: u32 = 630; // buffers TINT + i, their views TINT + 10 + i
    let mut rig = rig();
    let map = [
        Entry {
            class: 0,
            space: 1,
            lower: 0,
            count: u32::MAX,
            slot: HEAP_TABLE,
        },
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ];
    let hs = attach(&cso("hs_tri_heap"), &map).expect("slot map");
    let ds = attach(&cso("ds_tri_heap"), &map).expect("slot map");
    let tints = [
        [0.0f32, 0.0, 0.0, 1.0],
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
    ];
    let data: Vec<Vec<u8>> = tints.iter().map(|t| floats(t)).collect();
    let mut cmds: Vec<Any<'_>> = vec![
        shader(HS_H, ShaderStage::Hull, &hs).into(),
        shader(DS_H, ShaderStage::Domain, &ds).into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 8,
            samplers: false,
        }
        .into(),
    ];
    for (i, d) in data.iter().enumerate() {
        let i = i as u32;
        cmds.push(buffer(TINT + i, d, 8).into());
        cmds.push(
            Cmd::CreateView {
                id: TINT + 10 + i,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: TINT + i,
                    format: DXGI_R32G32B32A32_FLOAT,
                    dimension: 11, // BUFFEREX
                    mip: 0,
                    mip_levels: 1,
                    ..Default::default()
                },
            }
            .into(),
        );
    }
    rig.exec_cmds(&cmds);
    use heap_record::SRV;
    let recs: Vec<u32> = (0..3).flat_map(|i| [SRV, TINT + 10 + i, 0, 0]).collect();
    rig.exec_cmds(&[Ext::HeapWrite {
        heap: HEAP,
        first: 0,
        entries: List::Slice(&recs),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let bases = [0u32];
    let tables = |stage| -> Any<'_> {
        Ext::HeapTables {
            stage,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&bases),
        }
        .into()
    };
    let mut fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1); // mode 1: records 1 (red) and 2 (green)
    let pre = [tables(ShaderStage::Hull), tables(ShaderStage::Domain)];
    pass_with(&mut rig, HS_H, DS_H, TRI_VB, 35, &fac, draw(6), false, &pre);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_eq!(at(&p, 4, 12), [255, 255, 0, 255], "left patch");
    assert_eq!(at(&p, 12, 12), [255, 255, 0, 255], "right patch");
    assert_eq!(at(&p, 15, 0), BLUE);
    assert!(rig.stats().heap_draws >= 2, "{:?}", rig.stats());
    // no heap for the tessellation stages (tables persist across passes): null records
    let none = |stage| -> Any<'_> {
        Ext::HeapTables {
            stage,
            res: 0,
            smp: 0,
            bases: List::Slice(&bases),
        }
        .into()
    };
    let pre = [none(ShaderStage::Hull), none(ShaderStage::Domain)];
    pass_with(&mut rig, HS_H, DS_H, TRI_VB, 35, &fac, draw(6), false, &pre);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_eq!(at(&p, 4, 12), [0, 0, 0, 255], "no tables");
}

/// A domain shader with a heap-range UAV (Wicked's bindless RW buffers): it reads word 0
/// (green) and atomically counts its invocations in word 1, which the readback sees.
#[test]
fn dxil_domain_shader_writes_a_heap_range_uav() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
    const HS_H: u32 = 640;
    const DS_W: u32 = 641;
    const HEAP: u32 = 642;
    const TINT: u32 = 643;
    const TINT_SRV: u32 = 644;
    const OUT: u32 = 645;
    const OUT_UAV: u32 = 646;
    let mut rig = rig();
    let heap = |class, space, t| Entry {
        class,
        space,
        lower: 0,
        count: u32::MAX,
        slot: HEAP_TABLE | t,
    };
    let map = [
        heap(0, 1, 0),
        heap(1, 2, 1),
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ];
    let hs = attach(&cso("hs_tri_heap"), &map).expect("slot map");
    let ds = attach(&cso("ds_tri_rw"), &map).expect("slot map");
    let tint = floats(&[1.0, 0.0, 0.0, 1.0]);
    let mut out = 1.0f32.to_bits().to_le_bytes().to_vec();
    out.extend_from_slice(&[0u8; 12]);
    rig.exec_cmds::<Any<'_>>(&[
        shader(HS_H, ShaderStage::Hull, &hs).into(),
        shader(DS_W, ShaderStage::Domain, &ds).into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 8,
            samplers: false,
        }
        .into(),
        buffer(TINT, &tint, 8).into(),
        Cmd::CreateView {
            id: TINT_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: TINT,
                format: DXGI_R32G32B32A32_FLOAT,
                dimension: 11,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        buffer(OUT, &out, 0x80).into(),
        Ext::CreateUnorderedAccessView {
            id: OUT_UAV,
            desc: UavDesc {
                resource: OUT,
                format: 39, // R32_TYPELESS
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: 1, // RAW
            },
        }
        .into(),
    ]);
    use heap_record::{SRV, UAV};
    // record 1: the tint (patch constants read htint[mode]); record 0 of table 1: the UAV
    let recs = [SRV, TINT_SRV, 0, 0, SRV, TINT_SRV, 0, 0, UAV, OUT_UAV, 0, 0];
    rig.exec_cmds(&[Ext::HeapWrite {
        heap: HEAP,
        first: 0,
        entries: List::Slice(&recs),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let hull = [0u32];
    let dom = [0u32, 2];
    let pre: [Any<'_>; 2] = [
        Ext::HeapTables {
            stage: ShaderStage::Hull,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&hull),
        }
        .into(),
        Ext::HeapTables {
            stage: ShaderStage::Domain,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&dom),
        }
        .into(),
    ];
    let mut fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1); // mode 1: htint[1], rw[0]
    pass_with(&mut rig, HS_H, DS_W, TRI_VB, 35, &fac, draw(6), false, &pre);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_eq!(at(&p, 4, 12), [255, 255, 0, 255], "left patch");
    // word 1: the domain shader ran (at least the tessellated vertices of both patches)
    let len = 16u64;
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: OUT,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let w = &rig.heap[OFF as usize..(OFF + len) as usize];
    let count = u32::from_le_bytes(w[4..8].try_into().unwrap());
    assert!(count >= 6, "domain shader invocations counted: {count}");
    // a domain shader that writes memory: a later pre-pass of the same pass may read it, so
    // it is not hoisted ahead of that draw (design 12.26, rule 3): the pass splits
    let before = rig.stats();
    pass_draws(
        &mut rig,
        HS_H,
        DS_W,
        TRI_VB,
        35,
        &fac,
        &[draw(6), draw(6)],
        false,
        &pre,
    );
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert!(
        s.tess_splits > before.tess_splits,
        "no split after a UAV write: {s:?}"
    );
}

/// Several tessellated draws in one pass (design 12.26): once the pass is known to hold
/// them, their pre-passes run in the batch's prologue and the pass keeps one render encoder
/// (no split per draw); the pixels are those of the split path.
#[test]
fn tessellated_draws_of_a_pass_share_one_encoder() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    let draws = [draw(6), draw(6), draw(6), draw(6)];
    let mut shots = Vec::new();
    let mut deltas = Vec::new();
    for _ in 0..3 {
        let a = rig.stats();
        pass_draws(
            &mut rig,
            HS_TRI,
            DS_TRI,
            TRI_VB,
            35,
            &fac,
            &draws,
            false,
            &[],
        );
        let b = rig.stats();
        assert_eq!(rig.take_errors(), vec![]);
        shots.push(pixels(&mut rig));
        deltas.push((
            b.tess_hoisted - a.tess_hoisted,
            b.tess_splits - a.tess_splits,
            // (each `exec_cmds` drain commits: the rig reopens the pass after its setup
            // commands, `reopen_commit`; not a split)
            (b.render_encoders - a.render_encoders) - (b.reopen_commit - a.reopen_commit),
        ));
    }
    // the later passes are predicted (the first may already hoist on an empty batch)
    for &(hoisted, splits, encoders) in &deltas[1..] {
        assert_eq!(
            (hoisted, splits, encoders),
            (4, 0, 1),
            "{deltas:?} {:?}",
            rig.stats()
        );
    }
    assert!(
        rig.stats().tess_hoist_commits + deltas[0].0 > 0,
        "{:?}",
        rig.stats()
    );
    assert_eq!(shots[0], shots[1], "hoisted pixels differ");
    assert_eq!(shots[1], shots[2]);
    let p = &shots[2];
    let bl = at(p, 1, 14);
    assert!(bl[0] > 150 && bl[1] < 100, "near p0: {bl:?}");
    assert_eq!(at(p, 15, 0), BLUE);
}

/// A tessellated draw whose hull shader writes memory through a
/// heap-range UAV is never hoisted into the prologue. Draw A's domain shader reads green from
/// buffer B (heap SRV); draw C's hull shader then clears that green (heap UAV, its patches
/// culled). Hoisted, C's kernels would run before A's render: A must still see green.
#[test]
fn a_hull_shader_writing_a_heap_uav_is_not_hoisted() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
    const HS_H: u32 = 660;
    const DS_H: u32 = 661;
    const HS_W: u32 = 662;
    const HEAP: u32 = 663;
    const B: u32 = 664;
    const B_SRV: u32 = 665;
    const B_UAV: u32 = 666;
    let mut rig = rig();
    let heap = |class, space, t| Entry {
        class,
        space,
        lower: 0,
        count: u32::MAX,
        slot: HEAP_TABLE | t,
    };
    let map = [
        heap(0, 1, 0),
        heap(1, 2, 1),
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ];
    let hs = attach(&cso("hs_tri_heap"), &map).expect("slot map");
    let ds = attach(&cso("ds_tri_heap"), &map).expect("slot map");
    let hw = attach(&cso("hs_tri_wr"), &map).expect("slot map");
    let tint = floats(&[1.0, 1.0, 0.0, 1.0]);
    rig.exec_cmds::<Any<'_>>(&[
        shader(HS_H, ShaderStage::Hull, &hs).into(),
        shader(DS_H, ShaderStage::Domain, &ds).into(),
        shader(HS_W, ShaderStage::Hull, &hw).into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 8,
            samplers: false,
        }
        .into(),
        buffer(B, &tint, 0x88).into(),
        Cmd::CreateView {
            id: B_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: B,
                format: DXGI_R32G32B32A32_FLOAT,
                dimension: 11,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
        Ext::CreateUnorderedAccessView {
            id: B_UAV,
            desc: UavDesc {
                resource: B,
                format: 39, // R32_TYPELESS
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: 1, // RAW
            },
        }
        .into(),
    ]);
    use heap_record::{SRV, UAV};
    // table 0 (SRVs, base 0): records 1 and 2 = B; table 1 (UAVs, base 4): record 4 = B
    #[rustfmt::skip]
    let recs = [
        SRV, B_SRV, 0, 0, SRV, B_SRV, 0, 0, SRV, B_SRV, 0, 0, SRV, B_SRV, 0, 0,
        UAV, B_UAV, 0, 0,
    ];
    rig.exec_cmds(&[Ext::HeapWrite {
        heap: HEAP,
        first: 0,
        entries: List::Slice(&recs),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let bases = [0u32, 4];
    let mut fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1); // mode 1: A reads records 1, 2; C writes rw[0]
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: TRI_VB,
        stride: 24,
        offset: 0,
    }];
    let cb = floats(&fac);
    let mut hoisted = 0;
    for round in 0..3 {
        // B's green back to 1.0 (outside the pass)
        rig.exec_cmds(&[Cmd::UpdateSubresource {
            id: B,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&tint),
        }]);
        let before = rig.stats();
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: TVS,
                    ps: TPS,
                    input_layout: TLAYOUT,
                    topology: 35,
                    rasterizer: CULL_NONE,
                    ..state()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            }
            .into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Hull,
                slot: 0,
                bytes: &cb,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Domain,
                slot: 0,
                bytes: &cb,
            }
            .into(),
            Ext::HeapTables {
                stage: ShaderStage::Hull,
                res: HEAP,
                smp: 0,
                bases: List::Slice(&bases),
            }
            .into(),
            Ext::HeapTables {
                stage: ShaderStage::Domain,
                res: HEAP,
                smp: 0,
                bases: List::Slice(&bases),
            }
            .into(),
            // A: reads B's green in its domain shader
            Ext::SetTessShaders { hs: HS_H, ds: DS_H }.into(),
            draw(6).into(),
            // C: its hull shader clears B's green
            Ext::SetTessShaders { hs: HS_W, ds: DS_H }.into(),
            draw(6).into(),
            Cmd::EndPass.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        hoisted += s.tess_hoisted - before.tess_hoisted;
        assert!(
            s.tess_splits > before.tess_splits,
            "round {round}: the writer was hoisted: {s:?}"
        );
        let p = pixels(&mut rig);
        assert_eq!(
            at(&p, 4, 12),
            [255, 255, 0, 255],
            "round {round}\n{}",
            dump(&p)
        );
        assert_eq!(at(&p, 12, 12), [255, 255, 0, 255], "round {round}");
    }
    // A itself hoists once the pass is predicted: the case the review describes is exercised
    assert!(hoisted > 0, "{:?}", rig.stats());
}

/// Hoisted pre-passes share the prologue's compute encoder (design 12.26): a draw unbinds the
/// slots the previous one bound and it does not (here the heap ranges of a heap-reading hull
/// shader before a plain one), and the pixels are those of the plain draw alone.
#[test]
fn hoisted_prepasses_unbind_the_previous_draws_slots() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
    const HS_H: u32 = 670;
    const DS_H: u32 = 671;
    const HEAP: u32 = 672;
    const TINT: u32 = 673;
    const TINT_SRV: u32 = 674;
    let mut rig = rig();
    let map = [
        Entry {
            class: 0,
            space: 1,
            lower: 0,
            count: u32::MAX,
            slot: HEAP_TABLE,
        },
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ];
    let hs = attach(&cso("hs_tri_heap"), &map).expect("slot map");
    let ds = attach(&cso("ds_tri_heap"), &map).expect("slot map");
    let tint = floats(&[0.0, 1.0, 0.0, 1.0]);
    rig.exec_cmds::<Any<'_>>(&[
        shader(HS_H, ShaderStage::Hull, &hs).into(),
        shader(DS_H, ShaderStage::Domain, &ds).into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 8,
            samplers: false,
        }
        .into(),
        buffer(TINT, &tint, 8).into(),
        Cmd::CreateView {
            id: TINT_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: TINT,
                format: DXGI_R32G32B32A32_FLOAT,
                dimension: 11,
                mip: 0,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
    ]);
    use heap_record::SRV;
    let recs: Vec<u32> = (0..3).flat_map(|_| [SRV, TINT_SRV, 0, 0]).collect();
    rig.exec_cmds(&[Ext::HeapWrite {
        heap: HEAP,
        first: 0,
        entries: List::Slice(&recs),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let mut fac = [3.0, 3.0, 3.0, 0.0, 3.0, 0.0, 0.0, 0.0];
    fac[6] = f32::from_bits(1);
    // the plain draw alone: the reference pixels
    pass(&mut rig, HS_TRI, DS_TRI, TRI_VB, 35, &fac, draw(6), false);
    assert_eq!(rig.take_errors(), vec![]);
    let want = pixels(&mut rig);
    let bases = [0u32];
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: TRI_VB,
        stride: 24,
        offset: 0,
    }];
    let cb = floats(&fac);
    let before = rig.stats();
    for round in 0..3 {
        rig.exec_cmds::<Any<'_>>(&[
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState {
                state: PipelineState {
                    vs: TVS,
                    ps: TPS,
                    input_layout: TLAYOUT,
                    topology: 35,
                    rasterizer: CULL_NONE,
                    ..state()
                },
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            }
            .into(),
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Hull,
                slot: 0,
                bytes: &cb,
            }
            .into(),
            Cmd::SetConstantBytes {
                stage: ShaderStage::Domain,
                slot: 0,
                bytes: &cb,
            }
            .into(),
            Ext::HeapTables {
                stage: ShaderStage::Hull,
                res: HEAP,
                smp: 0,
                bases: List::Slice(&bases),
            }
            .into(),
            Ext::HeapTables {
                stage: ShaderStage::Domain,
                res: HEAP,
                smp: 0,
                bases: List::Slice(&bases),
            }
            .into(),
            Ext::SetTessShaders { hs: HS_H, ds: DS_H }.into(),
            draw(6).into(),
            Ext::SetTessShaders {
                hs: HS_TRI,
                ds: DS_TRI,
            }
            .into(),
            draw(6).into(),
            Cmd::EndPass.into(),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        assert_eq!(pixels(&mut rig), want, "round {round}");
    }
    let s = rig.stats();
    assert!(s.tess_hoisted - before.tess_hoisted >= 4, "{s:?}");
    assert!(s.tess_unbinds > before.tess_unbinds, "{s:?}");
}
