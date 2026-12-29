//! `VMMATE_DXBC_NEXT=0`, the kill switch (docs/designs/dxbc-refusals.md §5): with the
//! switch off, D3D11 append / consume counters stay CPU-side (CopyStructureCount writes the
//! count the view was last bound with) and isoline hull / domain shaders are refused at
//! CreateShader, so their draws are dropped. The switch is read once per process, so these
//! tests live in their own binary, which turns it off before any executor exists.
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const OFF: u64 = 1 << 15;
const SENTINEL: u32 = 0xdead_beef;
const BIND_UAV: u32 = 0x80;
/// D3D11_BUFFER_UAV_FLAG_APPEND.
const APPEND: u32 = 2;

fn next_off() {
    static DONE: std::sync::Once = std::sync::Once::new();
    // SAFETY: before any executor of this binary exists (every test calls it right after
    // taking the GPU test lock; Once blocks the others until it returns).
    DONE.call_once(|| unsafe { std::env::set_var("VMMATE_DXBC_NEXT", "0") });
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

fn bind<'a>(views: &'a [u32], counts: &'a [u32]) -> Any<'a> {
    Ext::SetUnorderedAccessViews {
        stage: ShaderStage::Compute,
        start_slot: 3,
        views: List::Slice(views),
        counts: List::Slice(counts),
    }
    .into()
}

fn structure_count(dst: u32, offset: u32, view: u32) -> Any<'static> {
    Ext::CopyStructureCount { dst, offset, view }.into()
}

/// compute.rs `copy_structure_count_writes_the_initial_count` with the switch off: the view
/// has no GPU counter word, so CopyStructureCount writes the CPU-side count of the last
/// bind (7; -1 keeps it, an explicit count replaces it).
#[test]
fn copy_structure_count_writes_the_cpu_side_count() {
    vmmate_gpulock::gpu_test_guard!();
    next_off();
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 16];
    let b = words(&[SENTINEL; 4]);
    rig.exec_cmds(&[
        buffer(1, &b, BIND_UAV, 4),
        buffer(2, &b, 0, 0),
        Ext::CreateUnorderedAccessView {
            id: 10,
            desc: UavDesc {
                resource: 1,
                format: 0,
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: APPEND,
            },
        }
        .into(),
        bind(&[10], &[7]),
        structure_count(2, 4, 10),
        bind(&[10], &[u32::MAX]),
        structure_count(2, 8, 10),
        bind(&[10], &[3]),
        structure_count(2, 12, 10),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 16)), [SENTINEL, 7, 7, 3]);
}

const IVS: u32 = 800;
const IHS: u32 = 801;
const IDS: u32 = 802;
const IPS: u32 = 803;
const ILAYOUT: u32 = 804;
const IVB: u32 = 805;
const RS: u32 = 806;
const GREEN: [u8; 4] = [0, 255, 0, 255];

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

/// dxbc_next.rs `dxbc_isolines_draw_line_strips`'s patch with the switch off: the isoline
/// hull and domain shaders are refused at CreateShader (Metal has no isoline domain), the
/// draw through them is dropped (`tess_dropped`), nothing is drawn and no isoline draw is
/// counted.
#[test]
fn isoline_shaders_are_refused() {
    vmmate_gpulock::gpu_test_guard!();
    next_off();
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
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
    let errors = rig.take_errors();
    for want in [IHS, IDS] {
        assert!(
            errors.iter().any(|e| matches!(e,
                ExecError::Shader { id, msg } if *id == want && msg.contains("isoline"))),
            "shader {want} refused: {errors:?}"
        );
    }
    assert!(
        errors
            .iter()
            .all(|e| matches!(e, ExecError::Shader { id, .. } if *id == IHS || *id == IDS)),
        "only the isoline stages are refused: {errors:?}"
    );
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
    let tf = floats(&[3.0, 4.0, 0.0, 0.0]);
    let before = rig.stats();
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
    rig.exec_cmds(&[Ext::SetTessShaders { hs: IHS, ds: IDS }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 4,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    // SetTessShaders reports the refused shaders again; the draw itself is dropped quietly
    rig.take_errors();
    let s = rig.stats();
    assert_eq!(s.tess_isolines, before.tess_isolines, "{s:?}");
    assert!(s.tess_dropped > before.tess_dropped, "{s:?}");
    let len = u64::from(SIZE * SIZE * 4);
    let px = readback(&mut rig, RT, 0, len);
    assert!(
        px.chunks(4).all(|c| c != GREEN),
        "a refused isoline patch drew"
    );
}
