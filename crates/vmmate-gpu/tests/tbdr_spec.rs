//! Speculative DontCare stores (`tbdr`, VMMATE_TBDR_SPEC, block TB2): an attachment whose
//! stores were overwritten before anything read them in the last frames is not stored; a
//! read while its encoder lingers turns the store back on; a read after it is a miss, counted
//! once, and the texture is stored from then on. Frames without a miss are pixel-identical to
//! the same commands with speculation off.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::tbdrspec::Mode;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const TEX_A: u32 = 60;
const TEX_B: u32 = 61;
const SRV_A: u32 = 62;
const SRV_B: u32 = 63;
const PS_SAMPLE: u32 = 64;
const UV_VB: u32 = 65;
const RTV_A: u32 = 66;

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

const PRESENT: Cmd<'static> = Cmd::Present {
    texture: RT,
    hwnd: HWND,
    sync_interval: 0,
    flags: 0,
};

static VBS_UV: [VertexBuffer; 1] = [VertexBuffer {
    buffer: UV_VB,
    stride: 24,
    offset: 0,
}];

static CLEAR: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV,
    load: LoadAction::Clear,
    clear: [0.0, 0.0, 1.0, 1.0],
}];

static CLEAR_A: [ColorAttachment; 1] = [ColorAttachment {
    rtv: RTV_A,
    load: LoadAction::Clear,
    clear: [0.0, 1.0, 0.0, 1.0],
}];

static FULL_A: [Viewport; 1] = [Viewport {
    x: 0.0,
    y: 0.0,
    width: 4.0,
    height: 4.0,
    min_depth: 0.0,
    max_depth: 1.0,
}];

fn srv(id: u32, resource: u32) -> Cmd<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            dimension: 4,
            mip: 0,
            mip_levels: 1,
            ..Default::default()
        },
    }
}

/// Two 4x4 RGBA8 textures (A = 20s, B = 60s, both sampled), A also a render target, and a
/// sampling pixel shader; tile reductions on, speculation in `mode`.
fn rig(mode: Mode) -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.exec.set_pass_churn(true, true, true);
    rig.exec.set_passopt(true);
    rig.exec.set_tbdr_spec(mode);
    #[rustfmt::skip]
    let verts = floats(&[
        -0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
         0.0,  0.5,  0.5, 0.5, 0.0, 1.0,
         0.5, -0.5,  0.5, 0.5, 0.0, 1.0,
    ]);
    let ps = sampling_pixel_shader();
    let (a, b) = (vec![20u8; 64], vec![60u8; 64]);
    let desc = Texture2DDesc {
        mip_levels: 1,
        ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
    };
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
            id: TEX_A,
            desc,
            row_pitch: 0,
            init: Data::Inline(&a),
        },
        Cmd::CreateTexture2D {
            id: TEX_B,
            desc,
            row_pitch: 0,
            init: Data::Inline(&b),
        },
        srv(SRV_A, TEX_A),
        srv(SRV_B, TEX_B),
        Cmd::CreateView {
            id: RTV_A,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(TEX_A),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// The pass state of a draw sampling `srvs`.
fn pass_state<'a>(srvs: &'a [u32], ones: &'a [u8], vp: &'a [Viewport]) -> Vec<Cmd<'a>> {
    vec![
        Cmd::SetState {
            state: PipelineState {
                ps: PS_SAMPLE,
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS_UV),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: ones,
        },
        Cmd::SetShaderResources {
            stage: ShaderStage::Pixel,
            start_slot: 0,
            views: List::Slice(srvs),
        },
        Cmd::SetViewports {
            viewports: List::Slice(vp),
        },
    ]
}

/// A pass that clears A and draws B into it (A's store is dead unless something reads A
/// before the next frame's clear).
fn draw_a(ones: &[u8]) -> Vec<Any<'_>> {
    static SRV: [u32; 1] = [SRV_B];
    let mut cmds = vec![Cmd::BeginPass {
        colors: List::Slice(&CLEAR_A),
        depth: DepthAttachment::default(),
    }];
    cmds.extend(pass_state(&SRV, ones, &FULL_A));
    cmds.extend([DRAW, Cmd::EndPass]);
    cmds.into_iter().map(Any::from).collect()
}

/// The presented pass, sampling `srv`, then Present.
fn show<'a>(srv: &'a [u32; 1], ones: &'a [u8]) -> Vec<Any<'a>> {
    let mut cmds = vec![Cmd::BeginPass {
        colors: List::Slice(&CLEAR),
        depth: DepthAttachment::default(),
    }];
    cmds.extend(pass_state(srv, ones, &VIEWPORT));
    cmds.extend([DRAW, Cmd::EndPass, PRESENT]);
    cmds.into_iter().map(Any::from).collect()
}

