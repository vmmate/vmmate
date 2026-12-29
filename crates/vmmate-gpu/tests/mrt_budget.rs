//! Metal GPU integration tests (over-budget render passes, lossless wide clear
//! splitting, `VMMATE_GPU_MRT_DEGRADE=1`, and job-mode worker safety).
//!
//! Compile-only locally (`--no-run`); execute via the GPU queue runner.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const WIDE_TEX_BASE: u32 = 100;
const WIDE_RTV_BASE: u32 = 120;
const READBACK_OFF: u64 = 0;

fn create_wide_rts(rig: &mut Rig, count: u32, samples: u32) {
    let mut cmds = Vec::new();
    for i in 0..count {
        let mut desc = tex_desc(DXGI_R32G32B32A32_FLOAT, SIZE, SIZE);
        desc.sample_count = samples;
        desc.bind_flags = 0x20; // RENDER_TARGET
        cmds.push(Cmd::CreateTexture2D {
            id: WIDE_TEX_BASE + i,
            desc,
            row_pitch: 0,
            init: Data::None,
        });
        let mut vdesc = rtv_desc(WIDE_TEX_BASE + i);
        vdesc.format = DXGI_R32G32B32A32_FLOAT;
        vdesc.dimension = if samples > 1 { 6 } else { 4 }; // TEXTURE2DMS : TEXTURE2D
        cmds.push(Cmd::CreateView {
            id: WIDE_RTV_BASE + i,
            kind: ViewKind::RenderTarget,
            desc: vdesc,
        });
    }
    rig.exec_cmds(&cmds);
}

fn readback_rgba32f_pixel(rig: &mut Rig, tex: u32) -> [f32; 4] {
    let row_pitch = SIZE * 16;
    let len = u64::from(row_pitch * SIZE);
    if rig.heap.len() < (READBACK_OFF + len) as usize {
        rig.heap.resize((READBACK_OFF + len) as usize, 0);
    }
    let range = READBACK_OFF as usize..(READBACK_OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: tex,
        subresource: 0,
        src_box: None,
        offset: READBACK_OFF,
        len,
        row_pitch,
        depth_pitch: row_pitch * SIZE,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.p.completed_fence(), fence);
    let b = &rig.heap[READBACK_OFF as usize..READBACK_OFF as usize + 16];
    [
        f32::from_le_bytes(b[0..4].try_into().unwrap()),
        f32::from_le_bytes(b[4..8].try_into().unwrap()),
        f32::from_le_bytes(b[8..12].try_into().unwrap()),
        f32::from_le_bytes(b[12..16].try_into().unwrap()),
    ]
}

fn run_wide_pass_then_present(degrade: bool) {
    let mut rig = Rig::new();
    rig.exec.set_mrt_degrade(degrade);
    let verts = triangle();
    let vs = vertex_shader();
    let ps = pixel_shader();
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    let setup = setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_B8G8R8A8_UNORM);
    rig.exec_cmds(&setup);
    create_wide_rts(&mut rig, 8, 4);

    // Submit an 8 x RGBA32F 4x MSAA pass (128 B/sample, 512 B/px) twice to exercise both the
    // initial Metal response and any learned degradation on subsequent opens of the same sig.
    let wide_atts: [ColorAttachment; 8] = std::array::from_fn(|i| ColorAttachment {
        rtv: WIDE_RTV_BASE + i as u32,
        load: LoadAction::Clear,
        clear: [0.1 * (i as f32 + 1.0), 0.2, 0.3, 1.0],
    });
    for _ in 0..2 {
        rig.exec_cmds(&[
            Cmd::BeginPass {
                colors: List::Slice(&wide_atts),
                depth: DepthAttachment::default(),
            },
            Cmd::SetState { state: state() },
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&VBS),
            },
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 0,
                start_instance: 0,
            },
            Cmd::EndPass,
        ]);
    }

    // Subsequent normal BGRA8 pass + Present must render cleanly regardless of whether the
    // wide MSAA pass succeeded, was skipped, or was degraded.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.frames.len(), 1);
    assert_eq!(rig.frames[0].px(0, 0), [255, 0, 0, 255]); // BGRA blue
}

#[test]
fn executor_over_budget_mrt_default_and_degrade() {
    vmmate_gpulock::gpu_test_guard!();
    run_wide_pass_then_present(false);
    run_wide_pass_then_present(true);
}

