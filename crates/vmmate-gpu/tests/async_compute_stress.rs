//! The async compute stress arm (BET-GPU memo section 6; docs/designs/d3d12-async-compute.md
//! section 4.5): `VMMATE_D3D12_ASYNC_COMPUTE=force` commits every compute segment and the direct work
//! before it at once, so unfenced work of the two queues overlaps as much as it can. Under it the
//! two orderings the memo names must hold: a descriptor heap record rewritten between two
//! dispatches that read it (after the first one's fence, as D3D12 requires), and a UAV texture one
//! dispatch writes and the next reads (on lane 1, then across the lanes behind the app's fences,
//! both ways, rounds back to back with no CPU wait). Every output is checked exactly, and each
//! test has a single-queue control: the same stream without lane records.
//! Every test here sets the switch before its executor exists (this binary only).
#![cfg(target_os = "macos")]
mod common;

use common::*;
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List, hello_flags};

const CS: u32 = 10;
const T0: u32 = 20; // red, green, blue 1x1 textures and their SRVs at T0 + 10..
const RAW: u32 = 40;
const SRV_RAW: u32 = 41;
const ST: u32 = 42;
const SRV_ST: u32 = 43;
const TY: u32 = 44;
const SRV_TY: u32 = 45;
const SMP: u32 = 50;
/// UAV textures A, B, C (scratch) at TEX.., their SRVs at TEX + 10.., their UAVs at TEX + 20..
const TEX: u32 = 60;
/// Output buffers and their UAVs (one per output slot).
const OUT: u32 = 100;
const UAV_OUT: u32 = 200;
const HEAP: u32 = 900;
const SHEAP: u32 = 901;
const OFF: u64 = 1 << 20;

const RED: u32 = 0xff00_00ff;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xffff_0000;
const COLORS: [u32; 3] = [RED, GREEN, BLUE];

/// Heap records: textures from 3 (3-5 red/green/blue, 6-7 texture A, 8-9 texture B; `ti` counts
/// from 3, so ti 3 reads texture A and ti 5 texture B), buffers at
/// 10-12, output buffers (`outs[oi]`) from 30, output textures (`outt[oi]`) from 80, samplers
/// of the sampler heap from 2.
const BASES: [u32; 7] = [3, 10, 11, 12, 30, 80, 2];
/// Output slots (`oi`) per test.
const SLOTS: u32 = 48;

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/bindless/bindless-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// Spaces 1-6 are heap tables 0-5, samplers of space 1 table 6; cb0 at slot 0 (as tests/bindless.rs).
fn map() -> Vec<Entry> {
    let heap = |class, space, t| Entry {
        class,
        space,
        lower: 0,
        count: u32::MAX,
        slot: HEAP_TABLE | t,
    };
    vec![
        heap(0, 1, 0),
        heap(0, 2, 1),
        heap(0, 3, 2),
        heap(0, 4, 3),
        heap(1, 5, 4),
        heap(1, 6, 5),
        heap(3, 1, 6),
        Entry {
            class: 2,
            space: 0,
            lower: 0,
            count: 1,
            slot: 0,
        },
    ]
}

fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|w| w.to_le_bytes()).collect()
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

fn buffer_srv(id: u32, resource: u32, format: u32, count: u32) -> Any<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            format,
            dimension: 11, // BUFFEREX
            mip: 0,
            mip_levels: count,
            ..Default::default()
        },
    }
    .into()
}

fn texel(id: u32, rgba: u32, uav: bool) -> Any<'static> {
    let bytes: &'static [u8] = Box::leak(Box::new(rgba.to_le_bytes()));
    Cmd::CreateTexture2D {
        id,
        desc: Texture2DDesc {
            bind_flags: if uav { 0x8 | 0x80 } else { 0x8 },
            ..tex_desc(DXGI_R8G8B8A8_UNORM, 1, 1)
        },
        row_pitch: 4,
        init: Data::Inline(bytes),
    }
    .into()
}

fn tex_srv(id: u32, resource: u32) -> Any<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            dimension: 4, // TEXTURE2D
            mip_levels: 1,
            ..Default::default()
        },
    }
    .into()
}

fn uav(
    id: u32,
    resource: u32,
    format: u32,
    dimension: u32,
    count: u32,
    flags: u32,
) -> Any<'static> {
    Ext::CreateUnorderedAccessView {
        id,
        desc: UavDesc {
            resource,
            format,
            dimension,
            mip: 0,
            first: 0,
            count,
            flags,
        },
    }
    .into()
}