static SHOW_A: [u32; 1] = [SRV_A];
static SHOW_B: [u32; 1] = [SRV_B];

#[derive(Clone, Copy)]
enum Frame {
    /// A drawn, never read.
    Dead,
    /// A drawn, then sampled by the presented pass.
    ReadA,
    /// A drawn, copied into B while its encoder lingers, B sampled.
    CopyA,
}

fn run(rig: &mut Rig, frame: Frame) -> Presented {
    let ones = floats(&[1.0; 4]);
    let mut cmds = draw_a(&ones);
    match frame {
        Frame::Dead => cmds.extend(show(&SHOW_B, &ones)),
        Frame::ReadA => cmds.extend(show(&SHOW_A, &ones)),
        Frame::CopyA => {
            cmds.push(
                Ext::CopyResource {
                    dst: TEX_B,
                    src: TEX_A,
                }
                .into(),
            );
            cmds.extend(show(&SHOW_B, &ones));
        }
    }
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().expect("a presented frame")
}

fn frames(mode: Mode, script: &[Frame]) -> (Vec<Presented>, Rig) {
    let mut rig = rig(mode);
    let out = script.iter().map(|&f| run(&mut rig, f)).collect();
    (out, rig)
}

/// A's store is dead every frame: from the third frame on it is not stored, and every
/// frame matches speculation off.
#[test]
fn speculated_stores_keep_frames_identical() {
    vmmate_gpulock::gpu_test_guard!();
    let script = [Frame::Dead; 6];
    let (on, mut rig) = frames(Mode::Stores, &script);
    let (off, _) = frames(Mode::Off, &script);
    let s = rig.exec.tbdr_spec_stats();
    assert!(s.spec_stores >= 3, "{s:?}");
    assert!(s.hits >= 2, "{s:?}");
    assert_eq!((s.misses, s.revived), (0, 0), "{s:?}");
    for (a, b) in on.iter().zip(&off) {
        assert_eq!(a.pixels, b.pixels);
    }
}

/// `log` counts what it would skip and changes nothing.
#[test]
fn log_mode_only_counts() {
    vmmate_gpulock::gpu_test_guard!();
    let script = [Frame::Dead; 5];
    let (on, mut rig) = frames(Mode::Log, &script);
    let (off, _) = frames(Mode::Off, &script);
    let s = rig.exec.tbdr_spec_stats();
    assert!(s.dead_stores >= 2 && s.dead_bytes > 0, "{s:?}");
    for (a, b) in on.iter().zip(&off) {
        assert_eq!(a.pixels, b.pixels);
    }
}

/// Reading A after its predicted encoder ended is one miss; A is stored from then on, so
/// the frames after the miss match speculation off.
#[test]
fn a_read_after_the_encoder_misses_once_then_stores() {
    vmmate_gpulock::gpu_test_guard!();
    let script = [
        Frame::Dead,
        Frame::Dead,
        Frame::Dead,
        Frame::Dead,
        Frame::ReadA,
        Frame::ReadA,
        Frame::ReadA,
    ];
    let mut rig = rig(Mode::Stores);
    let mut on = Vec::new();
    for (i, &f) in script.iter().enumerate() {
        if i == 5 {
            let s = rig.exec.tbdr_spec_stats();
            assert_eq!(s.misses, 1, "{s:?}");
        }
        on.push(run(&mut rig, f));
    }
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.misses, s.spec_stores), (0, 0), "{s:?}");
    let (off, _) = frames(Mode::Off, &script);
    for i in [0, 1, 2, 3, 5, 6] {
        assert_eq!(on[i].pixels, off[i].pixels, "frame {i}");
    }
}

/// A copy of A while its encoder still lingers turns the predicted store back on: no miss,
/// same pixels.
#[test]
fn a_read_while_the_encoder_lingers_revives_the_store() {
    vmmate_gpulock::gpu_test_guard!();
    let script = [
        Frame::Dead,
        Frame::Dead,
        Frame::Dead,
        Frame::Dead,
        Frame::CopyA,
        Frame::Dead,
    ];
    let (on, mut rig) = frames(Mode::Stores, &script);
    let (off, _) = frames(Mode::Off, &script);
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.revived, s.misses), (1, 0), "{s:?}");
    for (i, (a, b)) in on.iter().zip(&off).enumerate() {
        assert_eq!(a.pixels, b.pixels, "frame {i}");
    }
}

