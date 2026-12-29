//! Whole frames through the ring: passes, state, draws, Present -> exact pixels.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, List};

/// ps cb0 = (0.4, 0, -0.3, 0): center = (0.4, 0.2, 0.5) * (0.5, 1, 1) + ps cb0
/// = (0.6, 0.2, 0.2, 1) -> RGBA (153, 51, 51, 255) -> BGRA [51, 51, 153, 255].
const CENTER: [u8; 4] = [51, 51, 153, 255];
/// Clear (0, 0, 1, 1) as BGRA.
const BLUE: [u8; 4] = [255, 0, 0, 255];

fn ps_cb() -> Vec<u8> {
    floats(&[0.4, 0.0, -0.3, 0.0])
}

fn check_frame(f: &Presented) {
    assert_eq!((f.hwnd, f.width, f.height), (HWND, SIZE, SIZE));
    assert_eq!(f.px(8, 8), CENTER, "center");
    for (x, y) in [(0, 0), (15, 0), (0, 15), (15, 15)] {
        assert_eq!(f.px(x, y), BLUE, "corner {x},{y}");
    }
}

#[test]
fn full_frame_presents_exact_pixels() {
    vmmate_gpulock::gpu_test_guard!();
    for fmt in [DXGI_R8G8B8A8_UNORM, DXGI_B8G8R8A8_UNORM] {
        let mut rig = scene(fmt);
        let cb = ps_cb();
        assert_eq!(rig.exec_cmds(&frame_cmds(&cb)), 9);
        assert_eq!(rig.take_errors(), vec![], "format {fmt}");
        assert_eq!(rig.frames.len(), 1);
        check_frame(&rig.frames[0]);
        let s = rig.stats();
        assert_eq!((s.draws, s.passes, s.presents, s.errors), (1, 1, 1, 0));
    }
}

#[test]
fn second_frame_hits_the_pipeline_cache() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let cb = ps_cb();
    rig.exec_cmds(&frame_cmds(&cb));
    let s = rig.stats();
    assert_eq!((s.pipelines_built, s.pipeline_cache_hits), (1, 0));
    for _ in 0..3 {
        rig.exec_cmds(&frame_cmds(&cb));
    }
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.pipelines_built, s.pipeline_cache_hits), (1, 3));
    assert_eq!(s.shaders_compiled, 2);
    assert_eq!(rig.exec.pipeline_cache_len(), 1);
    assert_eq!(rig.frames.len(), 4);
    rig.frames.iter().for_each(check_frame);

    // Binding an unread slot changes nothing (strides are dynamic anyway).
    let wide = [VertexBuffer {
        buffer: VB,
        stride: 24,
        offset: 0,
    }];
    rig.exec_cmds(&[Cmd::SetVertexBuffers {
        start_slot: 1,
        buffers: List::Slice(&wide),
    }]);
    rig.exec_cmds(&frame_cmds(&cb));
    assert_eq!(
        rig.stats().pipelines_built,
        1,
        "slot 1 is not read: same key"
    );
}

#[test]
fn fence_is_signalled_after_gpu_completion() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    assert_eq!(rig.p.completed_fence(), 0);
    let cb = ps_cb();
    let mut cmds = frame_cmds(&cb);
    cmds.pop(); // no Present
    cmds.push(Cmd::Fence { value: 7 });
    rig.exec_cmds(&cmds);
    // Asynchronous: the drain returned without waiting; 7 is reported once the GPU is
    // done (already, if it was quick).
    let pending = rig.exec.pending_fences();
    assert_eq!(rig.p.completed_fence(), if pending == 0 { 7 } else { 0 });
    // A producer waiting for the fence kicks again: an empty drain waits for it.
    assert_eq!(rig.run(), 0);
    assert_eq!((rig.p.completed_fence(), rig.exec.pending_fences()), (7, 0));
    // Nothing outstanding: signalled within the drain that executes it.
    rig.exec_cmds(&[Cmd::Fence { value: 8 }]);
    assert_eq!(rig.p.completed_fence(), 8);
    // Several frames and fences: reported in order, the last after wait_idle.
    let mut cmds = frame_cmds(&cb);
    cmds.pop();
    cmds.push(Cmd::Fence { value: 9 });
    let mut more = frame_cmds(&cb);
    more.pop();
    more.push(Cmd::Fence { value: 10 });
    rig.push(&cmds);
    rig.push(&more);
    rig.run();
    assert!([8, 9, 10].contains(&rig.p.completed_fence()));
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.p.completed_fence(), 10);
    assert_eq!(rig.stats().fences, 4);
    assert_eq!(rig.take_errors(), vec![]);
}