fn heap_write<'a>(first: u32, w: &'a [u32]) -> Any<'a> {
    Ext::HeapWrite {
        heap: HEAP,
        first,
        entries: List::Slice(w),
    }
    .into()
}

fn lane(l: u8) -> Any<'static> {
    Ext::QueueLane { lane: l }.into()
}

/// The bindless scene of tests/bindless.rs with three UAV textures (A, B, C), SLOTS output
/// buffers, and the stress arm on.
fn rig() -> Rig {
    // SAFETY: every test of this binary sets the same value before it makes an executor; no
    // test reads another variable concurrently.
    unsafe { std::env::set_var("VMMATE_D3D12_ASYNC_COMPUTE", "force") };
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    assert!(
        rig.exec.gpu_hello().flags & hello_flags::ASYNC_COMPUTE != 0,
        "lanes on: a second queue, an event and the bounded event wait"
    );
    let cs = attach(&cso("cs"), &map()).unwrap();
    let raw = words(&(100..116).collect::<Vec<u32>>());
    let st = words(&(0..4).flat_map(|i| [i, 10 * i]).collect::<Vec<u32>>());
    let ty = words(
        &(0..4)
            .flat_map(|i| [(1.5f32 + i as f32).to_bits(), 0, 0, 0])
            .collect::<Vec<u32>>(),
    );
    let zeros = [0u8; 64];
    let mut cmds: Vec<Any<'_>> = vec![
        Cmd::CreateShader {
            id: CS,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }
        .into(),
        buffer(RAW, &raw, 8, 0),
        buffer_srv(SRV_RAW, RAW, 39, 16), // R32_TYPELESS
        buffer(ST, &st, 8, 8),
        buffer_srv(SRV_ST, ST, 0, 4),
        buffer(TY, &ty, 8, 0),
        buffer_srv(SRV_TY, TY, DXGI_R32G32B32A32_FLOAT, 4),
        Cmd::CreateSampler {
            id: SMP,
            desc: sampler_desc(0, 3), // point, clamp
        }
        .into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 128,
            samplers: false,
        }
        .into(),
        Ext::DescriptorHeap {
            id: SHEAP,
            count: 8,
            samplers: true,
        }
        .into(),
    ];
    for (i, c) in COLORS.into_iter().enumerate() {
        let i = i as u32;
        cmds.push(texel(T0 + i, c, false));
        cmds.push(tex_srv(T0 + 10 + i, T0 + i));
    }
    for i in 0..3 {
        cmds.push(texel(TEX + i, 0, true));
        cmds.push(tex_srv(TEX + 10 + i, TEX + i));
        cmds.push(uav(TEX + 20 + i, TEX + i, DXGI_R8G8B8A8_UNORM, 4, 1, 0));
    }
    for k in 0..SLOTS {
        cmds.push(buffer(OUT + k, &zeros, 0x80, 0));
        cmds.push(uav(UAV_OUT + k, OUT + k, 39, 1, 16, 1)); // RAW
    }
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    use heap_record::*;
    let mut recs: Vec<(u32, u32, [u32; 4])> = vec![
        (HEAP, 3, [SRV, T0 + 10, 0, 0]),
        (HEAP, 4, [SRV, T0 + 11, 0, 0]),
        (HEAP, 5, [SRV, T0 + 12, 0, 0]),
        (HEAP, 6, [SRV, TEX + 10, 0, 0]),
        (HEAP, 7, [SRV, TEX + 10, 0, 0]),
        (HEAP, 8, [SRV, TEX + 11, 0, 0]),
        (HEAP, 9, [SRV, TEX + 11, 0, 0]),
        (HEAP, 10, [SRV, SRV_RAW, 0, 0]),
        (HEAP, 11, [SRV, SRV_ST, 0, 0]),
        (HEAP, 12, [SRV, SRV_TY, 0, 0]),
        (SHEAP, 2, [SAMPLER, SMP, 0, 0]),
    ];
    for k in 0..SLOTS {
        recs.push((HEAP, BASES[4] + k, [UAV, UAV_OUT + k, 0, 0]));
        // outt[k]: texture A, B or C by the slot's place in its round of three
        recs.push((HEAP, BASES[5] + k, [UAV, TEX + 20 + k % 3, 0, 0]));
    }
    let cmds: Vec<Any<'_>> = recs
        .iter()
        .map(|(h, first, r)| {
            Ext::HeapWrite {
                heap: *h,
                first: *first,
                entries: List::Slice(r),
            }
            .into()
        })
        .collect();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// One dispatch (4 threads) with cb0 = (ti, 0, 0, oi): thread i writes outs[oi] words 4i..4i+4