/// The same frames under Metal's API validation (DontCare stores, revived stores).
#[test]
fn speculation_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "speculated_stores_keep_frames_identical",
        "a_read_while_the_encoder_lingers_revives_the_store",
    ]);
}

const TEX_C: u32 = 70;
const RTV_C1: u32 = 71;
const RTV_C2: u32 = 72;
const SRV_C: u32 = 73;
const TEX_P: u32 = 74;
const RTV_P: u32 = 75;
const HEAP_P: u32 = 76;
const MISS_TEX: u32 = 80;
const MISS_RTV: u32 = 90;
const READ_OFF: u64 = 1 << 20;
const DEPTH_T: u32 = 77;
const DSV_T: u32 = 78;

fn view(id: u32, kind: ViewKind, resource: u32, format: u32) -> Cmd<'static> {
    Cmd::CreateView {
        id,
        kind,
        desc: ViewDesc {
            format,
            ..rtv_desc(resource)
        },
    }
}

fn texture(id: u32, format: u32) -> Cmd<'static> {
    Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            mip_levels: 1,
            ..tex_desc(format, 4, 4)
        },
        row_pitch: 0,
        init: Data::None,
    }
}

fn readback(resource: u32) -> Any<'static> {
    Ext::Readback {
        resource,
        subresource: 0,
        src_box: None,
        offset: READ_OFF,
        len: 64,
        row_pitch: 0,
        depth_pitch: 0,
    }
    .into()
}

/// A pass over `colors` drawing B into it.
fn draw_into<'a>(colors: &'a [ColorAttachment], ones: &'a [u8]) -> Vec<Any<'a>> {
    static SRV: [u32; 1] = [SRV_B];
    let mut cmds = vec![Cmd::BeginPass {
        colors: List::Slice(colors),
        depth: DepthAttachment::default(),
    }];
    cmds.extend(pass_state(&SRV, ones, &FULL_A));
    cmds.extend([DRAW, Cmd::EndPass]);
    cmds.into_iter().map(Any::from).collect()
}

