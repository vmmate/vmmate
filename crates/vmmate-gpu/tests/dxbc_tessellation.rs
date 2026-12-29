//! DXBC (SM5) tessellation (protocol 1.21; docs/designs/d3d12.md 12.24): fxc bytecode from
//! Wine's d3d11 tests (crates/vmmate-dxbc/tests/tess/README.md) through the executor's
//! tessellation path. Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const XVS: u32 = 700;
const XPS: u32 = 701;
const XLAYOUT: u32 = 702;
const XHS_CCW: u32 = 703;
const XHS_CW: u32 = 704;
const XDS: u32 = 705;
const XVB: u32 = 706;
const CULL_BACK: u32 = 708;
const CULL_NONE: u32 = 709;
const OFF: u64 = 4096;

fn f(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxbc/tests/tess/{name}.dxbc",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

static ELEMENTS_POS3: [InputElement<'static>; 1] = [InputElement {
    semantic: b"POSITION",
    semantic_index: 0,
    format: 6, // R32G32B32_FLOAT
    input_slot: 0,
    aligned_byte_offset: 0,
    per_instance: false,
    instance_step_rate: 0,
}];

fn shader(id: u32, stage: ShaderStage, bytes: &[u8]) -> Cmd<'_> {
    Cmd::CreateShader {
        id,
        stage,
        dxbc: Data::Inline(bytes),
    }
}

fn rig() -> Rig {
    rig_on(None)
}

fn rig_on(seed: Option<&vmmate_gpucmd::manifest::Manifest>) -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    if seed.is_some() {
        rig.exec.set_pipeline_manifest(None, seed);
    }
    rig.heap = vec![0; 1 << 16];
    // Wine's quad: (-1,-1) (-1,1) (1,-1) (1,1), z 0
    #[rustfmt::skip]
    let quad = floats(&[
        -1.0, -1.0, 0.0,
        -1.0,  1.0, 0.0,
         1.0, -1.0, 0.0,
         1.0,  1.0, 0.0,
    ]);
    let (vs, ps) = (f("vs_default"), f("ps_color"));
    let (hccw, hcw, ds) = (f("hs_quad_ccw"), f("hs_quad_cw"), f("ds_quad"));
    rig.exec_cmds(&[
        shader(XVS, ShaderStage::Vertex, &vs),
        shader(XPS, ShaderStage::Pixel, &ps),
        shader(XHS_CCW, ShaderStage::Hull, &hccw),
        shader(XHS_CW, ShaderStage::Hull, &hcw),
        shader(XDS, ShaderStage::Domain, &ds),
        Cmd::CreateInputLayout {
            id: XLAYOUT,
            elements: List::Slice(&ELEMENTS_POS3),
            signature: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: XVB,
            desc: BufferDesc {
                size: quad.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&quad),
        },
        Cmd::CreateRasterizerState {
            id: CULL_BACK,
            desc: RasterizerDesc {
                fill: 3,
                cull: 3,
                depth_clip: true,
                ..Default::default()
            },
        },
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

/// One pass cleared blue: the quad as a 4-point patch with the hull shader `hs`, factors
/// (edges, inside) in the hull stage's b0.
fn pass(rig: &mut Rig, hs: u32, raster: u32, factors: [f32; 8]) {
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: XVB,
        stride: 12,
        offset: 0,
    }];
    let green = floats(&[0.0, 1.0, 0.0, 1.0]);
    let tf = floats(&factors);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: XVS,
                ps: XPS,
                input_layout: XLAYOUT,
                topology: 36, // 4_CONTROL_POINT_PATCHLIST
                rasterizer: raster,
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
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &green,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Hull,
            slot: 0,
            bytes: &tf,
        },
    ]);
    rig.exec_cmds(&[Ext::SetTessShaders { hs, ds: XDS }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 4,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
}

const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

/// Wine's test_quad_tessellation: an integer quad patch (no control-point phase, six fork
/// phases writing the factors from b0) covers the target; edge factor 0 culls it. Under
/// back-face culling exactly one of the cw / ccw hull shaders draws (D3D winding kept).
#[test]
fn dxbc_quad_patch_tessellates() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let ones = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0];
    pass(&mut rig, XHS_CCW, CULL_NONE, ones);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    for (x, y) in [(0, 0), (15, 0), (0, 15), (15, 15), (8, 8)] {
        assert_eq!(p[(y * SIZE + x) as usize], GREEN, "pixel ({x}, {y})");
    }
    let s = rig.stats();
    assert!(s.tess_draws >= 1 && s.tess_dropped == 0, "{s:?}");
    // factors 4 / 3: still the whole quad
    pass(
        &mut rig,
        XHS_CCW,
        CULL_NONE,
        [4.0, 4.0, 4.0, 4.0, 3.0, 3.0, 0.0, 0.0],
    );
    let p = pixels(&mut rig);
    assert!(p.iter().all(|c| *c == GREEN), "tessellated quad has holes");
    // an edge factor of 0 culls the patch
    pass(
        &mut rig,
        XHS_CCW,
        CULL_NONE,
        [0.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0],
    );
    let p = pixels(&mut rig);
    assert!(p.iter().all(|c| *c == BLUE), "culled patch drew");
    // winding: cw and ccw hull shaders under back-face culling
    pass(&mut rig, XHS_CW, CULL_BACK, ones);
    let cw = pixels(&mut rig)[8 * 16 + 8];
    pass(&mut rig, XHS_CCW, CULL_BACK, ones);
    let ccw = pixels(&mut rig)[8 * 16 + 8];
    assert_ne!(cw, ccw, "one winding is culled");
    assert_eq!(rig.take_errors(), vec![]);
}

