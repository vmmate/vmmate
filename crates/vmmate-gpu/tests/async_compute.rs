//! Async compute lanes on the GPU (docs/designs/d3d12-async-compute.md):
//! `VMMATE_D3D12_ASYNC_COMPUTE=1` runs `Ext::QueueLane` segments on a second Metal queue, ordered
//! with the first only by `Ext::LaneSignal` / `Ext::LaneWait` (bounded shared-event waits).
//! Every test here turns the switch on before its executor exists (this binary only).
//!
//! Written on a cloud lane with no Mac: never run there (Mac pass of the AQ1 block).
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use shaders::probe::{dcl_raw, dcl_thread_group, dcl_uav_raw};
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpucmd::asyncq::LANE_EAGER;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List, hello_flags};

const OFF: u64 = 64 << 20;
const R32_TYPELESS: u32 = 39;
const BIND_SRV: u32 = 8;
const BIND_UAV: u32 = 0x80;

fn rig() -> Rig {
    // SAFETY: every test of this binary sets the same value before it makes an executor; no
    // test reads another variable concurrently.
    unsafe { std::env::set_var("VMMATE_D3D12_ASYNC_COMPUTE", "1") };
    let mut rig = Rig::new();
    rig.heap = vec![0; 128 << 20];
    assert!(
        rig.exec.gpu_hello().flags & hello_flags::ASYNC_COMPUTE != 0,
        "lanes on: a second queue, an event and the bounded event wait"
    );
    rig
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

fn big_buffer(rig: &mut Rig, id: u32, init: &[u8]) {
    rig.heap[..init.len()].copy_from_slice(init);
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: init.len() as u32,
            bind_flags: BIND_SRV | BIND_UAV,
            ..Default::default()
        },
        init: Data::Heap {
            offset: 0,
            len: init.len() as u64,
        },
    }]);
}

fn readback(rig: &mut Rig, resource: u32, len: u64) -> Vec<u32> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![], "readback of {resource}");
    // AQ1-M3FENCE: a readback whose data the GPU already finished does not sync, so a lane-0
    // buffer still in flight (a demoted segment's wait) can leave the fence pending
    drain_fences(rig, fence);
    to_words(&rig.heap[range])
}

fn srv(id: u32, resource: u32, count: u32) -> Any<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            format: R32_TYPELESS,
            dimension: 11,
            mip: 0,
            mip_levels: count,
            ..Default::default()
        },
    }
    .into()
}

fn uav(id: u32, resource: u32, count: u32) -> Any<'static> {
    Ext::CreateUnorderedAccessView {
        id,
        desc: UavDesc {
            resource,
            format: R32_TYPELESS,
            dimension: 1,
            mip: 0,
            first: 0,
            count,
            flags: 1,
        },
    }
    .into()
}

/// cs_5_0, 64-thread groups: u0 word i = t0 word i + `add`.
fn copy_words(add: u32) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    shaders::temps(&mut a, 3);
    dcl_thread_group(&mut a, 64, 1, 1);
    dcl_raw(&mut a, 0);
    dcl_uav_raw(&mut a, 0);
    let tid = Opnd::src(reg::INPUT_THREAD_ID, &[], "x");
    let x = |i| Opnd::sel1(reg::TEMP, &[i], "x");
    a.ins("ishl", &[r(0, "x"), tid, Opnd::imm1(2)])
        .ins("ld_raw", &[r(1, "x"), x(0), t(0, "xxxx")])
        .ins("iadd", &[r(1, "x"), x(1), Opnd::imm1(add)])
        .ins("store_raw", &[u(0, "x"), x(0), x(1)]);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

/// A dispatch of shader `cs` reading view `src`, writing view `dst`, `n` words.
fn pass<'a>(cs: u32, src: &'a [u32], dst: &'a [u32], n: u32) -> [Any<'a>; 4] {
    [
        Ext::SetComputeShader { shader: cs }.into(),
        Cmd::SetShaderResources {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(src),
        }
        .into(),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(dst),
            counts: List::Slice(&[]),
        }
        .into(),
        Ext::Dispatch {
            x: n / 64,
            y: 1,
            z: 1,
        }
        .into(),
    ]
}