fn presented(rig: &mut Rig, cmds: &[Any<'_>]) -> Presented {
    rig.exec_cmds(cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().expect("a presented frame")
}

/// A TYPELESS texture drawn through an sRGB view, then loaded and drawn through a UNORM
/// view, and never sampled (a later read would resolve every view and hide the bug): the
/// first store is read by the second pass's load (another view key), so it is never
/// predicted dead (77f24b6c predicted it), and every frame matches speculation off.
#[test]
fn a_load_through_another_view_keeps_the_store() {
    vmmate_gpulock::gpu_test_guard!();
    static CLEAR_C1: [ColorAttachment; 1] = [ColorAttachment {
        rtv: RTV_C1,
        load: LoadAction::Clear,
        clear: [1.0, 0.0, 0.0, 1.0],
    }];
    static LOAD_C2: [ColorAttachment; 1] = [ColorAttachment {
        rtv: RTV_C2,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];
    let run = |mode: Mode| {
        let mut rig = rig(mode);
        rig.exec_cmds(&[
            texture(TEX_C, 27),                              // R8G8B8A8_TYPELESS
            view(RTV_C1, ViewKind::RenderTarget, TEX_C, 29), // _UNORM_SRGB
            view(RTV_C2, ViewKind::RenderTarget, TEX_C, DXGI_R8G8B8A8_UNORM),
            view(SRV_C, ViewKind::ShaderResource, TEX_C, DXGI_R8G8B8A8_UNORM),
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let ones = floats(&[1.0; 4]);
        let out: Vec<Presented> = (0..6)
            .map(|_| {
                let mut cmds = draw_into(&CLEAR_C1, &ones);
                cmds.extend(draw_into(&LOAD_C2, &ones));
                cmds.extend(show(&SHOW_B, &ones));
                presented(&mut rig, &cmds)
            })
            .collect();
        (out, rig.exec.tbdr_spec_stats())
    };
    let (on, s) = run(Mode::Stores);
    let (off, _) = run(Mode::Off);
    // the first pass's store is read by the second pass's load (77f24b6c predicted it)
    assert_eq!((s.spec_stores, s.misses), (0, 0), "{s:?}");
    for (i, (a, b)) in on.iter().zip(&off).enumerate() {
        assert_eq!(a.pixels, b.pixels, "frame {i}");
    }
}

/// A CPU readback pins the texture: its dead stores are never skipped afterwards.
#[test]
fn a_readback_pins_the_texture() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig(Mode::Stores);
    rig.heap = vec![0; 2 << 20];
    run(&mut rig, Frame::Dead);
    rig.exec_cmds(&[readback(TEX_A)]);
    assert_eq!(rig.take_errors(), vec![]);
    for _ in 0..5 {
        run(&mut rig, Frame::Dead);
    }
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.spec_stores, s.misses), (0, 0), "{s:?}");
}

/// A texture placed in a heap (other resources alias its memory) never speculates.
#[test]
fn placed_textures_never_speculate() {
    vmmate_gpulock::gpu_test_guard!();
    static CLEAR_P: [ColorAttachment; 1] = [ColorAttachment {
        rtv: RTV_P,
        load: LoadAction::Clear,
        clear: [0.0, 1.0, 0.0, 1.0],
    }];
    let mut rig = rig(Mode::On);
    rig.exec.set_placed_heaps(1);
    rig.exec_cmds(&[
        Any::from(Ext::CreateHeap {
            id: HEAP_P,
            size: 1 << 20,
            textures: true,
        }),
        Ext::Place {
            resource: TEX_P,
            heap: HEAP_P,
            offset: 0,
            size: 1 << 20,
        }
        .into(),
        texture(TEX_P, DXGI_R8G8B8A8_UNORM).into(),
        view(RTV_P, ViewKind::RenderTarget, TEX_P, 0).into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let ones = floats(&[1.0; 4]);
    for _ in 0..6 {
        let mut cmds = draw_into(&CLEAR_P, &ones);
        cmds.extend(show(&SHOW_B, &ones));
        presented(&mut rig, &cmds);
    }
    assert_eq!(rig.stats().placed_resources, 1);
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.spec_stores, s.memoryless), (0, 0), "{s:?}");
}

/// Eight textures that miss turn speculation off for every texture: nothing is skipped
/// afterwards and the frames match speculation off.
#[test]
fn eight_misses_turn_speculation_off() {
    vmmate_gpulock::gpu_test_guard!();
    let n = vmmate_gpucmd::tbdrspec::MAX_MISSED;
    let atts: Vec<ColorAttachment> = (0..n)
        .map(|i| ColorAttachment {
            rtv: MISS_RTV + i,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        })
        .collect();
    let run = |mode: Mode| {
        let mut rig = rig(mode);
        rig.heap = vec![0; 2 << 20];
        for i in 0..n {
            rig.exec_cmds(&[
                texture(MISS_TEX + i, DXGI_R8G8B8A8_UNORM),
                view(MISS_RTV + i, ViewKind::RenderTarget, MISS_TEX + i, 0),
            ]);
        }
        assert_eq!(rig.take_errors(), vec![]);
        let ones = floats(&[1.0; 4]);
        let mut out = Vec::new();
        let mut misses = 0;
        for f in 0..8 {
            let mut cmds: Vec<Any<'_>> = Vec::new();
            if f == 4 {
                // after the 4th frame's Present: every store of it was predicted dead
                cmds.extend((0..n).map(|i| readback(MISS_TEX + i)));
            }
            for c in atts.chunks(1) {
                cmds.extend(draw_into(c, &ones));
            }
            cmds.extend(show(&SHOW_B, &ones));
            out.push(presented(&mut rig, &cmds));
            if f == 4 {
                misses = rig.exec.tbdr_spec_stats().misses;
            }
        }
        (out, misses, rig.exec.tbdr_spec_stats())
    };
    let (on, misses, after) = run(Mode::Stores);
    let (off, ..) = run(Mode::Off);
    assert_eq!(misses, u64::from(n));
    assert_eq!((after.spec_stores, after.misses), (0, 0), "{after:?}");
    for (i, (a, b)) in on.iter().zip(&off).enumerate() {
        assert_eq!(a.pixels, b.pixels, "frame {i}");
    }
}

/// With memoryless on, a depth target that only its own pass uses becomes transient and its
/// storage purgeable. When eight other textures miss and speculation turns off, it is made
/// resident again (on 77f24b6c it stayed purgeable while used as real storage).
#[test]
fn eight_misses_release_a_transient_depth_target() {
    vmmate_gpulock::gpu_test_guard!();
    let n = vmmate_gpucmd::tbdrspec::MAX_MISSED;
    let atts: Vec<ColorAttachment> = (0..n)
        .map(|i| ColorAttachment {
            rtv: MISS_RTV + i,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 0.0, 1.0],
        })
        .collect();
    let mut rig = rig(Mode::On);
    rig.heap = vec![0; 2 << 20];
    for i in 0..n {
        rig.exec_cmds(&[
            texture(MISS_TEX + i, DXGI_R8G8B8A8_UNORM),
            view(MISS_RTV + i, ViewKind::RenderTarget, MISS_TEX + i, 0),
        ]);
    }
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: DEPTH_T,
            desc: Texture2DDesc {
                mip_levels: 1,
                bind_flags: 0x40,     // DEPTH_STENCIL only
                ..tex_desc(40, 4, 4)  // D32_FLOAT
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DSV_T,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DEPTH_T,
                format: 40,
                dimension: 3, // TEXTURE2D (DSV)
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let ones = floats(&[1.0; 4]);
    let depth = DepthAttachment {
        dsv: DSV_T,
        depth_load: 1,
        clear_depth: 1.0,
        stencil_load: 1,
        clear_stencil: 0,
    };
    let frame = |rig: &mut Rig, misses: bool| {
        static SRV: [u32; 1] = [SRV_B];
        let mut cmds: Vec<Any<'_>> = Vec::new();
        if misses {
            cmds.extend((0..n).map(|i| readback(MISS_TEX + i)));
        }
        for c in atts.chunks(1) {
            cmds.extend(draw_into(c, &ones));
        }
        let mut p = vec![Cmd::BeginPass {
            colors: List::Slice(&CLEAR_A),
            depth,
        }];
        p.extend(pass_state(&SRV, &ones, &FULL_A));
        p.extend([DRAW, Cmd::EndPass]);
        cmds.extend(p.into_iter().map(Any::from));
        cmds.extend(show(&SHOW_B, &ones));
        presented(rig, &cmds);
    };
    for _ in 0..6 {
        frame(&mut rig, false);
    }
    let s = rig.exec.tbdr_spec_stats();
    assert!(s.memoryless > 0 && s.transients == 1, "{s:?}");
    assert_eq!(rig.exec.tbdr_spec_purged(), 1);
    frame(&mut rig, true);
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.misses, s.transients), (u64::from(n), 0), "{s:?}");
    assert_eq!(rig.exec.tbdr_spec_purged(), 0);
    frame(&mut rig, false);
    let s = rig.exec.tbdr_spec_stats();
    assert_eq!((s.spec_stores, s.memoryless), (0, 0), "{s:?}");
    assert_eq!(rig.exec.tbdr_spec_purged(), 0);
}