/// With async fences, a fence completes when the GPU finishes, without another kick: the
/// ring's completed-fence word and the blocking waiters both see it.
#[test]
fn async_fences_complete_without_a_kick() {
    vmmate_gpulock::gpu_test_guard!();
    use std::time::Duration;
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // SAFETY: the rig's ring outlives its executor (dropped first).
    let done = unsafe { rig.exec.enable_async_fences(&rig.c) };
    assert_eq!(done.value(), 0);
    let cb = ps_cb();
    for v in [7, 8, 9] {
        let mut cmds = frame_cmds(&cb);
        cmds.pop(); // no Present
        cmds.push(Cmd::Fence { value: v });
        rig.push(&cmds);
    }
    rig.run();
    // No drain after this: only the completion thread can report 9.
    assert_eq!(done.wait(9, Duration::from_secs(10)), 9);
    assert_eq!(rig.p.completed_fence(), 9);
    // Nothing outstanding: reported within the drain, waiters included.
    rig.exec_cmds(&[Cmd::Fence { value: 10 }]);
    assert_eq!((rig.p.completed_fence(), done.value()), (10, 10));
    // A wait for a fence nobody submitted times out with the last value.
    assert_eq!(done.wait(11, Duration::from_millis(20)), 10);
    // After shutdown nothing writes the ring and waiters never block.
    rig.exec.shutdown_fences();
    assert_eq!(done.wait(1000, Duration::from_secs(10)), u64::MAX);
    assert_eq!(rig.take_errors(), vec![]);
}

/// Strides come with the vertex-buffer binding (setVertexBuffer:...attributeStride:):
/// a new stride reuses the pipeline; strides Metal cannot take are repacked (no error).
#[test]
fn vertex_strides_are_dynamic() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // The canned triangle with 8 junk bytes after each vertex (stride 32).
    let padded: Vec<u8> = triangle()
        .chunks(24)
        .flat_map(|v| [v, &[0xee; 8][..]].concat())
        .collect();
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: 31,
        desc: BufferDesc {
            size: padded.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(&padded),
    }]);
    let cb = ps_cb();
    rig.exec_cmds(&frame_cmds(&cb));
    let with = |buffer, stride| {
        [VertexBuffer {
            buffer,
            stride,
            offset: 0,
        }]
    };
    let (wide, odd) = (with(31, 32), with(31, 30));
    for (vbs, ok) in [(&wide, true), (&odd, false)] {
        let mut cmds = frame_cmds(&cb);
        cmds[3] = Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(vbs),
        };
        rig.exec_cmds(&cmds);
        let errors = rig.take_errors();
        // a stride Metal cannot fetch (not a multiple of 4) is drawn from a repacked copy
        // (d3d12-p1g, `bind::restride`): no error; the vertices it reads are the app's
        assert_eq!(errors, vec![]);
        if ok {
            check_frame(rig.frames.last().unwrap());
        }
    }
    let s = rig.stats();
    assert_eq!(
        (s.pipelines_built, s.draws),
        (1, 3),
        "one pipeline for every stride"
    );
}

#[test]
fn indexed_draw_matches() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let idx: Vec<u8> = [0u16, 1, 2, 0]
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
    let cb = ps_cb();
    let mut cmds = frame_cmds(&cb);
    cmds[6] = Cmd::DrawIndexed {
        index_count: 3,
        instance_count: 1,
        start_index: 0,
        base_vertex: 0,
        start_instance: 0,
    };
    // bindings live inside passes (each BeginPass starts with nothing bound)
    cmds.insert(
        1,
        Cmd::SetIndexBuffer {
            buffer: 30,
            format: 57, // R16_UINT
            offset: 0,
        },
    );
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    check_frame(&rig.frames[0]);
}