/// Buffers 1 (src), 2 (mid), 3 (dst) of `n` words, views 10/11 (src SRV, mid UAV), 12/13
/// (mid SRV, dst UAV), shaders 20 (+1) and 21 (+2).
fn setup(rig: &mut Rig, n: u32) -> Vec<u32> {
    let src: Vec<u32> = (0..n).map(|i| i.wrapping_mul(2_654_435_761)).collect();
    big_buffer(rig, 1, &words(&src));
    big_buffer(rig, 2, &vec![0; n as usize * 4]);
    big_buffer(rig, 3, &vec![0; n as usize * 4]);
    let (add1, add2) = (copy_words(1), copy_words(2));
    rig.exec_cmds(&[
        srv(10, 1, n),
        uav(11, 2, n),
        srv(12, 2, n),
        uav(13, 3, n),
        Cmd::CreateShader {
            id: 20,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&add1),
        }
        .into(),
        Cmd::CreateShader {
            id: 21,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&add2),
        }
        .into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    src
}

fn lane(l: u8) -> Any<'static> {
    Ext::QueueLane { lane: l }.into()
}

/// M1: lane 1 writes mid, signals; lane 0 waits and reads mid into dst. Exact, 100 rounds.
#[test]
fn a_lane_wait_orders_the_direct_queue_after_compute() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const N: u32 = 256 * 1024;
    let src = setup(&mut rig, N);
    for round in 1..=100u64 {
        let mut cmds: Vec<Any<'_>> = vec![lane(1)];
        cmds.extend(pass(20, &[10], &[11], N));
        cmds.push(
            Ext::LaneSignal {
                lane: 1,
                point: round,
            }
            .into(),
        );
        cmds.push(lane(0));
        cmds.push(
            Ext::LaneWait {
                lane: 0,
                on: 1,
                point: round,
            }
            .into(),
        );
        cmds.extend(pass(21, &[12], &[13], N));
        cmds.push(
            Cmd::SetShaderResources {
                stage: ShaderStage::Compute,
                start_slot: 0,
                views: List::Slice(&[0]),
            }
            .into(),
        );
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![], "round {round}");
        if round % 10 == 0 {
            let got = readback(&mut rig, 3, u64::from(N) * 4);
            for (i, w) in got.iter().enumerate() {
                assert_eq!(*w, src[i].wrapping_add(3), "round {round}, word {i}");
            }
        }
    }
    let s = rig.stats();
    assert_eq!(
        (s.lane_segments, s.lane_signals, s.lane_waits),
        (100, 100, 100)
    );
    assert!(s.lane_cbs >= 100, "{s:?}");
    assert_eq!(s.lane_errors, 0);
}

/// M2: independent long dispatches on the two lanes overlap on the GPU (and Metal does not
/// serialise them across queues). The figure is printed for the block's report.
#[test]
fn independent_lanes_overlap_on_the_gpu() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // the most 64-thread groups one dispatch dimension takes (65535)
    const N: u32 = 65_535 * 64;
    setup(&mut rig, N);
    // AQ1-M2FLAKE: about 1 run in 5 the two queues happen not to overlap in 20 rounds (lane-1
    // GPU time 9-12 ms); up to 3 attempts of 20 rounds before the test fails
    for attempt in 0..3 {
        let base = rig.p.completed_fence();
        for round in 0..20u32 {
            let mut cmds: Vec<Any<'_>> = vec![lane(1 | LANE_EAGER)];
            cmds.extend(pass(20, &[10], &[11], N));
            cmds.push(lane(0));
            cmds.extend(pass(21, &[10], &[13], N));
            cmds.push(
                Cmd::Fence {
                    value: base + u64::from(round) + 1,
                }
                .into(),
            );
            rig.exec_cmds(&cmds);
            assert_eq!(rig.take_errors(), vec![], "attempt {attempt} round {round}");
        }
        // the rounds' fences complete on their own: drained until the last one did (the
        // readback signals the next value)
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while rig.p.completed_fence() < base + 20 {
            assert!(
                std::time::Instant::now() < end,
                "round fences not completed"
            );
            rig.run();
        }
        let _ = readback(&mut rig, 3, u64::from(N) * 4);
        if rig.stats().lane_overlap_us > 0 {
            break;
        }
    }
    let s = rig.stats();
    eprintln!(
        "async compute overlap: lane-1 GPU {} us, overlapped {} us over the attempts' rounds",
        s.lane_gpu_us, s.lane_overlap_us
    );
    assert!(s.lane_gpu_us > 0, "{s:?}");
    assert!(
        s.lane_overlap_us > 0,
        "the two queues never ran at once: {s:?}"
    );
}