// ------------------------------------------------------------ VMMATE_TBDR_ASPECT

const DS_TEX: u32 = 120;
const DS_DSV: u32 = 121;
const DS_DEPTH_SRV: u32 = 122;

fn setup_d24s8(rig: &mut Rig) {
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: DS_TEX,
            desc: Texture2DDesc {
                mip_levels: 1,
                bind_flags: 0x40 | 0x8, // DEPTH_STENCIL | SHADER_RESOURCE
                ..tex_desc(44, 4, 4)    // R24G8_TYPELESS
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DS_DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DS_TEX,
                format: 45, // D24_UNORM_S8_UINT
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: DS_DEPTH_SRV,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: DS_TEX,
                format: 46, // R24_UNORM_X8_TYPELESS
                dimension: 4,
                mip_levels: 1,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
}

/// With `VMMATE_TBDR_ASPECT=1`, a `D32S8` pass clearing depth and loading stencil (`CL`)
/// predicts the dead depth store after `MIN_STREAK` frames; with it off, stencil's load
/// self-clobbers depth's pending store on the same encoder and predicts nothing.
#[test]
fn clear_depth_load_stencil_predicts_dead_depth_with_aspect_on() {
    vmmate_gpulock::gpu_test_guard!();
    let run = |mode: Mode, aspect: bool| {
        let mut rig = rig(mode);
        rig.exec.set_tbdr_aspect(aspect);
        setup_d24s8(&mut rig);
        let ones = floats(&[1.0; 4]);
        let depth = DepthAttachment {
            dsv: DS_DSV,
            depth_load: 1, // Clear
            clear_depth: 0.5,
            stencil_load: 0, // Load
            clear_stencil: 0,
        };
        let out: Vec<Presented> = (0..6)
            .map(|_| {
                let mut cmds: Vec<Any<'_>> = vec![
                    Cmd::BeginPass {
                        colors: List::Slice(&[]),
                        depth,
                    }
                    .into(),
                    Cmd::EndPass.into(),
                ];
                cmds.extend(show(&SHOW_B, &ones));
                presented(&mut rig, &cmds)
            })
            .collect();
        (out, rig.exec.tbdr_spec_stats())
    };
    let (on, s_on) = run(Mode::Stores, true);
    let (legacy, s_legacy) = run(Mode::Stores, false);
    let (off, _) = run(Mode::Off, false);
    assert!(s_on.spec_stores >= 2 && s_on.hits >= 1, "{s_on:?}");
    assert_eq!(s_on.misses, 0, "{s_on:?}");
    assert_eq!(
        (s_legacy.spec_stores, s_legacy.misses),
        (0, 0),
        "{s_legacy:?}"
    );
    for (i, ((a, b), c)) in on.iter().zip(&legacy).zip(&off).enumerate() {
        assert_eq!(a.pixels, c.pixels, "aspect-on frame {i}");
        assert_eq!(b.pixels, c.pixels, "aspect-off frame {i}");
    }
}