/// A tessellated pipeline goes through the manifest (version 2): recorded by one run, built
/// on a worker in the next from the app's own shaders, and taken by its first draw.
#[test]
fn a_tessellated_pipeline_prewarms_from_its_manifest() {
    vmmate_gpulock::gpu_test_guard!();
    let dir = std::env::temp_dir().join(format!("vmmate-tess-manifest-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ones = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0];

    let mut a = rig();
    a.exec.set_pipeline_manifest(Some(&dir), None);
    pass(&mut a, XHS_CCW, CULL_NONE, ones);
    assert_eq!(a.take_errors(), vec![]);
    a.exec.flush_pipeline_manifest();
    let mut seed = vmmate_gpucmd::manifest::Manifest::default();
    for e in std::fs::read_dir(&dir).unwrap().flatten() {
        let bytes = std::fs::read(e.path()).unwrap();
        seed.merge(&vmmate_gpucmd::manifest::Manifest::parse(&bytes).unwrap());
    }
    assert!(
        seed.pipelines
            .iter()
            .any(|p| p.hs.is_some() && p.ds.is_some()),
        "{seed:?}"
    );

    let mut b = rig_on(Some(&seed));
    let t = std::time::Instant::now();
    while b.stats().prewarm_built < seed.pipelines.len() as u64
        && t.elapsed() < std::time::Duration::from_secs(30)
    {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    pass(&mut b, XHS_CCW, CULL_NONE, ones);
    assert_eq!(b.take_errors(), vec![]);
    let p = pixels(&mut b);
    assert!(
        p.iter().all(|c| *c == GREEN),
        "the prewarmed pipeline draws the whole quad"
    );
    let s = b.stats();
    assert!(s.prewarm_ready >= 1 && s.pipelines_built == 0, "{s:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// With the xlate pool on, the hull and domain shaders' pipeline from the manifest is built
/// before its first draw (the job waits for all four translations on its worker).
#[test]
fn a_tessellated_pipeline_prewarms_with_the_xlate_pool() {
    vmmate_gpulock::gpu_test_guard!();
    let ones = [1.0, 1.0, 1.0, 1.0, 1.0, 1.0, 0.0, 0.0];
    prewarms_at_first_draw_with_the_pool("tess", &rig, &|r| pass(r, XHS_CCW, CULL_NONE, ones));
}

const CVS: u32 = 720;
const CHS: u32 = 721;
const CDS: u32 = 722;
const CLAYOUT: u32 = 723;
const CVB: u32 = 724;

static ELEMENTS_CLIP: [InputElement<'static>; 3] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: 2, // R32G32B32A32_FLOAT
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"CLIP_DISTANCE",
        semantic_index: 0,
        format: 41, // R32_FLOAT
        input_slot: 0,
        aligned_byte_offset: 16,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"CLIP_DISTANCE",
        semantic_index: 1,
        format: 41,
        input_slot: 0,
        aligned_byte_offset: 20,
        per_instance: false,
        instance_step_rate: 0,
    },
];

/// Wine's test_clip_distance pipeline: a hull shader with a control-point phase passes
/// each point's user clip value on (as SV_ClipDistance of the output points), the domain
/// shader interpolates it: +1 on the left edge, -1 on the right clips the right half.
#[test]
fn dxbc_control_point_phase_feeds_clip_distances() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    #[rustfmt::skip]
    let verts = floats(&[
        -1.0, -1.0, 0.0, 1.0,   1.0, 0.0,
        -1.0,  1.0, 0.0, 1.0,   1.0, 0.0,
         1.0, -1.0, 0.0, 1.0,  -1.0, 0.0,
         1.0,  1.0, 0.0, 1.0,  -1.0, 0.0,
    ]);
    let (vs, hs, ds) = (f("clip_vs"), f("clip_hs"), f("clip_ds"));
    rig.exec_cmds(&[
        shader(CVS, ShaderStage::Vertex, &vs),
        shader(CHS, ShaderStage::Hull, &hs),
        shader(CDS, ShaderStage::Domain, &ds),
        Cmd::CreateInputLayout {
            id: CLAYOUT,
            elements: List::Slice(&ELEMENTS_CLIP),
            signature: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: CVB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: CVB,
        stride: 24,
        offset: 0,
    }];
    let green = floats(&[0.0, 1.0, 0.0, 1.0]);
    // use_constant = 0, clip_distance0 / 1 = 0, tessellation_factor = 2
    let cb = floats(&[0.0, 0.0, 0.0, 2.0]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: CVS,
                ps: XPS,
                input_layout: CLAYOUT,
                topology: 36,
                rasterizer: CULL_NONE,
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
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &green,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &cb,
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
    rig.exec_cmds(&[Ext::SetTessShaders { hs: CHS, ds: CDS }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 4,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig);
    let row: Vec<char> = (0..SIZE)
        .map(|x| match p[(8 * SIZE + x) as usize] {
            GREEN => 'g',
            BLUE => '.',
            _ => 'x',
        })
        .collect();
    let row: String = row.into_iter().collect();
    assert_eq!(&row[..6], "gggggg", "left half drawn: {row}");
    assert_eq!(&row[10..], "......", "right half clipped: {row}");
    assert!(rig.stats().tess_draws >= 1);
}

#[test]
fn dxbc_tessellation_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "dxbc_quad_patch_tessellates",
        "dxbc_control_point_phase_feeds_clip_distances",
    ]);
}
