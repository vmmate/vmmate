//! D3D12 mesh shaders on Metal mesh pipelines (`Ext::DispatchMesh`, docs/designs/d3d12-mesh.md):
//! the DirectX-Graphics-Samples MeshletRender mesh + pixel shaders (DXC builds in
//! crates/vmmate-dxil/tests/corpus/mesh) draw one meshlet of one triangle into the canned
//! 16x16 target, directly and through an indirect grid; vertex draws with a mesh shader in the
//! state and grids past Metal's ceiling (direct, and indirect through the clamp kernel) are
//! dropped and counted; the D24 constant depth bias moves mesh depth by DepthBias units; the
//! MeshletCull amplification + mesh + pixel shaders cull one of two meshlets. Exact bytes
//! through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const MS: u32 = 600;
const MPS: u32 = 601;
const VERTS: u32 = 602;
const MESHLETS: u32 = 603;
const UNIQUE: u32 = 604;
const PRIMS: u32 = 605;
const ARGS: u32 = 606;
/// SRVs of VERTS..PRIMS (t0..t3).
const SRV0: u32 = 610;
const DEPTH: u32 = 640;
const DSV: u32 = 641;
const GREATER: u32 = 642;
/// Rasterizer states with no cull and DepthBias 0, then 1000.
const NO_BIAS: u32 = 643;
const BIAS: u32 = 644;
/// Over-limit and legal indirect grids (offsets 0, 12, 24).
const BIG_ARGS: u32 = 645;
const OFF: u64 = 4096;
const R32_TYPELESS: u32 = 39;

fn sample(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/corpus/mesh/Samples__Desktop__D3D12MeshShaders__src__{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn buffer(id: u32, bytes: &[u8], misc_flags: u32) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: bytes.len() as u32,
            bind_flags: 0x8, // SHADER_RESOURCE
            misc_flags,
            ..Default::default()
        },
        init: Data::Inline(bytes),
    }
}

/// A raw SRV over the 32-bit words of `resource` (the shaders read every buffer by word).
fn raw_srv(id: u32, resource: u32, count: u32) -> Cmd<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            format: R32_TYPELESS,
            dimension: 11, // BUFFEREX
            mip: 0,
            mip_levels: count,
            ..Default::default()
        },
    }
}

/// MeshletRender's `Constants`: World, WorldView, WorldViewProj (identity), DrawMeshlets 0.
fn constants() -> Vec<u8> {
    let mut m = Vec::new();
    for _ in 0..3 {
        m.extend_from_slice(&floats(&[
            1.0, 0.0, 0.0, 0.0, //
            0.0, 1.0, 0.0, 0.0, //
            0.0, 0.0, 1.0, 0.0, //
            0.0, 0.0, 0.0, 1.0,
        ]));
    }
    m.resize(208, 0);
    m
}

fn rig() -> Rig {
    rig_at(0.5)
}