#[test]
fn executor_wide_rgba32f_clears_split_losslessly() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    create_wide_rts(&mut rig, 8, 1);

    // 8 consecutive ClearRenderTargetView calls on distinct RGBA32F textures (128 B/sample total):
    // either Metal accepts the coalesced encoder directly, or `encode_clears_with` reactively
    // splits via `passes::clear_group_split_len` into lossless clear-only encoders, so all 8
    // textures hold their exact clear values with zero errors.
    let mut clears = Vec::new();
    for i in 0..8u32 {
        clears.push(Cmd::ClearRenderTargetView {
            rtv: WIDE_RTV_BASE + i,
            color: [i as f32 + 1.0, 0.25, 0.5, 1.0],
        });
    }
    rig.exec_cmds(&clears);
    for i in 0..8u32 {
        let got = readback_rgba32f_pixel(&mut rig, WIDE_TEX_BASE + i);
        assert_eq!(got, [i as f32 + 1.0, 0.25, 0.5, 1.0], "slot {i}");
    }
    assert!(
        rig.take_errors().is_empty(),
        "split clear groups must complete with zero errors"
    );
}

#[test]
fn default_path_resolve_hist_keeps_inpass_resolvable() {
    vmmate_gpulock::gpu_test_guard!();
    // Regression test (880 M1 / RP8b #1): on the default path (Metal succeeds, MRT_DEGRADE off),
    // `tbdr.opened()` must capture `pending_resolves` into `enc.resolvable` before `open()`
    // consumes them so `resolve_hist` hits trigger in-pass MSAA resolve elision.
    let mut rig = Rig::new();
    const MSAA_TEX: u32 = 200;
    const MSAA_RTV: u32 = 201;
    const RESOLVED_TEX: u32 = 202;
    let mut msaa_desc = tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE);
    msaa_desc.sample_count = 4;
    msaa_desc.bind_flags = 0x20; // RENDER_TARGET
    let mut msaa_rtv = rtv_desc(MSAA_TEX);
    msaa_rtv.format = DXGI_B8G8R8A8_UNORM;
    msaa_rtv.dimension = 6; // TEXTURE2DMS
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: MSAA_TEX,
            desc: msaa_desc,
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: MSAA_RTV,
            kind: ViewKind::RenderTarget,
            desc: msaa_rtv,
        },
        Cmd::CreateTexture2D {
            id: RESOLVED_TEX,
            desc: tex_desc(DXGI_B8G8R8A8_UNORM, SIZE, SIZE),
            row_pitch: 0,
            init: Data::None,
        },
    ]);
    let att = [ColorAttachment {
        rtv: MSAA_RTV,
        load: LoadAction::Clear,
        clear: [0.0, 1.0, 0.0, 1.0],
    }];
    // Push BeginPass/EndPass, ResolveSubresource and Present into a single drain per frame
    // (`rig.push` + one `rig.run()`, matching `msaa.rs::draw_ms_then`): `drain_heap` commits
    // at the end of every drain (`lib.rs`), which ends the lingering encoder, and
    // `inpass_resolve` (`tbdr.rs`) requires the pass encoder to still be lingering when
    // `ResolveSubresource` arrives.
    // Over 3 frames on the default `passopt` path: frame 0 warms `resolve_hist` (plain
    // resolve, `inpass_resolves == 0`), frame 1 hits `resolve_hist` and records `predicted`,
    // and frame 2 matches `predicted`, yielding `inpass_resolves == 2`.
    for _ in 0..3 {
        rig.push(&[
            Cmd::BeginPass {
                colors: List::Slice(&att),
                depth: DepthAttachment::default(),
            },
            Cmd::EndPass,
        ]);
        rig.push(&[Ext::ResolveSubresource {
            dst: RESOLVED_TEX,
            dst_subresource: 0,
            src: MSAA_TEX,
            src_subresource: 0,
            format: DXGI_B8G8R8A8_UNORM,
        }]);
        rig.push(&[Cmd::Present {
            texture: RESOLVED_TEX,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        }]);
        rig.run();
    }
    assert_eq!(
        rig.stats().inpass_resolves,
        2,
        "resolve_hist hit must populate enc.resolvable and fire in-pass resolve on frames 1 and 2: {:?}",
        rig.stats()
    );
    assert_eq!(rig.frames.last().unwrap().px(0, 0), [0, 255, 0, 255]); // BGRA green
    assert!(rig.take_errors().is_empty());
}