/// Qt Quick packs many 16-bit index batches into one buffer and draws at 2-aligned
/// offsets (D3D11 allows it; Metal needs 4): the executor draws from a shifted twin.
#[test]
fn indexed_draw_at_a_2_aligned_offset_matches() {
    vmmate_gpulock::gpu_test_guard!();
    for (bind_offset, start_index) in [(2u32, 0u32), (0, 1)] {
        let mut rig = scene(DXGI_R8G8B8A8_UNORM);
        // a junk index first, then the triangle; the junk is never read
        let idx: Vec<u8> = [9u16, 0, 1, 2, 0]
            .iter()
            .flat_map(|i| i.to_le_bytes())
            .collect();
        rig.exec_cmds(&[Cmd::CreateBuffer {
            id: 30,
            desc: BufferDesc {
                size: 10,
                bind_flags: 2,
                ..Default::default()
            },
            init: Data::Inline(&idx),
        }]);
        let cb = ps_cb();
        let mut cmds = frame_cmds(&cb);
        cmds[6] = Cmd::DrawIndexed {
            index_count: 3,
            instance_count: 1,
            start_index,
            base_vertex: 0,
            start_instance: 0,
        };
        cmds.insert(
            1,
            Cmd::SetIndexBuffer {
                buffer: 30,
                format: 57, // R16_UINT
                offset: bind_offset,
            },
        );
        rig.exec_cmds(&cmds);
        assert_eq!(
            rig.take_errors(),
            vec![],
            "offset {bind_offset} start {start_index}"
        );
        check_frame(&rig.frames[0]);
        assert_eq!(
            rig.exec.stats().index_realigns,
            1,
            "one twin per buffer version"
        );
    }
}

#[test]
fn update_between_draws_is_ordered_and_passes_resume() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let cb = ps_cb();
    let new_vs_cb = floats(&[1.0, 1.0, 1.0, 1.0]);
    let half = |x: f32| {
        [Viewport {
            x,
            y: 0.0,
            width: 8.0,
            height: 16.0,
            min_depth: 0.0,
            max_depth: 1.0,
        }]
    };
    let (left, right) = (half(0.0), half(8.0));
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let mut cmds = frame_cmds(&cb);
    let present = cmds.pop().unwrap();
    let end = cmds.pop().unwrap();
    cmds.pop(); // the draw
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        draw,
        Cmd::UpdateSubresource {
            id: VS_CB,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&new_vs_cb),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        draw,
        end,
        present,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[0];
    assert_eq!(f.px(4, 8), CENTER, "left: drawn before the update");
    // (0.4, 0.2, 0.5) * 1 + (0.4, 0, -0.3) = (0.8, 0.2, 0.2) -> BGRA [51, 51, 204]
    assert_eq!(f.px(12, 8), [51, 51, 204, 255], "right: after the update");
    assert_eq!(f.px(8, 0), BLUE, "clear survives the resumed pass");
    let s = rig.stats();
    assert_eq!(
        (s.sync_uploads, s.renamed_buffers),
        (0, 1),
        "renamed, no GPU wait"
    );
}

#[test]
fn a_pass_split_across_drains_resumes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let cb = ps_cb();
    let cmds = frame_cmds(&cb);
    // Producer committed mid-pass (e.g. the ring filled up): two drains.
    rig.exec_cmds(&cmds[..4]);
    rig.exec_cmds(&cmds[4..]);
    assert_eq!(rig.take_errors(), vec![]);
    check_frame(&rig.frames[0]);
    assert!(rig.stats().command_buffers >= 2);
}

#[test]
fn clears_without_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let present = Cmd::Present {
        texture: RTV, // a view of the texture works too
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    };
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
        present,
        Cmd::ClearRenderTargetView {
            rtv: RTV,
            color: [0.0, 1.0, 0.0, 1.0],
        },
        present,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames.len(), 2);
    assert!(rig.frames[0].pixels.chunks(4).all(|p| p == BLUE));
    assert!(
        rig.frames[1]
            .pixels
            .chunks(4)
            .all(|p| p == [0, 255, 0, 255])
    );
}

// Sampling scene ids.
const UV_VB: u32 = 40;
const TEX: u32 = 41;
const SRV: u32 = 42;
const SAMPLING_PS: u32 = 43;
const LINEAR_CLAMP: u32 = 44;
const POINT_WRAP: u32 = 45;