/// The canned scene plus the mesh shader, its pixel shader and one meshlet: a clockwise
/// (front-facing) triangle at depth `z` over the target's lower-left half, normals towards
/// the viewer.
fn rig_at(z: f32) -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let (ms, ps) = (
        sample("MeshletRender__MeshletMS.hlsl.main.ms_6_5"),
        sample("MeshletRender__MeshletPS.hlsl.main.ps_6_0"),
    );
    #[rustfmt::skip]
    let verts = floats(&[
        -1.0, -1.0, z,  0.0, 0.0, -1.0,
        -1.0,  1.0, z,  0.0, 0.0, -1.0,
         1.0, -1.0, z,  0.0, 0.0, -1.0,
    ]);
    // VertCount, VertOffset, PrimCount, PrimOffset
    let meshlets = words(&[3, 0, 1, 0]);
    let unique = words(&[0, 1, 2]);
    let prims = words(&[1 << 10 | 2 << 20]);
    let args = words(&[1, 1, 1]);
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: MS,
            stage: ShaderStage::Mesh,
            dxbc: Data::Inline(&ms),
        },
        Cmd::CreateShader {
            id: MPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        buffer(VERTS, &verts, 0),
        buffer(MESHLETS, &meshlets, 0),
        buffer(UNIQUE, &unique, 0),
        buffer(PRIMS, &prims, 0),
        buffer(ARGS, &args, 0x10), // DRAWINDIRECT_ARGS
        raw_srv(SRV0, VERTS, 18),
        raw_srv(SRV0 + 1, MESHLETS, 4),
        raw_srv(SRV0 + 2, UNIQUE, 3),
        raw_srv(SRV0 + 3, PRIMS, 1),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// One pass on the canned target (cleared to transparent black) with the mesh state bound,
/// then `cmds`.
fn pass(rig: &mut Rig, cmds: &[Cmd<'_>], ext: &[Ext<'_>]) {
    pass_with(rig, DepthAttachment::default(), (0, 0), cmds, ext);
}

/// [`pass`] with a depth attachment and the state's (rasterizer, depth/stencil) states.
fn pass_with(
    rig: &mut Rig,
    depth: DepthAttachment,
    (rasterizer, depth_stencil): (u32, u32),
    cmds: &[Cmd<'_>],
    ext: &[Ext<'_>],
) {
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0; 4],
    }];
    let (cb0, cb1) = (constants(), words(&[4, 0, 0, 0]));
    let srvs = [SRV0, SRV0 + 1, SRV0 + 2, SRV0 + 3];
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth,
        },
        Cmd::SetState {
            state: PipelineState {
                vs: MS,
                ps: MPS,
                input_layout: 0,
                topology: 0,
                rasterizer,
                depth_stencil,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &cb0,
        },
        // MeshInfo: IndexBytes 4, MeshletOffset 0
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 1,
            bytes: &cb1,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cb0,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Vertex,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
    ]);
    rig.exec_cmds(cmds);
    rig.exec_cmds(ext);
    rig.exec_cmds(&[Cmd::EndPass]);
}

/// RGBA8 pixels of the canned target.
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

/// The lower-left half is shaded (the pixel shader writes alpha 1), the upper-right corner
/// keeps the clear.
fn check_meshlet(p: &[[u8; 4]]) {
    let inside = at(p, 2, SIZE - 3);
    assert_eq!(inside[3], 255, "lower-left pixel not drawn: {inside:?}");
    assert_ne!(
        &inside[..3],
        &[0, 0, 0],
        "lower-left pixel not shaded: {inside:?}"
    );
    assert_eq!(at(p, SIZE - 2, 1), [0; 4], "upper-right pixel drawn");
}

fn mesh(x: u32, y: u32, z: u32) -> Ext<'static> {
    Ext::DispatchMesh {
        amplification: 0,
        x,
        y,
        z,
        buffer: 0,
        offset: 0,
    }
}

#[test]
fn dgs_meshlet_render_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let before = rig.stats();
    pass(&mut rig, &[], &[mesh(1, 1, 1)]);
    assert_eq!(rig.take_errors(), vec![]);
    check_meshlet(&pixels(&mut rig));
    let s = rig.stats();
    assert_eq!(s.mesh_draws - before.mesh_draws, 1);
    assert_eq!((s.mesh_dropped, s.mesh_misuse), (0, 0));
}

#[test]
fn dgs_meshlet_render_draws_indirect() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let indirect = Ext::DispatchMesh {
        amplification: 0,
        x: 0,
        y: 0,
        z: 0,
        buffer: ARGS,
        offset: 0,
    };
    pass(&mut rig, &[], &[indirect]);
    assert_eq!(rig.take_errors(), vec![]);
    check_meshlet(&pixels(&mut rig));
    assert_eq!(rig.stats().mesh_draws, 1);
}