/// M3: a record lane 1 cannot run (a readback) inside a compute segment: the segment goes on on
/// lane 0 after lane 1's work, in order.
#[test]
fn a_readback_inside_a_compute_segment_keeps_the_queue_order() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const N: u32 = 64 * 1024;
    let src = setup(&mut rig, N);
    let mut cmds: Vec<Any<'_>> = vec![lane(1)];
    cmds.extend(pass(20, &[10], &[11], N));
    rig.exec_cmds(&cmds);
    // the readback demotes the rest of the segment
    let mid = readback(&mut rig, 2, u64::from(N) * 4);
    let mut cmds: Vec<Any<'_>> = pass(21, &[12], &[13], N).into();
    cmds.push(lane(0));
    rig.exec_cmds(&cmds);
    let dst = readback(&mut rig, 3, u64::from(N) * 4);
    for i in 0..N as usize {
        assert_eq!(mid[i], src[i].wrapping_add(1), "mid word {i}");
        assert_eq!(dst[i], src[i].wrapping_add(3), "dst word {i}");
    }
    let s = rig.stats();
    assert!(s.lane_demotions >= 1, "{s:?}");
    assert_eq!(s.lane_errors, 0);
}

/// M5: lane 0 writes what lane 1 wrote with no fence between: counted, nothing added.
#[test]
fn unfenced_cross_lane_access_is_counted() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const N: u32 = 4096;
    setup(&mut rig, N);
    let mut cmds: Vec<Any<'_>> = vec![lane(1)];
    cmds.extend(pass(20, &[10], &[11], N));
    cmds.push(lane(0));
    cmds.extend(pass(21, &[10], &[11], N));
    rig.exec_cmds(&cmds);
    let _ = readback(&mut rig, 2, u64::from(N) * 4);
    let s = rig.stats();
    assert!(s.lane_hazards >= 1, "{s:?}");
    assert_eq!((s.lane_waits, s.lane_errors), (0, 0));
}

const ARGS: u32 = 40;
const ARGS_SRC: u32 = 42;
const ZERO: u32 = 43;
/// Clear (0, 0, 1, 1) as [`Presented::px`] returns it (BGRA).
const CLEAR: [u8; 4] = [255, 0, 0, 255];

/// The canned scene (common's `scene`) on a lanes executor.
fn lane_scene() -> Rig {
    let mut rig = rig();
    let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
    let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// One frame of the canned scene drawing `draw`, presented (pixel shader cb0 `ps`).
fn frame(rig: &mut Rig, ps: &[f32; 4], draw: Any<'_>) -> Presented {
    let cb = floats(ps);
    rig.push(&[Cmd::BeginPass {
        colors: List::Slice(&COLORS),
        depth: DepthAttachment::default(),
    }]);
    rig.push(&[
        Cmd::SetState { state: state() },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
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
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cb,
        },
    ]);
    rig.push(&[draw]);
    rig.push(&[
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 1,
            flags: 0,
        },
    ]);
    rig.run();
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().expect("presented")
}