/// The canned scene plus a 2x1 RGBA8 texture (texel 0 black, texel 1 (200, 100, 40)),
/// a pixel shader returning t0.sample(s0, COLOR.xy) and two samplers. The triangle's
/// COLOR is (1, 0.5, 0, 1); the vertex cb0 scales it, so cb0 = (u, 1, 1, 1) samples
/// at (u, 0.5).
fn sampling_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  1.0, 0.5, 0.0, 1.0,
         0.0,  0.5,  1.0, 0.5, 0.0, 1.0,
         0.5, -0.5,  1.0, 0.5, 0.0, 1.0,
    ]);
    let texels = [0u8, 0, 0, 255, 200, 100, 40, 255];
    let ps = sampling_pixel_shader();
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
        Cmd::CreateTexture2D {
            id: TEX,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, 2, 1),
            row_pitch: 8,
            init: Data::Inline(&texels),
        },
        Cmd::CreateView {
            id: SRV,
            kind: ViewKind::ShaderResource,
            desc: rtv_desc(TEX),
        },
        Cmd::CreateShader {
            id: SAMPLING_PS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateSampler {
            id: LINEAR_CLAMP,
            desc: sampler_desc(0x15, 3), // MIN_MAG_MIP_LINEAR, CLAMP
        },
        Cmd::CreateSampler {
            id: POINT_WRAP,
            desc: sampler_desc(0, 1), // MIN_MAG_MIP_POINT, WRAP
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// One frame sampling at (u, 0.5) with `sampler` bound (0 = none); BGRA at the center.
fn sample_frame(rig: &mut Rig, u: f32, sampler: u32) -> [u8; 4] {
    let vbs = [VertexBuffer {
        buffer: UV_VB,
        stride: 24,
        offset: 0,
    }];
    let (srvs, samplers) = ([SRV], [sampler]);
    let vs_cb = floats(&[u, 1.0, 1.0, 1.0]);
    let before = rig.frames.len();
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                ps: SAMPLING_PS,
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
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &vs_cb,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(&srvs),
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            samplers: List::Slice(&samplers),
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    rig.frames[before].px(8, 8)
}

#[test]
fn samplers_filter_and_address_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = sampling_rig();
    // u = 0.375 is texel-space 0.25: linear = 0.75 * texel 0 + 0.25 * texel 1
    assert_eq!(
        sample_frame(&mut rig, 0.375, LINEAR_CLAMP),
        [10, 25, 50, 255]
    );
    assert_eq!(sample_frame(&mut rig, 0.375, POINT_WRAP), [0, 0, 0, 255]);
    // u = 1.25: wrap -> 0.25 (texel 0); clamp -> texel 1
    assert_eq!(sample_frame(&mut rig, 1.25, POINT_WRAP), [0, 0, 0, 255]);
    assert_eq!(
        sample_frame(&mut rig, 1.25, LINEAR_CLAMP),
        [40, 100, 200, 255]
    );
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.draws, s.errors), (4, 0));
}

/// Sampler id 0 is D3D11's default sampler (linear, clamp), bound or never set.
#[test]
fn unbound_sampler_slots_use_the_d3d11_default_sampler() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = sampling_rig();
    assert_eq!(sample_frame(&mut rig, 0.375, 0), [10, 25, 50, 255]);
    assert_eq!(
        sample_frame(&mut rig, 1.25, 0),
        [40, 100, 200, 255],
        "clamp"
    );
    assert_eq!(sample_frame(&mut rig, 1.25, POINT_WRAP), [0, 0, 0, 255]);
    // unbinding returns to the default within one encoder
    assert_eq!(sample_frame(&mut rig, 1.25, 0), [40, 100, 200, 255]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().draws, 4);
}

#[test]
fn bad_sampler_descs_are_rejected() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let nan = SamplerDesc {
        max_lod: f32::NAN,
        ..sampler_desc(0x15, 3)
    };
    rig.exec_cmds(&[
        Cmd::CreateSampler {
            id: 50,
            desc: sampler_desc(0x15, 0), // address 0 is not a D3D11 mode
        },
        Cmd::CreateSampler {
            id: 51,
            desc: sampler_desc(0x2, 3), // undefined filter bit
        },
        Cmd::CreateSampler {
            id: 52,
            desc: sampler_desc(0x115, 3), // MINIMUM_MIN_MAG_MIP_LINEAR
        },
        Cmd::CreateSampler { id: 53, desc: nan },
        Cmd::CreateSampler {
            id: 54,
            desc: sampler_desc(0xd5, 4), // COMPARISON_ANISOTROPIC, BORDER
        },
        Cmd::SetSamplers {
            stage: ShaderStage::Pixel,
            start_slot: 15,
            samplers: List::Slice(&[VB]),
        },
    ]);
    let bad = |what| vmmate_gpu::ExecError::BadValue {
        op: op::CREATE_SAMPLER,
        what,
    };
    assert_eq!(
        rig.take_errors(),
        vec![
            bad("sampler address mode"),
            bad("sampler filter"),
            vmmate_gpu::ExecError::Unsupported {
                op: op::CREATE_SAMPLER,
                what: "minimum/maximum filter reduction",
            },
            bad("sampler NaN"),
            vmmate_gpu::ExecError::WrongKind {
                op: op::SET_SAMPLERS,
                id: VB,
                expected: "sampler",
            },
        ]
    );
    assert_eq!(rig.exec.object_count(), 8, "only the comparison sampler");
}