/// With `VMMATE_TBDR_ASPECT=1`, sampling a depth-only SRV (`R24_UNORM_X8_TYPELESS`) of a
/// `D32S8` texture does not resolve or miss stencil's predicted dead store; with it off, the
/// depth SRV resolves stencil as read every frame.
#[test]
fn depth_srv_does_not_miss_predicted_stencil_with_aspect_on() {
    vmmate_gpulock::gpu_test_guard!();
    static SHOW_DEPTH: [u32; 1] = [DS_DEPTH_SRV];
    let run = |mode: Mode, aspect: bool| {
        let mut rig = rig(mode);
        rig.exec.set_tbdr_aspect(aspect);
        setup_d24s8(&mut rig);
        let ones = floats(&[1.0; 4]);
        let depth = DepthAttachment {
            dsv: DS_DSV,
            depth_load: 1, // Clear
            clear_depth: 0.25,
            stencil_load: 1, // Clear
            clear_stencil: 0x33,
        };
        let out: Vec<Presented> = (0..6)
            .map(|_| {
                let mut cmds: Vec<Any<'_>> = vec![
                    Cmd::BeginPass {
                        colors: List::Slice(&[]),
                        depth,
                    }
                    .into(),
                    Cmd::EndPass.into(),
                ];
                cmds.extend(show(&SHOW_DEPTH, &ones));
                presented(&mut rig, &cmds)
            })
            .collect();
        (out, rig.exec.tbdr_spec_stats())
    };
    let (on, s_on) = run(Mode::Stores, true);
    let (legacy, s_legacy) = run(Mode::Stores, false);
    let (off, _) = run(Mode::Off, false);
    assert!(s_on.spec_stores >= 2 && s_on.hits >= 1, "{s_on:?}");
    assert_eq!(s_on.misses, 0, "{s_on:?}");
    assert_eq!(
        (s_legacy.spec_stores, s_legacy.misses),
        (0, 0),
        "{s_legacy:?}"
    );
    for (i, ((a, b), c)) in on.iter().zip(&legacy).zip(&off).enumerate() {
        assert_eq!(a.pixels, c.pixels, "aspect-on frame {i}");
        assert_eq!(b.pixels, c.pixels, "aspect-off frame {i}");
    }
}

