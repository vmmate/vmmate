//! UpdateSubresource while the GPU is busy: buffers are renamed (copy-on-write) and
//! textures go through a staging buffer + blit, ordered with the draws around them and
//! without waiting for the GPU. With nothing pending, updates write directly.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, List};

const CENTER: [u8; 4] = [51, 51, 153, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

fn half(x: f32) -> [Viewport; 1] {
    [Viewport {
        x,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }]
}

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

fn update<'a>(id: u32, subresource: u32, b: Option<Box3>, data: &'a [u8]) -> Cmd<'a> {
    Cmd::UpdateSubresource {
        id,
        subresource,
        dst_box: b,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(data),
    }
}

fn range(left: u32, right: u32) -> Option<Box3> {
    Some(Box3 {
        left,
        right,
        bottom: 1,
        back: 1,
        ..Default::default()
    })
}

/// Partial updates of a bound constant buffer and of the index buffer between draws.
#[test]
fn buffer_updates_between_draws_rename_without_waiting() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let idx: Vec<u8> = [0u16, 1, 2, 2]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: 30,
        desc: BufferDesc {
            size: 8,
            bind_flags: 2,
            ..Default::default()
        },
        init: Data::Inline(&idx),
    }]);
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let (left, right) = (half(0.0), half(8.0));
    let x_scale = floats(&[1.0]); // vs cb0.x 0.5 -> 1 (bytes 0..4 only)
    let degenerate: Vec<u8> = [2u16, 2].iter().flat_map(|i| i.to_le_bytes()).collect();
    let mut cmds = frame_cmds(&ps_cb);
    let present = cmds.pop().unwrap();
    let end = cmds.pop().unwrap();
    cmds.pop(); // the draw
    cmds.extend([
        Cmd::SetIndexBuffer {
            buffer: 30,
            format: 57,
            offset: 0,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        Cmd::DrawIndexed {
            index_count: 3,
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        },
        update(VS_CB, 0, range(0, 4), &x_scale),
        update(30, 0, range(0, 4), &degenerate), // indices 2, 2, 2: nothing drawn
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        DRAW,
        Cmd::DrawIndexed {
            index_count: 3,
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        },
        end,
        present,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = rig.frames.pop().unwrap();
    assert_eq!(f.px(4, 8), CENTER, "before the updates");
    // (0.4, 0.2, 0.5) * (1, 1, 1) + (0.4, 0, -0.3) = (0.8, 0.2, 0.2)
    assert_eq!(
        f.px(12, 8),
        [51, 51, 204, 255],
        "the update reached the draw"
    );
    let s = rig.stats();
    assert_eq!((s.sync_uploads, s.renamed_buffers, s.draws), (0, 2, 3));

    // GPU idle (Present waited): direct write, no rename
    rig.exec_cmds(&[update(VS_CB, 0, range(0, 4), &floats(&[0.5]))]);
    assert_eq!(rig.stats().renamed_buffers, 2);
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.frames.pop().unwrap().px(8, 8), CENTER);
}

const TEX: u32 = 40;
const SRV: u32 = 41;
const PS_SAMPLE: u32 = 42;
const UV_VB: u32 = 43;

/// A texture sampled by one draw, updated (a mip level of an array slice), then
/// sampled again in the same pass: each draw sees its own version.
#[test]
fn texture_updates_between_draws_blit_without_waiting() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    let old = vec![20u8; 4 * 4 * 4];
    let new = vec![220u8; 4 * 4 * 4];
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: UV_VB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
        Cmd::CreateShader {
            id: PS_SAMPLE,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateTexture2D {
            id: TEX,
            desc: Texture2DDesc {
                mip_levels: 2,
                array_size: 2,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 8, 8)
            },
            row_pitch: 0,
            init: Data::None,
        },
        // subresource = mip + slice * levels: 1 = level 1 of slice 0 (what the 2D SRV
        // below shows), 3 = level 1 of slice 1 (must not leak into it)
        update(TEX, 1, None, &old),
        update(TEX, 3, None, &[99u8; 64]),
        Cmd::CreateView {
            id: SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: TEX,
                dimension: 4,
                mip: 1,
                mip_levels: 1,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let (srvs, ones) = ([SRV], floats(&[1.0; 4]));
    let (left, right) = (half(0.0), half(8.0));
    let draw_half = |vp| {
        [
            Cmd::SetViewports {
                viewports: List::Slice(vp),
            },
            DRAW,
        ]
    };
    let mut cmds = vec![
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: PS_SAMPLE,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &ones,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
    ];
    cmds.extend(draw_half(&left));
    cmds.push(update(TEX, 1, None, &new));
    cmds.extend(draw_half(&right));
    cmds.extend([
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
    let f = rig.frames.pop().unwrap();
    assert_eq!(f.px(4, 8), [20; 4], "drawn before the update");
    assert_eq!(f.px(12, 8), [220; 4], "drawn after the update");
    assert_eq!(f.px(8, 1), BLUE, "the clear survived the blit's pass split");
    let s = rig.stats();
    assert_eq!((s.sync_uploads, s.blit_uploads), (0, 1));
}

const ODD_VB: u32 = 50;
const ODD_LAYOUT: u32 = 51;
/// POSITION float2 at 0, COLOR rgba8 at 8: a 14-byte stride Metal cannot fetch, so the
/// executor draws from a repacked copy (`bind::restride`).
static ODD_ELEMENTS: [InputElement<'static>; 2] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: DXGI_R32G32_FLOAT,
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"COLOR",
        semantic_index: 0,
        format: DXGI_R8G8B8A8_UNORM,
        input_slot: 0,
        aligned_byte_offset: 8,
        per_instance: false,
        instance_step_rate: 0,
    },
];
static ODD_VBS: [VertexBuffer; 1] = [VertexBuffer {
    buffer: ODD_VB,
    stride: 14,
    offset: 0,
}];

/// The triangle at a 14-byte stride with one vertex color (r, g, b).
fn odd_triangle(rgb: [u8; 3]) -> Vec<u8> {
    let mut v = Vec::new();
    for (x, y) in [(-0.5f32, -0.5f32), (0.0, 0.5), (0.5, -0.5)] {
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v.extend([rgb[0], rgb[1], rgb[2], 255, 0, 0]);
    }
    v
}

/// A vertex buffer at a stride Metal cannot fetch, rewritten between the draws of every
/// frame while the GPU is busy (renamed: a fresh buffer object each time, contents version
/// 0 again). Each draw must read its own vertices, never a repacked copy of an older
/// buffer whose address the new one reuses (review of d3d12-p1g). Restride arenas are on by
/// default (FC1); `VMMATE_RESTRIDE_ARENA=0`'s per-draw copy is checked the same way below.
#[test]
fn renamed_odd_stride_vertices_are_fresh() {
    vmmate_gpulock::gpu_test_guard!();
    renamed_odd_stride(true);
}

#[test]
fn renamed_odd_stride_vertices_are_fresh_without_arenas() {
    vmmate_gpulock::gpu_test_guard!();
    renamed_odd_stride(false);
}

fn renamed_odd_stride(arena: bool) {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_restride_arena(arena);
    let first = odd_triangle([0, 0, 0]);
    let vs = vertex_shader();
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: ODD_VB,
            desc: BufferDesc {
                size: first.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&first),
        },
        Cmd::CreateInputLayout {
            id: ODD_LAYOUT,
            elements: List::Slice(&ODD_ELEMENTS),
            signature: Data::Inline(&vs),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let zero = floats(&[0.0, 0.0, 0.0, 0.0]);
    let (left, right) = (half(0.0), half(8.0));
    let color = |i: u32| {
        [
            (i * 12 % 250) as u8,
            200 - (i * 7 % 200) as u8,
            (i * 31 % 250) as u8,
        ]
    };
    // vs cb0 = (0.5, 1, 1, 1): red halves; BGRA readback.
    let expect = |c: [u8; 3]| [c[2], c[1], (c[0] as f32 / 2.0).round() as u8, 255];
    let close = |a: [u8; 4], b: [u8; 4]| a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 1);
    let renamed = rig.stats().renamed_buffers;
    let frames = 40u32;
    for i in 0..frames {
        let next = odd_triangle(color(i + 1));
        let cur = odd_triangle(color(i));
        let mut st = state();
        st.input_layout = ODD_LAYOUT;
        let mut cmds = frame_cmds(&zero);
        let present = cmds.pop().unwrap();
        let end = cmds.pop().unwrap();
        cmds.pop(); // the draw
        cmds[1] = Cmd::SetState { state: st };
        cmds.extend([
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&ODD_VBS),
            },
            update(ODD_VB, 0, None, &cur),
            Cmd::SetViewports {
                viewports: List::Slice(&left),
            },
            DRAW,
            update(ODD_VB, 0, None, &next),
            Cmd::SetViewports {
                viewports: List::Slice(&right),
            },
            DRAW,
            end,
            present,
        ]);
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![], "frame {i}");
        let f = rig.frames.pop().unwrap();
        let (l, r) = (f.px(4, 8), f.px(12, 8));
        assert!(close(l, expect(color(i))), "frame {i} left {l:?}");
        assert!(close(r, expect(color(i + 1))), "frame {i} right {r:?}");
    }
    // The update between the draws renamed the buffer every frame.
    assert!(rig.stats().renamed_buffers - renamed >= u64::from(frames));
    let s = rig.stats().restrides;
    if arena {
        // every rename is another source, so another arena; at most 16 are kept (when the
        // arenas of renamed buffers go depends on GPU timing: bind.rs
        // arenas_of_dead_buffers_go_at_the_next_miss checks that)
        assert!(
            s.arenas >= u64::from(frames) && (1..=16).contains(&s.live),
            "{s:?}"
        );
        assert_eq!(s.per_draw_off + s.per_draw_window, 0, "{s:?}");
    } else {
        assert_eq!(
            (s.arenas, s.hits, s.live, s.live_bytes, s.dropped),
            (0, 0, 0, 0, 0),
            "{s:?}"
        );
        assert!(s.copies >= u64::from(frames), "{s:?}");
        assert_eq!(s.per_draw_off, s.copies, "{s:?}");
    }
}