/// A vertex draw with the mesh shader as the state's vertex shader draws nothing (D2), and
/// a direct grid past Metal's 2^21 thread groups is dropped (D6): both counted, no error.
#[test]
fn misused_and_oversized_mesh_draws_are_dropped() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, &[draw], &[mesh(65535, 64, 1)]);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    assert_eq!(at(&p, 2, SIZE - 3), [0; 4]);
    let s = rig.stats();
    assert_eq!((s.mesh_misuse, s.mesh_dropped, s.mesh_draws), (1, 1, 0));
}

fn indirect(offset: u32) -> Ext<'static> {
    Ext::DispatchMesh {
        amplification: 0,
        x: 0,
        y: 0,
        z: 0,
        buffer: BIG_ARGS,
        offset,
    }
}

/// Indirect grids past D3D's 65535 groups per dimension, or legal in D3D (2^22 groups) but
/// past Metal's 2^21, become empty in the clamp kernel and are counted; a legal one after
/// them in the same pass still draws.
#[test]
fn indirect_grids_past_the_limits_are_dropped() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let args = words(&[65536, 1, 1, 2048, 1024, 2, 1, 1, 1]);
    rig.exec_cmds(&[buffer(BIG_ARGS, &args, 0x10)]);
    assert_eq!(rig.take_errors(), vec![]);
    pass(&mut rig, &[], &[indirect(0), indirect(12)]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(at(&pixels(&mut rig), 2, SIZE - 3), [0; 4]);
    let s = rig.stats();
    assert_eq!((s.mesh_indirect, s.mesh_indirect_dropped), (2, 2), "{s:?}");
    pass(&mut rig, &[], &[indirect(12), indirect(24)]);
    assert_eq!(rig.take_errors(), vec![]);
    check_meshlet(&pixels(&mut rig));
    let s = rig.stats();
    assert_eq!((s.mesh_indirect, s.mesh_indirect_dropped), (4, 3), "{s:?}");
    assert_eq!((s.mesh_draws, s.mesh_dropped), (4, 0));
}