/// Default-path regression test (queue run 88b6c39f2a): Pass 1 draws and lingers,
/// Pass 2 merges into the open encoder with `LoadAction::DontCare`, draws on the left half, then
/// a drain boundary commits and ends the encoder mid-pass. Reopening Pass 2 for its right-half
/// draw must use `Load::Load` (not stale `Load::DontCare`) so Pass 2's left-half pixels survive.
#[test]
fn merged_dontcare_pass_reopens_with_load_after_drain_commit() {
    vmmate_gpulock::gpu_test_guard!();
    // All switches left at their defaults (no lazy depth, no cover, default TBDR & pass merging).
    let mut rig = scene(DXGI_B8G8R8A8_UNORM);
    const VB_GREEN: u32 = 119;
    const VB_RED: u32 = 120;
    const VB_BLUE: u32 = 121;
    let quad = |r: f32, g: f32, b: f32| {
        floats(&[
            -1.0, -1.0, r, g, b, 1.0, //
            -1.0, 3.0, r, g, b, 1.0, //
            3.0, -1.0, r, g, b, 1.0,
        ])
    };
    let green_verts = quad(0.0, 1.0, 0.0);
    let red_verts = quad(1.0, 0.0, 0.0);
    let blue_verts = quad(0.0, 0.0, 1.0);
    let one_cb = floats(&[1.0, 1.0, 1.0, 1.0]);
    let zero_cb = floats(&[0.0, 0.0, 0.0, 0.0]);
    let clear_rt = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let dontcare_rt = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::DontCare,
        clear: [0.0; 4],
    }];
    let vb_green = [VertexBuffer {
        buffer: VB_GREEN,
        stride: 24,
        offset: 0,
    }];
    let vb_red = [VertexBuffer {
        buffer: VB_RED,
        stride: 24,
        offset: 0,
    }];
    let vb_blue = [VertexBuffer {
        buffer: VB_BLUE,
        stride: 24,
        offset: 0,
    }];
    let left_vp = [Viewport {
        x: 0.0,
        y: 0.0,
        width: (SIZE / 2) as f32,
        height: SIZE as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];
    let right_vp = [Viewport {
        x: (SIZE / 2) as f32,
        y: 0.0,
        width: (SIZE / 2) as f32,
        height: SIZE as f32,
        min_depth: 0.0,
        max_depth: 1.0,
    }];

    // Drain 1: create VBs, run Pass 1 (full-screen green, lingers), merge Pass 2 with DontCare,
    // draw left-half red, then let the drain end (committing and closing the merged encoder
    // mid-pass).
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: VB_GREEN,
            desc: BufferDesc {
                size: green_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&green_verts),
        },
        Cmd::CreateBuffer {
            id: VB_RED,
            desc: BufferDesc {
                size: red_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&red_verts),
        },
        Cmd::CreateBuffer {
            id: VB_BLUE,
            desc: BufferDesc {
                size: blue_verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&blue_verts),
        },
        Cmd::BeginPass {
            colors: List::Slice(&clear_rt),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &one_cb,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zero_cb,
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vb_green),
        },
        DRAW,
        Cmd::EndPass,
        // Pass 2: same target with LoadAction::DontCare (merges into Pass 1's lingering encoder).
        Cmd::BeginPass {
            colors: List::Slice(&dontcare_rt),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&left_vp),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &one_cb,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zero_cb,
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vb_red),
        },
        DRAW,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(
        rig.stats().merged_passes >= 1,
        "Pass 2 must have merged into Pass 1's lingering encoder"
    );

    // Drain 2: continue Pass 2 on the right half (reopens the encoder mid-pass) and present.
    rig.exec_cmds(&[
        Cmd::SetViewports {
            viewports: List::Slice(&right_vp),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vb_blue),
        },
        DRAW,
        Cmd::EndPass,
        PRESENT,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let pixels = rig.frames.pop().expect("presented").pixels;
    let px = |x: u32, y: u32| {
        let i = ((y * SIZE + x) * 4) as usize;
        [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
    };
    for y in 0..SIZE {
        for x in 0..SIZE / 2 {
            assert_eq!(
                px(x, y),
                [0, 0, 255, 255],
                "left-half pixel ({x},{y}) from Pass 2 before drain must be red"
            );
        }
        for x in SIZE / 2..SIZE {
            assert_eq!(
                px(x, y),
                [255, 0, 0, 255],
                "right-half pixel ({x},{y}) from Pass 2 after reopen must be blue"
            );
        }
    }
}

/// Five unread frames clearing A to green, one frame clearing A to red with the same
/// attachments, then three frames showing A without drawing it again: the default (`exact`)
/// mode keeps the red clear on every read frame; `VMMATE_TBDR_SPEC=1` drops it for good.
#[test]
fn a_colour_drawn_once_after_unread_redraws_is_kept() {
    vmmate_gpulock::gpu_test_guard!();
    static CLEAR_A_RED: [ColorAttachment; 1] = [ColorAttachment {
        rtv: RTV_A,
        load: LoadAction::Clear,
        clear: [1.0, 0.0, 0.0, 1.0],
    }];
    let mode = Mode::parse(std::env::var("VMMATE_TBDR_SPEC").ok().as_deref());
    let run = |mode: Mode, kept: &'static [ColorAttachment; 1]| {
        let mut rig = rig(mode);
        let ones = floats(&[1.0; 4]);
        let mut out = Vec::new();
        for _ in 0..5 {
            let mut cmds: Vec<Any<'_>> = vec![
                Cmd::BeginPass {
                    colors: List::Slice(&CLEAR_A),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::EndPass.into(),
            ];
            cmds.extend(show(&SHOW_B, &ones));
            out.push(presented(&mut rig, &cmds));
        }
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::BeginPass {
                colors: List::Slice(kept),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::EndPass.into(),
        ];
        cmds.extend(show(&SHOW_B, &ones));
        out.push(presented(&mut rig, &cmds));
        for _ in 0..3 {
            let cmds = show(&SHOW_A, &ones);
            out.push(presented(&mut rig, &cmds));
        }
        (out, rig.exec.tbdr_spec_stats())
    };
    let (got, s) = run(mode, &CLEAR_A_RED);
    let (off, _) = run(Mode::Off, &CLEAR_A_RED);
    let (stale, _) = run(Mode::Off, &CLEAR_A);
    for (i, (a, b)) in got.iter().zip(&off).enumerate() {
        assert_eq!(a.pixels, b.pixels, "frame {i}");
    }
    for i in 6..9 {
        assert_ne!(
            got[i].pixels, stale[i].pixels,
            "frame {i} matches stale green"
        );
    }
    assert_eq!((s.spec_stores, s.memoryless, s.misses), (0, 0, 0), "{s:?}");
}