/// A stride-0 vertex buffer (D3D: every vertex reads the same element; Metal takes no
/// stride 0): COLOR comes from slot 1 at stride 0, so the whole triangle has that one
/// color. The executor draws from a repacked copy (`bind::restride`, width = the bytes
/// the draw fetches).
#[test]
fn stride_zero_vertices_read_one_element() {
    vmmate_gpulock::gpu_test_guard!();
    static ELEMENTS: [InputElement<'static>; 2] = [
        InputElement {
            semantic: b"POSITION",
            semantic_index: 0,
            format: DXGI_R32G32_FLOAT,
            input_slot: 0,
            aligned_byte_offset: 0,
            per_instance: false,
            instance_step_rate: 0,
        },
        InputElement {
            semantic: b"COLOR",
            semantic_index: 0,
            format: DXGI_R8G8B8A8_UNORM,
            input_slot: 1,
            aligned_byte_offset: 0,
            per_instance: false,
            instance_step_rate: 0,
        },
    ];
    static VBS: [VertexBuffer; 2] = [
        VertexBuffer {
            buffer: 60,
            stride: 8,
            offset: 0,
        },
        VertexBuffer {
            buffer: 61,
            stride: 0,
            offset: 4,
        },
    ];
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let pos: Vec<u8> = [(-0.5f32, -0.5f32), (0.0, 0.5), (0.5, -0.5)]
        .iter()
        .flat_map(|(x, y)| [x.to_le_bytes(), y.to_le_bytes()].concat())
        .collect();
    let color = [9u8, 9, 9, 9, 40, 120, 200, 255];
    let vs = vertex_shader();
    fn vb(id: u32, data: &[u8]) -> Cmd<'_> {
        Cmd::CreateBuffer {
            id,
            desc: BufferDesc {
                size: data.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(data),
        }
    }
    rig.exec_cmds(&[
        vb(60, &pos),
        vb(61, &color),
        Cmd::CreateInputLayout {
            id: 62,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(&vs),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let zero = floats(&[0.0; 4]);
    let mut cmds = frame_cmds(&zero);
    let mut st = state();
    st.input_layout = 62;
    cmds[1] = Cmd::SetState { state: st };
    cmds[3] = Cmd::SetVertexBuffers {
        start_slot: 0,
        buffers: List::Slice(&VBS),
    };
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = rig.frames.pop().unwrap();
    // vs cb0 = (0.5, 1, 1, 1) halves red; BGRA readback
    let want = [200u8, 120, 20, 255];
    let px = f.px(8, 8);
    assert!(
        px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 1),
        "{px:?} vs {want:?}"
    );
}
