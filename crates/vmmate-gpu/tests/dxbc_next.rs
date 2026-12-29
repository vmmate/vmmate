//! The executor halves of `VMMATE_DXBC_NEXT=1` (docs/designs/dxbc-refusals.md §3): D3D11
//! append / consume counters in per-view GPU words (initial counts at bind,
//! CopyStructureCount on the GPU) and isoline draws (scan + domain kernels, an indexed
//! line strip). The switch is read once per process, so these tests live in their own
//! binary, which turns it on before any executor exists.
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const OFF: u64 = 1 << 15;
const SENTINEL: u32 = 0xdead_beef;
const BIND_UAV: u32 = 0x80;
/// D3D11_BUFFER_UAV_FLAG_APPEND.
const APPEND: u32 = 2;

fn next() {
    static ON: std::sync::Once = std::sync::Once::new();
    // SAFETY: before any executor of this binary exists (every test calls it right after
    // taking the GPU test lock; Once blocks the others until it returns).
    ON.call_once(|| unsafe { std::env::set_var("VMMATE_DXBC_NEXT", "1") });
}

fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn to_words(b: &[u8]) -> Vec<u32> {
    b.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

/// Readback + Fence of `len` bytes of `resource`'s `sub`.
fn readback(rig: &mut Rig, resource: u32, sub: u32, len: u64) -> Vec<u8> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: sub,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![], "readback of {resource}");
    rig.heap[range].to_vec()
}

fn buffer(id: u32, init: &[u8], bind_flags: u32, stride: u32) -> Any<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: init.len() as u32,
            bind_flags,
            structure_stride: stride,
            ..Default::default()
        },
        init: Data::Inline(init),
    }
    .into()
}

fn append_uav(id: u32, resource: u32, count: u32) -> Any<'static> {
    Ext::CreateUnorderedAccessView {
        id,
        desc: UavDesc {
            resource,
            format: 0,
            dimension: 1,
            mip: 0,
            first: 0,
            count,
            flags: APPEND,
        },
    }
    .into()
}

fn bind<'a>(views: &'a [u32], counts: &'a [u32]) -> Any<'a> {
    Ext::SetUnorderedAccessViews {
        stage: ShaderStage::Compute,
        start_slot: 0,
        views: List::Slice(views),
        counts: List::Slice(counts),
    }
    .into()
}

fn structure_count(dst: u32, offset: u32, view: u32) -> Any<'static> {
    Ext::CopyStructureCount { dst, offset, view }.into()
}

/// 64 threads consume one element of u0 each and append it + 1 to u1 (shaders::cs): the
/// counters start at the bind's initial counts, advance on the GPU, and CopyStructureCount
/// reads them after the dispatch; a later bind with -1 keeps them, an explicit count
/// replaces them.
#[test]
fn counters_live_on_the_gpu() {
    vmmate_gpulock::gpu_test_guard!();
    next();
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 16];
    let src: Vec<u32> = (0..48).collect();
    let (s, d, counts) = (words(&src), words(&[SENTINEL; 64]), words(&[SENTINEL; 6]));
    let cs = shaders::cs::append_consume();
    rig.exec_cmds(&[
        buffer(1, &s, BIND_UAV, 4),
        buffer(2, &d, BIND_UAV, 4),
        buffer(3, &counts, 0, 0),
        append_uav(10, 1, 48),
        append_uav(11, 2, 64),
        Cmd::CreateShader {
            id: 20,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }
        .into(),
        Ext::SetComputeShader { shader: 20 }.into(),
        bind(&[10, 11], &[48, 0]),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
        structure_count(3, 0, 10),
        structure_count(3, 4, 11),
        bind(&[10, 11], &[u32::MAX, 5]),
        structure_count(3, 8, 10),
        structure_count(3, 12, 11),
        // the next dispatch starts from 5: 16 more appends land at 5..
        bind(&[10, 11], &[16, u32::MAX]),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
        structure_count(3, 16, 10),
        structure_count(3, 20, 11),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_words(&readback(&mut rig, 3, 0, 24)),
        [
            48u32.wrapping_sub(64),
            64,
            48u32.wrapping_sub(64),
            5,
            16u32.wrapping_sub(64),
            69,
        ]
    );
    // the second dispatch's consumes read elements 15..0, then past zero (0): it appended
    // 16..1 and ones at 5..64 (which 5 of its 64 fell past the end is unordered); 0..5 keep
    // the first dispatch's values
    let got = to_words(&readback(&mut rig, 2, 0, 256));
    assert!(got[..5].iter().all(|w| (1..=48).contains(w)), "{got:?}");
    assert!(got[5..].iter().all(|w| (1..=16).contains(w)), "{got:?}");
    assert!(got[5..].iter().filter(|w| **w > 1).count() <= 15, "{got:?}");
}