/// Five unread depth-only frames clearing a sampled `R32_TYPELESS` depth texture to 0.25, one
/// frame clearing it to 0.75, then three frames showing it through its SRV without another
/// pass on it: the default (`exact`) mode keeps 0.75 on every read frame; `VMMATE_TBDR_SPEC=1`
/// drops it for good.
#[test]
fn a_depth_drawn_once_after_unread_redraws_is_kept() {
    vmmate_gpulock::gpu_test_guard!();
    const DEPTH_TEX: u32 = 130;
    const DEPTH_DSV: u32 = 131;
    const DEPTH_SRV: u32 = 132;
    static SHOW_DEPTH: [u32; 1] = [DEPTH_SRV];
    let mode = Mode::parse(std::env::var("VMMATE_TBDR_SPEC").ok().as_deref());
    let run = |mode: Mode, kept_depth: f32| {
        let mut rig = rig(mode);
        rig.exec_cmds(&[
            Cmd::CreateTexture2D {
                id: DEPTH_TEX,
                desc: Texture2DDesc {
                    mip_levels: 1,
                    bind_flags: 0x40 | 0x8,
                    ..tex_desc(39, 4, 4)
                },
                row_pitch: 0,
                init: Data::None,
            },
            Cmd::CreateView {
                id: DEPTH_DSV,
                kind: ViewKind::DepthStencil,
                desc: ViewDesc {
                    resource: DEPTH_TEX,
                    format: 40,
                    dimension: 3,
                    ..Default::default()
                },
            },
            Cmd::CreateView {
                id: DEPTH_SRV,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: DEPTH_TEX,
                    format: 41,
                    dimension: 4,
                    mip_levels: 1,
                    ..Default::default()
                },
            },
        ]);
        assert_eq!(rig.take_errors(), vec![]);
        let ones = floats(&[1.0; 4]);
        let depth_att = |clear_depth: f32| DepthAttachment {
            dsv: DEPTH_DSV,
            depth_load: 1,
            clear_depth,
            stencil_load: 0,
            clear_stencil: 0,
        };
        let mut out = Vec::new();
        for _ in 0..5 {
            let mut cmds: Vec<Any<'_>> = vec![
                Cmd::BeginPass {
                    colors: List::Slice(&[]),
                    depth: depth_att(0.25),
                }
                .into(),
                Cmd::EndPass.into(),
            ];
            cmds.extend(show(&SHOW_B, &ones));
            out.push(presented(&mut rig, &cmds));
        }
        let mut cmds: Vec<Any<'_>> = vec![
            Cmd::BeginPass {
                colors: List::Slice(&[]),
                depth: depth_att(kept_depth),
            }
            .into(),
            Cmd::EndPass.into(),
        ];
        cmds.extend(show(&SHOW_B, &ones));
        out.push(presented(&mut rig, &cmds));
        for _ in 0..3 {
            let cmds = show(&SHOW_DEPTH, &ones);
            out.push(presented(&mut rig, &cmds));
        }
        (out, rig.exec.tbdr_spec_stats())
    };
    let (got, s) = run(mode, 0.75);
    let (off, _) = run(Mode::Off, 0.75);
    let (stale, _) = run(Mode::Off, 0.25);
    for (i, (a, b)) in got.iter().zip(&off).enumerate() {
        assert_eq!(a.pixels, b.pixels, "frame {i}");
    }
    for i in 6..9 {
        assert_ne!(
            got[i].pixels, stale[i].pixels,
            "frame {i} matches stale depth"
        );
    }
    assert_eq!((s.spec_stores, s.memoryless, s.misses), (0, 0, 0), "{s:?}");
}