/// M6: lane 1 writes an indirect draw's arguments, lane 0 waits for it and
/// draws them. The draw's validation kernel must not be hoisted into the prologue ahead of the
/// wait (it would read the zeroed arguments and draw nothing). Lane 0 zeroes them again, and the
/// next round's lane 1 waits for that (a lane-0 point: the chain).
#[test]
fn an_indirect_draw_after_a_lane_wait_reads_what_lane_one_wrote() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = lane_scene();
    let mut src = vec![0u32; 64];
    src[..4].copy_from_slice(&[2, 0, u32::MAX, u32::MAX]); // +1: 3 vertices, 1 instance, 0, 0
    big_buffer(&mut rig, ARGS_SRC, &words(&src));
    big_buffer(&mut rig, ZERO, &[0; 256]);
    big_buffer(&mut rig, ARGS, &[0; 256]);
    let add1 = copy_words(1);
    rig.exec_cmds(&[
        srv(50, ARGS_SRC, 64),
        uav(51, ARGS, 64),
        Cmd::CreateShader {
            id: 20,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&add1),
        }
        .into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    for round in 1..=20u64 {
        let mut cmds: Vec<Any<'_>> = vec![lane(1)];
        if round > 1 {
            cmds.push(
                Ext::LaneWait {
                    lane: 1,
                    on: 0,
                    point: round - 1,
                }
                .into(),
            );
        }
        cmds.extend(pass(20, &[50], &[51], 64));
        cmds.push(
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: 0,
                views: List::Slice(&[0]),
                counts: List::Slice(&[]),
            }
            .into(),
        );
        cmds.push(
            Ext::LaneSignal {
                lane: 1,
                point: round,
            }
            .into(),
        );
        cmds.push(lane(0));
        cmds.push(
            Ext::LaneWait {
                lane: 0,
                on: 1,
                point: round,
            }
            .into(),
        );
        rig.push(&cmds);
        let f = frame(
            &mut rig,
            &[0.4, 0.0, -0.3, 0.0],
            Ext::DrawIndirect {
                buffer: ARGS,
                offset: 0,
            }
            .into(),
        );
        assert_ne!(
            f.px(8, 8),
            CLEAR,
            "round {round}: the draw read stale arguments"
        );
        rig.exec_cmds(&[
            Any::from(Ext::CopyResource {
                dst: ARGS,
                src: ZERO,
            }),
            Ext::LaneSignal {
                lane: 0,
                point: round,
            }
            .into(),
        ]);
        assert_eq!(rig.take_errors(), vec![], "round {round}");
    }
    let s = rig.stats();
    assert_eq!(s.indirect_gpu, 20, "{s:?}");
    assert_eq!(s.lane_errors, 0, "{s:?}");
}

const BIG: u32 = 1024;
const TEX_S: u32 = 44;
const TEX_T: u32 = 45;

/// A whole RGBA8 `BIG` x `BIG` texture read back.
fn tex_readback(rig: &mut Rig, resource: u32) -> Vec<u8> {
    let len = u64::from(BIG * BIG * 4);
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Any::from(Ext::Readback {
        resource,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: BIG * 4,
        depth_pitch: 0,
    })]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![], "readback of {resource}");
    // (AQ1-M3FENCE, see `readback`)
    drain_fences(rig, fence);
    rig.heap[range].to_vec()
}

/// The pixel shader's cb0 in [`pass_with_upload`] (black).
static PS_CB: [u8; 16] = [0; 16];

/// A pass on the canned target that draws once and uploads `fill` into texture T (not
/// referenced by the batch: hoistable while the encoder is open).
fn pass_with_upload(fill: u8) -> Vec<Any<'static>> {
    let len = (BIG * BIG * 4) as usize;
    vec![
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        }
        .into(),
        Cmd::SetState { state: state() }.into(),
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        }
        .into(),
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        }
        .into(),
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        }
        .into(),
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &PS_CB,
        }
        .into(),
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }
        .into(),
        Cmd::UpdateSubresource {
            id: TEX_T,
            subresource: 0,
            dst_box: None,
            row_pitch: BIG * 4,
            depth_pitch: 0,
            data: Data::Heap {
                offset: u64::from(fill) << 20,
                len: len as u64,
            },
        }
        .into(),
        Cmd::EndPass.into(),
    ]
}