/// from tex[ti + (i & 1)] and the buffers; thread 0 also writes its texel to outt[oi].
fn dispatch(cb: &[u8]) -> [Any<'_>; 4] {
    [
        Ext::SetComputeShader { shader: CS }.into(),
        Ext::HeapTables {
            stage: ShaderStage::Compute,
            res: HEAP,
            smp: SHEAP,
            bases: List::Slice(&BASES),
        }
        .into(),
        Cmd::SetConstantBytes {
            stage: ShaderStage::Compute,
            slot: 0,
            bytes: cb,
        }
        .into(),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]
}

fn cb(ti: u32, oi: u32) -> Vec<u8> {
    words(&[ti, 0, 0, oi])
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
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.p.completed_fence(), fence);
    rig.heap[range]
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// The 16 words a dispatch writes when its even threads read colour `c0` and its odd ones `c1`.
fn expect(c0: u32, c1: u32) -> Vec<u32> {
    (0..4u32)
        .flat_map(|i| {
            [
                if i & 1 == 0 { c0 } else { c1 },
                100 + i,
                11 * i,
                (1.5f32 + i as f32).to_bits(),
            ]
        })
        .collect()
}

/// A segment that encoded work is committed when it ends, with lane 0 idle and no LaneSignal
/// (with the switch at 1 it rides the next commit), and the direct work before a segment is
/// committed when the segment starts.
#[test]
fn force_commits_every_segment_and_the_direct_work_before_it() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let c = cb(0, 0);
    let before = rig.stats();
    let mut cmds: Vec<Any<'_>> = Vec::from(dispatch(&c));
    cmds.push(lane(1));
    cmds.extend(dispatch(&c));
    cmds.push(lane(0));
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!(s.lane_segments - before.lane_segments, 1);
    assert_eq!(
        s.lane_cbs - before.lane_cbs,
        1,
        "the segment is committed at its end: {s:?}"
    );
    assert_eq!(readback(&mut rig, OUT, 64), expect(RED, GREEN));
    assert_eq!(rig.stats().lane_errors, 0);
}

/// Signals fence `v` and drains until it completes, as a producer waiting on it does (an empty
/// drain waits for it; 5 s at most).
fn wait_fence(rig: &mut Rig, v: u64) {
    rig.exec_cmds(&[Cmd::Fence { value: v }]);
    let end = Instant::now() + Duration::from_secs(5);
    while rig.p.completed_fence() < v {
        assert!(Instant::now() < end, "fence {v} not completed");
        rig.run();
    }
}

/// Memo section 6 (2), first half: a heap record rewritten between two dispatches that read it.
/// D3D12 lets an app rewrite a descriptor only once the GPU work reading it finished (its fence),
/// and the executor applies HeapWrite records on the CPU in stream order; so the property under
/// lanes is that a fence after lane-1 work completes only once that work did. Each step writes a
/// colour into record 3, dispatches a read of it into its own output and waits for the fence (on
/// lane 1 behind a LaneSignal, as a compute queue's Signal sends it); two steps a round, 16
/// rounds. Every dispatch must have read the colour written just before it. `lanes`: every step
/// is a lane-1 segment (else the single-queue control).
fn heap_rewrite_rounds(lanes: bool) {
    let mut rig = rig();
    const ROUNDS: u32 = 16;
    let mut fence = rig.p.completed_fence();
    let mut point = 0u64;
    for r in 0..ROUNDS {
        for k in 0..2 {
            let rec = [heap_record::SRV, T0 + 10 + (r + k) % 3, 0, 0];
            let c = cb(0, 2 * r + k);
            let mut cmds: Vec<Any<'_>> = Vec::new();
            if lanes {
                cmds.push(lane(1));
            }
            cmds.push(heap_write(3, &rec));
            cmds.extend(dispatch(&c));
            if lanes {
                point += 1;
                cmds.push(Ext::LaneSignal { lane: 1, point }.into());
                cmds.push(lane(0));
            }
            rig.exec_cmds(&cmds);
            assert_eq!(rig.take_errors(), vec![]);
            fence += 1;
            wait_fence(&mut rig, fence);
        }
    }
    for r in 0..ROUNDS {
        for k in 0..2 {
            let colour = COLORS[((r + k) % 3) as usize];
            assert_eq!(
                readback(&mut rig, OUT + 2 * r + k, 64),
                expect(colour, GREEN),
                "round {r}, step {k} (lanes {lanes})"
            );
        }
    }
    let s = rig.stats();
    let segments = if lanes { 2 * u64::from(ROUNDS) } else { 0 };
    assert_eq!(s.lane_segments, segments, "{s:?}");
    assert!(s.lane_cbs >= segments, "{s:?}");
    assert_eq!(s.lane_errors, 0);
}