const IVS: u32 = 800;
const IHS: u32 = 801;
/// The hull shader with maximum factor 2 (a 2 x 4 domain grid per patch).
const IHS2: u32 = 807;
const IDS: u32 = 802;
const IPS: u32 = 803;
const ILAYOUT: u32 = 804;
const IVB: u32 = 805;
const RS: u32 = 806;
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

static ELEMENTS_POS3: [InputElement<'static>; 1] = [InputElement {
    semantic: b"POSITION",
    semantic_index: 0,
    format: 6, // R32G32B32_FLOAT
    input_slot: 0,
    aligned_byte_offset: 0,
    per_instance: false,
    instance_step_rate: 0,
}];

fn ps_color() -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxbc/tests/tess/ps_color.dxbc",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn iso_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    // control point 0 at (-0.5, -0.4375): the domain shader adds (u, v), so line k (v = k /
    // density) lies at the centre of a pixel row and spans x -0.5..0.5 (pixels 4..12)
    #[rustfmt::skip]
    let patch = floats(&[
        -0.5, -0.4375, 0.0,
        0.0, 0.0, 0.0,
        0.0, 0.0, 0.0,
        0.0, 0.0, 0.0,
    ]);
    use shaders::iso;
    // D3D11_SB_TESSELLATOR_DOMAIN_ISOLINE 1, OUTPUT_LINE 2, PARTITIONING_INTEGER 1
    let (vs, hs, ds, ps) = (iso::vs(), iso::hs(1, 2, 1, 64.0), iso::ds(1), ps_color());
    let hs2 = iso::hs(1, 2, 1, 2.0);
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: IVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateShader {
            id: IHS,
            stage: ShaderStage::Hull,
            dxbc: Data::Inline(&hs),
        },
        Cmd::CreateShader {
            id: IHS2,
            stage: ShaderStage::Hull,
            dxbc: Data::Inline(&hs2),
        },
        Cmd::CreateShader {
            id: IDS,
            stage: ShaderStage::Domain,
            dxbc: Data::Inline(&ds),
        },
        Cmd::CreateShader {
            id: IPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateInputLayout {
            id: ILAYOUT,
            elements: List::Slice(&ELEMENTS_POS3),
            signature: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: IVB,
            desc: BufferDesc {
                size: patch.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&patch),
        },
        Cmd::CreateRasterizerState {
            id: RS,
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

/// One pass cleared blue drawing the patch `patches` times (instances) with (detail,
/// density) in the hull stage's b0.
fn iso_pass(rig: &mut Rig, factors: [f32; 2], instances: u32) -> Vec<[u8; 4]> {
    iso_pass_with(rig, IHS, factors, instances);
    assert_eq!(rig.take_errors(), vec![]);
    rt_pixels(rig)
}

fn rt_pixels(rig: &mut Rig) -> Vec<[u8; 4]> {
    let len = u64::from(SIZE * SIZE * 4);
    readback(rig, RT, 0, len)
        .chunks(4)
        .map(|c| c.try_into().unwrap())
        .collect()
}

/// [`iso_pass`] with hull shader `hs`, errors left to the caller.
fn iso_pass_with(rig: &mut Rig, hs: u32, factors: [f32; 2], instances: u32) {
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: IVB,
        stride: 12,
        offset: 0,
    }];
    let green = floats(&[0.0, 1.0, 0.0, 1.0]);
    let tf = floats(&[factors[0], factors[1], 0.0, 0.0]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: IVS,
                ps: IPS,
                input_layout: ILAYOUT,
                topology: 36, // 4_CONTROL_POINT_PATCHLIST
                rasterizer: RS,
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
    rig.exec_cmds(&[Ext::SetTessShaders { hs, ds: IDS }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 4,
            instance_count: instances,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
}

fn row(p: &[[u8; 4]], y: u32) -> String {
    (0..SIZE)
        .map(|x| match p[(y * SIZE + x) as usize] {
            GREEN => 'g',
            BLUE => '.',
            _ => '?',
        })
        .collect()
}

/// An isoline patch with density 4 draws 4 lines (v = 0, 1/4, 2/4, 3/4: pixel rows 11, 9,
/// 7, 5) from x -0.5 to the detail's last point at u = 1 (x 0.5); density 0 culls it.
#[test]
fn dxbc_isolines_draw_line_strips() {
    vmmate_gpulock::gpu_test_guard!();
    next();
    let mut rig = iso_rig();
    let p = iso_pass(&mut rig, [3.0, 4.0], 1);
    let rows: Vec<String> = (0..SIZE).map(|y| row(&p, y)).collect();
    for y in [11, 9, 7, 5] {
        assert_eq!(&rows[y][4..12], "gggggggg", "line at row {y}: {rows:#?}");
        assert_eq!(
            &rows[y][..3],
            "...",
            "line at row {y} starts at x 4: {rows:#?}"
        );
        assert_eq!(
            &rows[y][13..],
            "...",
            "line at row {y} ends at x 12: {rows:#?}"
        );
    }
    for y in [0, 1, 2, 3, 4, 6, 8, 10, 12, 13, 14, 15] {
        assert!(!rows[y].contains('g'), "row {y} empty: {rows:#?}");
    }
    let s = rig.stats();
    assert!(s.tess_isolines >= 1 && s.tess_dropped == 0, "{s:?}");
    // density 0: culled
    let p = iso_pass(&mut rig, [3.0, 0.0], 1);
    assert!(p.iter().all(|c| *c == BLUE), "culled patch drew");
    // two instances of the same patch draw the same lines
    let p = iso_pass(&mut rig, [1.0, 2.0], 2);
    assert_eq!(&row(&p, 11)[4..12], "gggggggg");
    assert_eq!(&row(&p, 7)[4..12], "gggggggg");
    assert!(!row(&p, 9).contains('g'));
    assert_eq!(rig.take_errors(), vec![]);
}

/// Many patches: 350 000 instances of the patch (the domain kernel's grid is 350 000 tall)
/// all draw their line; 4 million patches pass the scratch cap (MAX_SCRATCH: the domain
/// grid never gets that tall) and the draw is refused, not run, and the executor keeps
/// drawing.
#[test]
fn dxbc_isolines_many_patches() {
    vmmate_gpulock::gpu_test_guard!();
    next();
    let mut rig = iso_rig();
    iso_pass_with(&mut rig, IHS2, [1.0, 1.0], 350_000);
    assert_eq!(rig.take_errors(), vec![]);
    let p = rt_pixels(&mut rig);
    assert_eq!(&row(&p, 11)[4..12], "gggggggg");
    assert!(!row(&p, 9).contains('g'));
    let s = rig.stats();
    assert!(s.tess_isolines >= 1 && s.tess_dropped == 0, "{s:?}");
    iso_pass_with(&mut rig, IHS2, [1.0, 1.0], 4 << 20);
    assert_eq!(
        rig.take_errors(),
        vec![vmmate_gpu::ExecError::BadValue {
            op: op::DRAW,
            what: "tessellated draw size",
        }]
    );
    assert_eq!(rig.stats().tess_isolines, s.tess_isolines);
    let p = iso_pass(&mut rig, [1.0, 2.0], 1);
    assert_eq!(&row(&p, 7)[4..12], "gggggggg");
}

#[test]
fn dxbc_next_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    next();
    passes_metal_validation(&["counters_live_on_the_gpu", "dxbc_isolines_draw_line_strips"]);
}