/// M8 (the path HIGH 1 really exposed): lane 1 copies S into texture T, a
/// fence ends the batch, lane 0 waits for lane 1 and uploads into T inside a pass. The upload
/// must not be hoisted into the prologue (it would run before the wait and lose to lane 1's
/// copy): T holds the uploaded bytes and `hoisted_uploads` does not move. A control round
/// without the wait hoists the same upload. AQ1-HOIST: a round whose point lane 1 already passed
/// when the executor reads the LaneWait (`Resolve::Done`, so no GPU wait) may hoist, since the
/// copy is complete; only rounds that encoded a wait (`lane_waits` moved) pin the rule, and the
/// test runs until 10 of them did. T holds the uploaded bytes in every round.
#[test]
fn an_upload_after_a_lane_wait_is_not_hoisted_ahead_of_it() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = lane_scene();
    let len = (BIG * BIG * 4) as usize;
    // heap: S's bytes at 0, uploads of value v at v << 20 (v = 16, 32: 16 and 32 MB in)
    rig.heap[..len].fill(0xaa);
    for v in [16u8, 32] {
        let at = usize::from(v) << 20;
        rig.heap[at..at + len].fill(v);
    }
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: TEX_S,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, BIG, BIG),
            row_pitch: BIG * 4,
            init: Data::Heap {
                offset: 0,
                len: len as u64,
            },
        },
        Cmd::CreateTexture2D {
            id: TEX_T,
            desc: tex_desc(DXGI_R8G8B8A8_UNORM, BIG, BIG),
            row_pitch: 0,
            init: Data::None,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    // control: no lane wait, the upload is hoisted
    let before = rig.stats().hoisted_uploads;
    rig.exec_cmds(&pass_with_upload(16));
    let mut fence: Vec<Any<'_>> = vec![
        Cmd::Fence {
            value: rig.p.completed_fence() + 1,
        }
        .into(),
    ];
    rig.exec_cmds(&fence);
    assert!(rig.stats().hoisted_uploads > before, "control round hoists");
    assert!(tex_readback(&mut rig, TEX_T).iter().all(|&b| b == 16));
    let (mut round, mut waited) = (0u64, 0);
    while waited < 10 {
        round += 1;
        assert!(round <= 40, "only {waited} of {} rounds waited", round - 1);
        let s = rig.stats();
        let (before, waits) = (s.hoisted_uploads, s.lane_waits);
        let mut cmds: Vec<Any<'_>> = vec![
            lane(1),
            Ext::CopyResource {
                dst: TEX_T,
                src: TEX_S,
            }
            .into(),
            Ext::LaneSignal {
                lane: 1,
                point: round,
            }
            .into(),
            lane(0),
        ];
        // the fence ends the batch: T is no longer touched by it
        fence = vec![
            Cmd::Fence {
                value: rig.p.completed_fence() + 1,
            }
            .into(),
        ];
        cmds.extend(fence.iter().cloned());
        cmds.push(
            Ext::LaneWait {
                lane: 0,
                on: 1,
                point: round,
            }
            .into(),
        );
        cmds.extend(pass_with_upload(32));
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![], "round {round}");
        let s = rig.stats();
        if s.lane_waits > waits {
            waited += 1;
            assert_eq!(
                s.hoisted_uploads, before,
                "round {round}: hoisted past the wait"
            );
        }
        let t = tex_readback(&mut rig, TEX_T);
        assert!(
            t.iter().all(|&b| b == 32),
            "round {round}: lane 1's copy landed after the upload"
        );
    }
    assert_eq!(rig.stats().lane_errors, 0);
}

/// Runs the executor until fence `value` completed (fences complete on their own; `readback`
/// signals the next value).
fn drain_fences(rig: &mut Rig, value: u64) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while rig.p.completed_fence() < value {
        assert!(
            std::time::Instant::now() < end,
            "fence {value} not completed"
        );
        rig.run();
    }
}