#[test]
fn force_keeps_a_heap_rewrite_after_a_lane_one_fence_in_order() {
    vmmate_gpulock::gpu_test_guard!();
    heap_rewrite_rounds(true);
}

#[test]
fn a_heap_rewrite_after_a_fence_stays_in_order_on_one_queue() {
    vmmate_gpulock::gpu_test_guard!();
    heap_rewrite_rounds(false);
}

/// Memo section 6 (2), second half: a UAV texture written by one dispatch and read by the next.
/// Each round: A writes texture A (red or green), B reads it and writes texture B, C reads
/// texture B. `lanes`: A and B on lane 1, LaneSignal; lane 0 waits and runs C, LaneSignal on lane
/// 0, and the next round's lane-1 segment waits for it before B writes texture B again (C's read
/// must come first). Else the single-queue control. 16 rounds back to back, every output checked
/// after.
fn texture_rounds(lanes: bool) {
    let mut rig = rig();
    const ROUNDS: u32 = 16;
    let cbs: Vec<[Vec<u8>; 3]> = (0..ROUNDS)
        .map(|r| [cb(r % 2, 3 * r), cb(3, 3 * r + 1), cb(5, 3 * r + 2)])
        .collect();
    let mut cmds: Vec<Any<'_>> = Vec::new();
    for (r, [a, b, c]) in cbs.iter().enumerate() {
        let point = r as u64 + 1;
        if lanes {
            cmds.push(lane(1));
            if r > 0 {
                cmds.push(
                    Ext::LaneWait {
                        lane: 1,
                        on: 0,
                        point: point - 1,
                    }
                    .into(),
                );
            }
        }
        cmds.extend(dispatch(a));
        cmds.extend(dispatch(b));
        if lanes {
            cmds.push(Ext::LaneSignal { lane: 1, point }.into());
            cmds.push(lane(0));
            cmds.push(
                Ext::LaneWait {
                    lane: 0,
                    on: 1,
                    point,
                }
                .into(),
            );
        }
        cmds.extend(dispatch(c));
        if lanes {
            cmds.push(Ext::LaneSignal { lane: 0, point }.into());
        }
    }
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    for r in 0..ROUNDS {
        let x = COLORS[(r % 2) as usize];
        let odd = COLORS[(r % 2 + 1) as usize];
        let at = |what| format!("round {r}: {what} (lanes {lanes})");
        assert_eq!(
            readback(&mut rig, OUT + 3 * r, 64),
            expect(x, odd),
            "{}",
            at("A")
        );
        assert_eq!(
            readback(&mut rig, OUT + 3 * r + 1, 64),
            expect(x, x),
            "{}",
            at("B read A's write")
        );
        assert_eq!(
            readback(&mut rig, OUT + 3 * r + 2, 64),
            expect(x, x),
            "{}",
            at("C read B's write")
        );
    }
    let s = rig.stats();
    let waits = if lanes { 2 * u64::from(ROUNDS) - 1 } else { 0 };
    assert_eq!(s.lane_waits, waits, "{s:?}");
    assert_eq!(s.lane_errors, 0);
}

#[test]
fn force_keeps_a_uav_texture_write_then_read_in_order_on_and_across_lanes() {
    vmmate_gpulock::gpu_test_guard!();
    texture_rounds(true);
}

#[test]
fn a_uav_texture_write_then_read_stays_in_order_on_one_queue() {
    vmmate_gpulock::gpu_test_guard!();
    texture_rounds(false);
}