/// The rig at depth 0.3 plus a D24S8 target, a GREATER depth test and rasterizer states
/// with DepthBias 0 and 1000.
fn bias_rig() -> Rig {
    let mut rig = rig_at(0.3);
    let raster = |depth_bias| RasterizerDesc {
        fill: 3, // SOLID
        cull: 1, // NONE
        depth_bias,
        depth_clip: true,
        ..Default::default()
    };
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: DEPTH,
            desc: Texture2DDesc {
                bind_flags: 0x40,           // DEPTH_STENCIL
                ..tex_desc(44, SIZE, SIZE)  // R24G8_TYPELESS
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DEPTH,
                format: 45, // D24_UNORM_S8_UINT
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateDepthStencilState {
            id: GREATER,
            desc: DepthStencilDesc {
                depth_enable: true,
                depth_write: true,
                depth_func: 5, // GREATER
                ..Default::default()
            },
        },
        Cmd::CreateRasterizerState {
            id: NO_BIAS,
            desc: raster(0),
        },
        Cmd::CreateRasterizerState {
            id: BIAS,
            desc: raster(1000),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// Whether the meshlet at depth 0.3 passes a GREATER test against depth cleared to
/// `clear` with rasterizer state `rs`.
fn biased_draw_passes(rig: &mut Rig, rs: u32, clear: f32) -> bool {
    let depth = DepthAttachment {
        dsv: DSV,
        depth_load: 1,
        clear_depth: clear,
        stencil_load: 1,
        clear_stencil: 0,
    };
    pass_with(rig, depth, (rs, GREATER), &[], &[mesh(1, 1, 1)]);
    assert_eq!(rig.take_errors(), vec![]);
    at(&pixels(rig), 2, SIZE - 3)[3] == 255
}

/// D3D's constant depth bias on a D24 target moves depth by DepthBias / (2^24 - 1): 1000
/// units are 5.96e-5. Metal's own bias on the float depth it stores D24 in would scale by
/// the primitive's exponent (2^-25 per unit at 0.3: 2.98e-5), and both together 8.9e-5, so
/// clears at 0.3 + 4.5e-5 and 0.3 + 7.5e-5 tell the three apart.
#[test]
fn d24_depth_bias_offsets_mesh_depth() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = bias_rig();
    assert!(!biased_draw_passes(&mut rig, NO_BIAS, 0.3 + 4.5e-5));
    assert!(biased_draw_passes(&mut rig, BIAS, 0.3 + 4.5e-5));
    assert!(!biased_draw_passes(&mut rig, BIAS, 0.3 + 7.5e-5));
    assert_eq!(rig.stats().mesh_draws, 3);
}

const AS: u32 = 650;
const CMS: u32 = 651;
const CPS: u32 = 652;
const CVERTS: u32 = 653;
const CMESHLETS: u32 = 654;
const CUNIQUE: u32 = 655;
const CPRIMS: u32 = 656;
const CULL: u32 = 657;
/// SRVs of CVERTS..CULL (t0..t4).
const CSRV0: u32 = 660;

/// MeshletCull's shaders and two meshlets of one triangle each: meshlet 0 over the target's
/// lower-left half (bounding sphere at its centre), meshlet 1 over the upper-right half with
/// its bounding sphere far right, outside frustum plane 0. Both normal cones are degenerate
/// (never cone-culled).
fn cull_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let (amp, ms, ps) = (
        sample("MeshletCull__MeshletAS.hlsl.main.as_6_5"),
        sample("MeshletCull__MeshletMS.hlsl.main.ms_6_5"),
        sample("MeshletCull__MeshletPS.hlsl.main.ps_6_0"),
    );
    #[rustfmt::skip]
    let verts = floats(&[
        -1.0, -1.0, 0.5,  0.0, 0.0, -1.0,
        -1.0,  1.0, 0.5,  0.0, 0.0, -1.0,
         1.0, -1.0, 0.5,  0.0, 0.0, -1.0,
        -1.0,  1.0, 0.5,  0.0, 0.0, -1.0,
         1.0,  1.0, 0.5,  0.0, 0.0, -1.0,
         1.0, -1.0, 0.5,  0.0, 0.0, -1.0,
    ]);
    // VertCount, VertOffset, PrimCount, PrimOffset
    let meshlets = words(&[3, 0, 1, 0, 3, 3, 1, 1]);
    let unique = words(&[0, 1, 2, 3, 4, 5]);
    let prims = words(&[1 << 10 | 2 << 20, 1 << 10 | 2 << 20]);
    // CullData: BoundingSphere (xyz, radius), NormalCone (0xff in w: degenerate), ApexOffset
    let mut cull = floats(&[-0.5, -0.5, 0.5, 1.0]);
    cull.extend(words(&[0xff00_0000, 0]));
    cull.extend(floats(&[100.0, 0.0, 0.5, 1.0]));
    cull.extend(words(&[0xff00_0000, 0]));
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: AS,
            stage: ShaderStage::Amplification,
            dxbc: Data::Inline(&amp),
        },
        Cmd::CreateShader {
            id: CMS,
            stage: ShaderStage::Mesh,
            dxbc: Data::Inline(&ms),
        },
        Cmd::CreateShader {
            id: CPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        buffer(CVERTS, &verts, 0),
        buffer(CMESHLETS, &meshlets, 0),
        buffer(CUNIQUE, &unique, 0),
        buffer(CPRIMS, &prims, 0),
        buffer(CULL, &cull, 0),
        raw_srv(CSRV0, CVERTS, 36),
        raw_srv(CSRV0 + 1, CMESHLETS, 8),
        raw_srv(CSRV0 + 2, CUNIQUE, 6),
        raw_srv(CSRV0 + 3, CPRIMS, 2),
        raw_srv(CSRV0 + 4, CULL, 12),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn identity() -> Vec<u8> {
    floats(&[
        1.0, 0.0, 0.0, 0.0, //
        0.0, 1.0, 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        0.0, 0.0, 0.0, 1.0,
    ])
}

/// One pass drawing MeshletCull's two meshlets through the amplification shader (one
/// amplification group: both meshlets in its 32 threads), culling on or off (Instance.Flags
/// CULL_FLAG). Constants: identity View/ViewProj, frustum plane 0 x <= 2, the others always
/// passing, no highlighted or selected meshlet, DrawMeshlets 0 (uniform colour).
fn cull_pass(rig: &mut Rig, cull: bool) {
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0; 4],
    }];
    let mut constants = [identity(), identity()].concat();
    constants.extend(floats(&[-1.0, 0.0, 0.0, 2.0]));
    for _ in 1..6 {
        constants.extend(floats(&[0.0, 0.0, 0.0, 1.0]));
    }
    // ViewPosition, HighlightedIndex; CullViewPosition, SelectedIndex; DrawMeshlets
    constants.extend(floats(&[0.0, 0.0, -1.0]));
    constants.extend(words(&[u32::MAX]));
    constants.extend(floats(&[0.0, 0.0, -1.0]));
    constants.extend(words(&[u32::MAX, 0]));
    constants.resize(272, 0);
    // IndexSize, MeshletCount, LastMeshletVertCount, LastMeshletPrimCount
    let mesh_info = words(&[4, 2, 3, 1]);
    let mut instance = [identity(), identity()].concat();
    instance.extend(floats(&[1.0]));
    instance.extend(words(&[u32::from(cull)]));
    instance.resize(144, 0);
    let srvs = [CSRV0, CSRV0 + 1, CSRV0 + 2, CSRV0 + 3, CSRV0 + 4];
    let mut cmds = vec![
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: CMS,
                ps: CPS,
                input_layout: 0,
                topology: 0,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
    ];
    // the amplification shader binds from the geometry stage's table (mesh12)
    for stage in [
        ShaderStage::Vertex,
        ShaderStage::Geometry,
        ShaderStage::Pixel,
    ] {
        for (slot, bytes) in [(0, &constants), (1, &mesh_info), (2, &instance)] {
            cmds.push(Cmd::SetConstantBytes { stage, slot, bytes });
        }
    }
    for stage in [ShaderStage::Vertex, ShaderStage::Geometry] {
        cmds.push(Cmd::SetShaderResources {
            stage,
            start_slot: 0,
            views: List::Slice(&srvs),
        });
    }
    rig.exec_cmds(&cmds);
    rig.exec_cmds(&[Ext::DispatchMesh {
        amplification: AS,
        x: 1,
        y: 1,
        z: 1,
        buffer: 0,
        offset: 0,
    }]);
    rig.exec_cmds(&[Cmd::EndPass]);
    assert_eq!(rig.take_errors(), vec![]);
}

/// DirectX-Graphics-Samples MeshletCull: the amplification shader (object function,
/// payload, object-stage bindings) frustum-culls meshlet 1 and dispatches one mesh group for
/// meshlet 0; with culling off both are drawn.
#[test]
fn dgs_meshlet_cull_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = cull_rig();
    cull_pass(&mut rig, true);
    check_meshlet(&pixels(&mut rig));
    cull_pass(&mut rig, false);
    let p = pixels(&mut rig);
    for (x, y) in [(2, SIZE - 3), (SIZE - 2, 1)] {
        let px = at(&p, x, y);
        assert_eq!(px[3], 255, "({x}, {y}) not drawn: {px:?}");
    }
    let s = rig.stats();
    assert_eq!((s.mesh_draws, s.mesh_dropped, s.mesh_misuse), (2, 0, 0));
}

#[test]
fn mesh_draws_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "dgs_meshlet_render_draws",
        "dgs_meshlet_render_draws_indirect",
        "dgs_meshlet_cull_draws",
        "indirect_grids_past_the_limits_are_dropped",
        "d24_depth_bias_offsets_mesh_depth",
    ]);
}