/// M9: with the switch on, an executor that never gets a lane record (an app
/// without a compute queue, D3D11 included) does no lane bookkeeping: no hazard-map entries per
/// dispatch, no lane-0 timings, no early-buffer watch at fences. The first lane record turns
/// them on.
#[test]
fn lanes_cost_nothing_until_the_first_lane_record() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const N: u32 = 64 * 1024;
    let src = setup(&mut rig, N);
    for round in 1..=10u64 {
        let mut cmds: Vec<Any<'_>> = Vec::new();
        cmds.extend(pass(20, &[10], &[11], N));
        cmds.extend(pass(21, &[12], &[13], N));
        cmds.push(Cmd::Fence { value: round }.into());
        rig.exec_cmds(&cmds);
        assert_eq!(rig.take_errors(), vec![], "round {round}");
    }
    drain_fences(&mut rig, 10);
    let got = readback(&mut rig, 3, u64::from(N) * 4);
    for (i, w) in got.iter().enumerate() {
        assert_eq!(*w, src[i].wrapping_add(3), "word {i}");
    }
    let s = rig.stats();
    assert!(s.dispatches >= 20, "{s:?}");
    assert_eq!(
        (
            s.lane_tracked,
            s.lane_segments,
            s.lane_cbs,
            s.lane_hazards,
            s.lane_overlap_us
        ),
        (0, 0, 0, 0, 0),
        "no lane record, no lane work: {s:?}"
    );
    let mut cmds: Vec<Any<'_>> = vec![lane(1)];
    cmds.extend(pass(20, &[10], &[11], N));
    cmds.push(Ext::LaneSignal { lane: 1, point: 1 }.into());
    cmds.push(lane(0));
    cmds.push(
        Ext::LaneWait {
            lane: 0,
            on: 1,
            point: 1,
        }
        .into(),
    );
    cmds.extend(pass(21, &[12], &[13], N));
    cmds.push(Cmd::Fence { value: 11 }.into());
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    drain_fences(&mut rig, 11);
    let _ = readback(&mut rig, 3, u64::from(N) * 4);
    let s = rig.stats();
    assert_eq!(s.lane_segments, 1, "{s:?}");
    assert!(
        s.lane_tracked >= 3,
        "the first lane record turns the bookkeeping on: {s:?}"
    );
}

/// Pre-linking lane-0 work committed before the first lane record must still be ordered before a
/// lane-1 `LaneWait` when the first `LaneSignal` on lane 0 arrives with nothing newly encoded:
/// `commit()` submits nothing, so `LaneSignal` must commit a link buffer carrying `first` (bounded
/// wait on lane 0's serial, then signal the chain) instead of recording value 0.
#[test]
fn a_direct_lane_signal_orders_pre_linking_work_before_compute() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // Large dispatch (matching M2) chained across passes so lane 0's pre-linking buffer stays in
    // flight well past the LaneSignal / LaneWait sequence.
    const N: u32 = 65_535 * 64;
    let src = setup(&mut rig, N);

    // Warm up shaders 20 and 21 on lane 0 (still before any lane record) so pipeline compilation
    // does not mask the race while lane 0's heavy batch is running.
    let mut warm: Vec<Any<'_>> = Vec::new();
    warm.extend(pass(20, &[10], &[11], 64));
    warm.extend(pass(21, &[10], &[11], 64));
    warm.extend(pass(20, &[12], &[13], 64));
    rig.exec_cmds(&warm);
    assert_eq!(rig.take_errors(), vec![]);

    // Before any lane record: commit heavy lane-0 work writing mid (buffer 2). Earlier passes
    // write src + 1; only the final pass writes src + 2. `exec_cmds` commits the batch, leaving
    // lane 0 idle with the buffer still in flight.
    let mut work: Vec<Any<'_>> = Vec::new();
    for _ in 0..15 {
        work.extend(pass(20, &[10], &[11], N));
    }
    work.extend(pass(21, &[10], &[11], N));
    rig.exec_cmds(&work);
    assert_eq!(rig.take_errors(), vec![]);

    // First lane record: DIRECT LaneSignal while nothing new is encoded on lane 0.
    let cbs_before = rig.stats().command_buffers;
    rig.exec_cmds(&[Ext::LaneSignal { lane: 0, point: 1 }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().command_buffers,
        cbs_before + 1,
        "idle direct LaneSignal with pre-linking work must commit a link buffer"
    );

    // Lane 1 waits on direct point 1, reads mid into dst (+1 -> expects src + 3), then signals
    // lane 0 before the readback.
    let mut cmds: Vec<Any<'_>> = vec![
        lane(1 | LANE_EAGER),
        Ext::LaneWait {
            lane: 1,
            on: 0,
            point: 1,
        }
        .into(),
    ];
    cmds.extend(pass(20, &[12], &[13], N));
    cmds.push(Ext::LaneSignal { lane: 1, point: 1 }.into());
    cmds.push(lane(0));
    cmds.push(
        Ext::LaneWait {
            lane: 0,
            on: 1,
            point: 1,
        }
        .into(),
    );
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);

    let got = readback(&mut rig, 3, u64::from(N) * 4);
    for (i, w) in got.iter().enumerate() {
        assert_eq!(*w, src[i].wrapping_add(3), "word {i}");
    }
    assert_eq!(rig.stats().lane_errors, 0);
}
