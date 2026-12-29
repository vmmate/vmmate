//! Descriptor heaps (protocol 1.19, `dheap`; d3d12.md 12.19-12.20): DXIL shaders with
//! unbounded resource arrays in register spaces (crates/vmmate-dxil/tests/bindless/
//! bindless.hlsl, built by DXC) read textures, raw / structured / typed buffers, samplers and
//! UAVs through heap records with dynamic indices; heap rewrites between dispatches, null and
//! out-of-range records, records outliving the app's resource, and a pixel shader reading a
//! heap texture. Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::slotmap::{Entry, HEAP_TABLE, attach};
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const CS: u32 = 10;
const BVS: u32 = 11;
const BPS: u32 = 12;
const T0: u32 = 20; // red, green, blue 1x1 textures and their SRVs at T0 + 10..
const RAW: u32 = 40;
const SRV_RAW: u32 = 41;
const ST: u32 = 42;
const SRV_ST: u32 = 43;
const TY: u32 = 44;
const SRV_TY: u32 = 45;
const OUT: u32 = 46;
const UAV_OUT: u32 = 47;
const OUTT: u32 = 48;
const UAV_OUTT: u32 = 49;
const SMP: u32 = 50;
const HEAP: u32 = 900;
const SHEAP: u32 = 901;
const OFF: u64 = 1 << 20;

const RED: u32 = 0xff00_00ff;
const GREEN: u32 = 0xff00_ff00;
const BLUE: u32 = 0xffff_0000;

/// Record indices of the canned heap (bases of tables 0-6).
const BASES: [u32; 7] = [3, 10, 11, 12, 20, 21, 2];

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/bindless/bindless-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// Spaces 1-6 are heap tables 0-5, samplers of space 1 table 6; cb0 at slot 0.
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

fn heap_write<'a>(heap: u32, first: u32, w: &'a [u32]) -> Any<'a> {
    Ext::HeapWrite {
        heap,
        first,
        entries: List::Slice(w),
    }
    .into()
}

fn rig() -> Rig {
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    let cs = attach(&cso("cs"), &map()).unwrap();
    let ps = attach(&cso("ps"), &map()).unwrap();
    let vs = cso("vs");
    let raw = words(&(100..116).collect::<Vec<u32>>());
    let st = words(&(0..4).flat_map(|i| [i, 10 * i]).collect::<Vec<u32>>());
    let ty = words(
        &(0..4)
            .flat_map(|i| [(1.5f32 + i as f32).to_bits(), 0, 0, 0])
            .collect::<Vec<u32>>(),
    );
    let zeros = [0u8; 64];
    let cmds: Vec<Any<'_>> = vec![
        Cmd::CreateShader {
            id: CS,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }
        .into(),
        Cmd::CreateShader {
            id: BVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        }
        .into(),
        Cmd::CreateShader {
            id: BPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        }
        .into(),
        texel(T0, RED, false),
        texel(T0 + 1, GREEN, false),
        texel(T0 + 2, BLUE, false),
        tex_srv(T0 + 10, T0),
        tex_srv(T0 + 11, T0 + 1),
        tex_srv(T0 + 12, T0 + 2),
        buffer(RAW, &raw, 8, 0),
        buffer_srv(SRV_RAW, RAW, 39, 16), // R32_TYPELESS
        buffer(ST, &st, 8, 8),
        buffer_srv(SRV_ST, ST, 0, 4),
        buffer(TY, &ty, 8, 0),
        buffer_srv(SRV_TY, TY, DXGI_R32G32B32A32_FLOAT, 4),
        buffer(OUT, &zeros, 0x80, 0),
        Ext::CreateUnorderedAccessView {
            id: UAV_OUT,
            desc: UavDesc {
                resource: OUT,
                format: 39,
                dimension: 1,
                mip: 0,
                first: 0,
                count: 16,
                flags: 1, // RAW
            },
        }
        .into(),
        texel(OUTT, 0, true),
        Ext::CreateUnorderedAccessView {
            id: UAV_OUTT,
            desc: UavDesc {
                resource: OUTT,
                format: DXGI_R8G8B8A8_UNORM,
                dimension: 4, // TEXTURE2D
                mip: 0,
                first: 0,
                count: 1,
                flags: 0,
            },
        }
        .into(),
        Cmd::CreateSampler {
            id: SMP,
            desc: sampler_desc(0, 3), // point, clamp
        }
        .into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 64,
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
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    use heap_record::*;
    let w: Vec<u32> = [
        [SRV, T0 + 10, 0, 0],
        [SRV, T0 + 11, 0, 0],
        [SRV, T0 + 12, 0, 0],
    ]
    .concat();
    let recs: [(u32, u32, [u32; 4]); 6] = [
        (HEAP, 10, [SRV, SRV_RAW, 0, 0]),
        (HEAP, 11, [SRV, SRV_ST, 0, 0]),
        (HEAP, 12, [SRV, SRV_TY, 0, 0]),
        (HEAP, 20, [UAV, UAV_OUT, 0, 0]),
        (HEAP, 21, [UAV, UAV_OUTT, 0, 0]),
        (SHEAP, 2, [SAMPLER, SMP, 0, 0]),
    ];
    let mut cmds = vec![heap_write(HEAP, 3, &w)];
    for (h, first, r) in &recs {
        cmds.push(heap_write(*h, *first, r));
    }
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn tables(stage: ShaderStage) -> Any<'static> {
    Ext::HeapTables {
        stage,
        res: HEAP,
        smp: SHEAP,
        bases: List::Slice(&BASES),
    }
    .into()
}

/// One dispatch with cb0 = (ti, bi, si, oi); the 16 output words.
fn dispatch(rig: &mut Rig, cb: [u32; 4]) -> Vec<u32> {
    let cbw = words(&cb);
    rig.exec_cmds(&[
        Ext::SetComputeShader { shader: CS }.into(),
        tables(ShaderStage::Compute),
        Any::from(Cmd::SetConstantBytes {
            stage: ShaderStage::Compute,
            slot: 0,
            bytes: &cbw,
        }),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    readback(rig, OUT, 64)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn readback(rig: &mut Rig, resource: u32, len: u64) -> Vec<u8> {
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
    rig.heap[range].to_vec()
}

fn expect(colors: [u32; 2]) -> Vec<u32> {
    (0..4u32)
        .flat_map(|i| {
            [
                colors[(i & 1) as usize],
                100 + i,
                11 * i,
                (1.5f32 + i as f32).to_bits(),
            ]
        })
        .collect()
}

#[test]
fn compute_reads_every_record_kind_with_dynamic_indices() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([RED, GREEN]));
    assert_eq!(dispatch(&mut rig, [1, 0, 0, 0]), expect([GREEN, BLUE]));
    // the UAV texture record took thread 0's texel (green)
    assert_eq!(readback(&mut rig, OUTT, 4), GREEN.to_le_bytes());
    let s = rig.stats();
    assert_eq!(s.heap_draws, 2);
    assert_eq!(s.heap_null_records, 0);
}

#[test]
fn heap_rewrites_apply_in_stream_order() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([RED, GREEN]));
    // record 3 (red) becomes blue between the dispatches, with no wait in between
    let w = [heap_record::SRV, T0 + 12, 0, 0];
    rig.exec_cmds(&[heap_write(HEAP, 3, &w)]);
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([BLUE, GREEN]));
}

#[test]
fn null_and_out_of_range_records_read_zeros() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // buffer table index 30: never written (null), 5000: past the heap (clamped to null);
    // textures stay valid (ti 0)
    for bi in [30 - BASES[1], 5000] {
        let out = dispatch(&mut rig, [0, bi, 0, 0]);
        for i in 0..4 {
            assert_eq!(out[i * 4 + 1..i * 4 + 4], [0, 0, 0], "bi {bi} thread {i}");
        }
    }
    // a record of the wrong kind (a sampler id in the resource heap) and an unknown id:
    // null, counted
    let w = [heap_record::SRV, SMP, 0, 0, heap_record::SRV, 4242, 0, 0];
    rig.exec_cmds(&[heap_write(HEAP, 10, &w)]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().heap_null_records, 2);
    // writes past the heap and unknown heaps are refused
    let w = [heap_record::NULL, 0, 0, 0];
    rig.exec_cmds(&[heap_write(HEAP, 64, &w), heap_write(77, 0, &w)]);
    assert_eq!(rig.take_errors().len(), 2);
}

#[test]
fn records_keep_released_resources_alive() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // the app releases the raw buffer and its view; the record still names them
    rig.exec_cmds(&[Cmd::Destroy { id: SRV_RAW }, Cmd::Destroy { id: RAW }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([RED, GREEN]));
    // destroying the heap while the GPU may still read it, then reading through a new one
    rig.exec_cmds(&[Ext::DescriptorHeap {
        id: HEAP,
        count: 0,
        samplers: false,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn pixel_shader_samples_a_heap_texture() {
    vmmate_gpulock::gpu_test_guard!();
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 0.0, 1.0],
    }];
    let mut r = rig_with_scene();
    let cbw = words(&[2, 0, 0, 0]);
    r.exec_cmds(&[
        Any::from(Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        }),
        Cmd::SetState {
            state: PipelineState {
                vs: BVS,
                ps: BPS,
                input_layout: 0,
                ..state()
            },
        }
        .into(),
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        }
        .into(),
        tables(ShaderStage::Pixel),
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &cbw,
        }
        .into(),
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        }
        .into(),
        Cmd::EndPass.into(),
    ]);
    assert_eq!(r.take_errors(), vec![]);
    let px = readback(&mut r, RT, u64::from(SIZE * SIZE * 4));
    assert_eq!(px[..4], BLUE.to_le_bytes());
    let n = px.len();
    assert_eq!(px[n - 4..], BLUE.to_le_bytes());
}

/// The canned scene (render target RT / RTV) plus the bindless objects.
fn rig_with_scene() -> Rig {
    let mut r = scene(DXGI_R8G8B8A8_UNORM);
    r.heap = vec![0; 4 << 20];
    let ps = attach(&cso("ps"), &map()).unwrap();
    let vs = cso("vs");
    r.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: BVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        }),
        Cmd::CreateShader {
            id: BPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        }
        .into(),
        texel(T0 + 2, BLUE, false),
        tex_srv(T0 + 12, T0 + 2),
        Cmd::CreateSampler {
            id: SMP,
            desc: sampler_desc(0, 3),
        }
        .into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 64,
            samplers: false,
        }
        .into(),
        Ext::DescriptorHeap {
            id: SHEAP,
            count: 8,
            samplers: true,
        }
        .into(),
    ]);
    let t = [heap_record::SRV, T0 + 12, 0, 0];
    let s = [heap_record::SAMPLER, SMP, 0, 0];
    // ti = 2 -> record BASES[0] + 2 = 5
    r.exec_cmds(&[heap_write(HEAP, 5, &t), heap_write(SHEAP, 2, &s)]);
    assert_eq!(r.take_errors(), vec![]);
    r
}

/// SM 6.6 dynamic resources (`ResourceDescriptorHeap[i]`, vmmate-dxil corpus
/// sm66_bindless.hlsl CSMain) with a slot map: absolute record indices into the stage's heap.
/// dst[i] = (src[i] + pairs[i].y) * 2 + 1 for 64 threads.
#[test]
fn sm66_resource_descriptor_heap_indexes_records() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    let p = format!(
        "{}/../vmmate-dxil/tests/corpus/feature/sm66_bindless-CSMain.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    let cb_map = [Entry {
        class: 2,
        space: 0,
        lower: 0,
        count: 1,
        slot: 0,
    }];
    let cs = attach(&std::fs::read(&p).unwrap(), &cb_map).unwrap();
    let src = words(&(0..64).collect::<Vec<u32>>());
    let pairs = words(&(0..64).flat_map(|i| [0, 1000 + i]).collect::<Vec<u32>>());
    let out = [0u8; 256];
    const SRC: u32 = 60;
    const PAIRS: u32 = 62;
    const DST: u32 = 64;
    rig.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: CS,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }),
        buffer(SRC, &src, 8, 0),
        buffer_srv(SRC + 1, SRC, 39, 64),
        buffer(PAIRS, &pairs, 8, 8),
        buffer_srv(PAIRS + 1, PAIRS, 0, 64),
        buffer(DST, &out, 0x80, 0),
        Ext::CreateUnorderedAccessView {
            id: DST + 1,
            desc: UavDesc {
                resource: DST,
                format: 39,
                dimension: 1,
                mip: 0,
                first: 0,
                count: 64,
                flags: 1,
            },
        }
        .into(),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 32,
            samplers: false,
        }
        .into(),
    ]);
    // records 7 (src), 8 (pairs = buf + 1), 20 (dst)
    let w = [
        heap_record::SRV,
        SRC + 1,
        0,
        0,
        heap_record::SRV,
        PAIRS + 1,
        0,
        0,
    ];
    let u = [heap_record::UAV, DST + 1, 0, 0];
    let cb = words(&[0, 0, 7, 20]);
    rig.exec_cmds(&[
        heap_write(HEAP, 7, &w),
        heap_write(HEAP, 20, &u),
        Ext::SetComputeShader { shader: CS }.into(),
        Ext::HeapTables {
            stage: ShaderStage::Compute,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&[]),
        }
        .into(),
        Any::from(Cmd::SetConstantBytes {
            stage: ShaderStage::Compute,
            slot: 0,
            bytes: &cb,
        }),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let got: Vec<u32> = readback(&mut rig, DST, 256)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let want: Vec<u32> = (0..64).map(|i| (i + 1000 + i) * 2 + 1).collect();
    assert_eq!(got, want);
}

const CS_READ: u32 = 60;
const PLAIN: u32 = 61;
const UAV_PLAIN: u32 = 62;
const SRGB_VIEW: u32 = 63;

/// `cs_read` (reads raw buffers through the heap, writes the slot UAV `plain`) with its
/// output buffer bound at u0.
fn add_reader(rig: &mut Rig) {
    let mut m = map();
    m.push(Entry {
        class: 1,
        space: 0,
        lower: 0,
        count: 1,
        slot: 0,
    });
    let cs = attach(&cso("cs_read"), &m).unwrap();
    let zeros = [0u8; 16];
    rig.exec_cmds(&[
        Any::from(Cmd::CreateShader {
            id: CS_READ,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&cs),
        }),
        buffer(PLAIN, &zeros, 0x80, 0),
        Ext::CreateUnorderedAccessView {
            id: UAV_PLAIN,
            desc: UavDesc {
                resource: PLAIN,
                format: 39,
                dimension: 1,
                mip: 0,
                first: 0,
                count: 4,
                flags: 1, // RAW
            },
        }
        .into(),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
}

/// The commands of one dispatch of `shader` with cb0 = `cbw` (no readback: the compute
/// encoder stays open).
fn dispatch_cmds(shader: u32, cbw: &[u8]) -> Vec<Any<'_>> {
    vec![
        Ext::SetComputeShader { shader }.into(),
        tables(ShaderStage::Compute),
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&[UAV_PLAIN]),
            counts: List::Slice(&[]),
        }
        .into(),
        Any::from(Cmd::SetConstantBytes {
            stage: ShaderStage::Compute,
            slot: 0,
            bytes: cbw,
        }),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]
}

/// A heap's hazard set declared read-only by one dispatch is declared again,
/// for writing, when a dispatch writing through the heap follows in the same encoder (and
/// not again by a later reader).
#[test]
fn heap_writer_after_reader_redeclares() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    add_reader(&mut rig);
    let cbw = words(&[0, 0, 0, 0]);
    let before = rig.stats().heap_hazard_decls;
    let mut cmds = dispatch_cmds(CS_READ, &cbw);
    cmds.extend(dispatch_cmds(CS, &cbw));
    cmds.extend(dispatch_cmds(CS_READ, &cbw));
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    // resource and sampler heaps: read (2), then for writing (2), the last reader nothing
    assert_eq!(rig.stats().heap_hazard_decls - before, 4);
    let plain = readback(&mut rig, PLAIN, 16);
    assert_eq!(plain, words(&[107, 108, 109, 110]));
    let out: Vec<u32> = readback(&mut rig, OUT, 64)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    assert_eq!(out, expect([RED, GREEN]));
}

/// A heap destroyed and recreated under the same id inside one encoder is a new
/// heap to the encoder: its hazard set is declared again (a per-heap version restarting at 0
/// matched the stale entry), and the dispatch reads the new records.
#[test]
fn recreated_heap_is_redeclared_in_the_same_encoder() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    add_reader(&mut rig);
    let cbw = words(&[0, 0, 0, 0]);
    let before = rig.stats().heap_hazard_decls;
    let mut cmds = dispatch_cmds(CS_READ, &cbw);
    cmds.push(
        Ext::DescriptorHeap {
            id: HEAP,
            count: 0,
            samplers: false,
        }
        .into(),
    );
    cmds.push(
        Ext::DescriptorHeap {
            id: HEAP,
            count: 64,
            samplers: false,
        }
        .into(),
    );
    // the raw buffer at the table's record: what cs_read reads
    let w = [heap_record::SRV, SRV_RAW, 0, 0];
    cmds.push(heap_write(HEAP, BASES[1], &w));
    cmds.extend(dispatch_cmds(CS_READ, &cbw));
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    // first dispatch: both heaps; second: the new resource heap only
    assert_eq!(rig.stats().heap_hazard_decls - before, 3);
    assert_eq!(readback(&mut rig, PLAIN, 16), words(&[107, 108, 109, 110]));
}

/// A texture a heap record names is recreated (an SRV with another format of
/// the same size makes it a pixel-format-view texture) while a dispatch reading it is still
/// in flight: the old texture stays alive and resident until that work completed, the
/// record names the new one afterwards.
#[test]
fn texture_replaced_while_a_reader_is_in_flight() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let cbw = words(&[0, 0, 0, 0]);
    // several readers in flight, no wait
    let mut cmds = Vec::new();
    for _ in 0..8 {
        cmds.extend([
            Any::from(Ext::SetComputeShader { shader: CS }),
            tables(ShaderStage::Compute),
            Any::from(Cmd::SetConstantBytes {
                stage: ShaderStage::Compute,
                slot: 0,
                bytes: &cbw,
            }),
            Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
        ]);
    }
    // R8G8B8A8_UNORM_SRGB view of the red texture: recreated with pixel-format views
    cmds.push(
        Cmd::CreateView {
            id: SRGB_VIEW,
            kind: ViewKind::ShaderResource,
            desc: ViewDesc {
                resource: T0,
                format: 29,
                dimension: 4,
                mip_levels: 1,
                ..Default::default()
            },
        }
        .into(),
    );
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    // the record (T0's view) now names the copy: same texels
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([RED, GREEN]));
    // a later rewrite and the retired references dropped: still fine
    let w = [heap_record::SRV, T0 + 10, 0, 0];
    rig.exec_cmds(&[heap_write(HEAP, 4, &w)]);
    assert_eq!(dispatch(&mut rig, [0, 0, 0, 0]), expect([RED, RED]));
}

/// Typed buffers through heap records (docs/designs/b3-dx12-ue5.md §11.2): one dispatch of
/// sm66_typed_heap.hlsl with the three SRVs (float, uint, sint views of the same bytes), a float
/// and a uint typed UAV and an R32_UINT atomic UAV, all heap records. Returns (O words, WF
/// bytes, WU bytes, A words, errors).
#[allow(
    clippy::type_complexity,
    reason = "the dispatch's four outputs and its errors"
)]
fn typed_heap_run(
    force_address: bool,
    f: (u32, u32, u32, u32),
    src: &[u8],
) -> (Vec<u32>, Vec<u8>, Vec<u8>, Vec<u32>, Vec<String>) {
    typed_heap_run_with(force_address, f, Src::Bytes(src))
}

/// The SRVs' buffer: initial bytes (64 texels), or `Big(n, tail)`: `n` zero bytes with `tail`
/// written at the end, viewed as `n` texels, thread 63 reading the last one.
enum Src<'a> {
    Bytes(&'a [u8]),
    Big(u32, &'a [u8]),
}

#[allow(
    clippy::type_complexity,
    reason = "the dispatch's four outputs and its errors"
)]
fn typed_heap_run_with(
    force_address: bool,
    (ff, fu, fs, bpp): (u32, u32, u32, u32),
    src: Src<'_>,
) -> (Vec<u32>, Vec<u8>, Vec<u8>, Vec<u32>, Vec<String>) {
    const SRC: u32 = 70;
    const O: u32 = 74;
    const WF: u32 = 76;
    const WU: u32 = 78;
    const A: u32 = 80;
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
    rig.exec.force_typed_address_path(force_address);
    let cb_map = [Entry {
        class: 2,
        space: 0,
        lower: 0,
        count: 1,
        slot: 0,
    }];
    let cs = attach(&cso_feature("sm66_typed_heap-CSMain"), &cb_map).unwrap();
    let uav = |id: u32, resource: u32, format: u32, count: u32, flags: u32| -> Any<'static> {
        Ext::CreateUnorderedAccessView {
            id,
            desc: UavDesc {
                resource,
                format,
                dimension: 1,
                mip: 0,
                first: 0,
                count,
                flags,
            },
        }
        .into()
    };
    let zeros = vec![0u8; 64 * 16];
    let o0 = vec![0u8; 192 * 16];
    rig.exec_cmds(&[Any::from(Cmd::CreateShader {
        id: CS,
        stage: ShaderStage::Compute,
        dxbc: Data::Inline(&cs),
    })]);
    let (texels, last) = match src {
        Src::Bytes(b) => {
            rig.exec_cmds(&[buffer(SRC, b, 0x8, 0)]);
            (64, 63)
        }
        Src::Big(n, tail) => {
            let t = tail.len() as u32;
            rig.exec_cmds::<Any>(&[
                Cmd::CreateBuffer {
                    id: SRC,
                    desc: BufferDesc {
                        size: n,
                        bind_flags: 0x8,
                        ..Default::default()
                    },
                    init: Data::None,
                }
                .into(),
                Cmd::UpdateSubresource {
                    id: SRC,
                    subresource: 0,
                    dst_box: Some(Box3 {
                        left: n - t,
                        right: n,
                        bottom: 1,
                        back: 1,
                        ..Default::default()
                    }),
                    row_pitch: 0,
                    depth_pitch: 0,
                    data: Data::Inline(tail),
                }
                .into(),
            ]);
            (n / bpp, n / bpp - 1)
        }
    };
    rig.exec_cmds(&[
        buffer_srv(SRC + 1, SRC, ff, texels),
        buffer_srv(SRC + 2, SRC, fu, texels),
        buffer_srv(SRC + 3, SRC, fs, texels),
        buffer(O, &o0, 0x80, 16),
        uav(O + 1, O, 0, 192, 0),
        buffer(WF, &zeros, 0x80, 0),
        uav(WF + 1, WF, ff, 64, 0),
        buffer(WU, &zeros, 0x80, 0),
        uav(WU + 1, WU, fu, 64, 0),
        buffer(A, &[0u8; 16], 0x80, 0),
        uav(A + 1, A, 42, 2, 0),
        Ext::DescriptorHeap {
            id: HEAP,
            count: 16,
            samplers: false,
        }
        .into(),
    ]);
    let srv = heap_record::SRV;
    let u = heap_record::UAV;
    let w = [
        srv,
        SRC + 1,
        0,
        0,
        srv,
        SRC + 2,
        0,
        0,
        srv,
        SRC + 3,
        0,
        0,
        u,
        O + 1,
        0,
        0,
        u,
        WF + 1,
        0,
        0,
        u,
        WU + 1,
        0,
        0,
        u,
        A + 1,
        0,
        0,
    ];
    let cb = words(&[1, 2, 3, 4, 5, 6, last, 7]);
    rig.exec_cmds(&[
        heap_write(HEAP, 1, &w),
        Ext::SetComputeShader { shader: CS }.into(),
        Ext::HeapTables {
            stage: ShaderStage::Compute,
            res: HEAP,
            smp: 0,
            bases: List::Slice(&[]),
        }
        .into(),
        Any::from(Cmd::SetConstantBytes {
            stage: ShaderStage::Compute,
            slot: 0,
            bytes: &cb,
        }),
        Ext::Dispatch { x: 1, y: 1, z: 1 }.into(),
    ]);
    let errors: Vec<String> = rig.take_errors().iter().map(|e| format!("{e:?}")).collect();
    let o = readback(&mut rig, O, 192 * 16)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    let n = 64 * bpp as usize;
    let mut wf = readback(&mut rig, WF, 64 * 16);
    wf.truncate(n);
    let mut wu = readback(&mut rig, WU, 64 * 16);
    wu.truncate(n);
    let a = readback(&mut rig, A, 16)
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect();
    (o, wf, wu, a, errors)
}

fn cso_feature(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/corpus/feature/{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// Floats from the two paths agree (Metal's texture conversion vs vmmate-dxil's helpers):
/// equal, both NaN, both denormal-or-zero, or within 1e-6 relative.
fn same_float(a: u32, b: u32) -> bool {
    let (x, y) = (f32::from_bits(a), f32::from_bits(b));
    a == b
        || (x.is_nan() && y.is_nan())
        || (x.abs() < f32::MIN_POSITIVE && y.abs() < f32::MIN_POSITIVE)
        || (x - y).abs() <= 1e-6 * x.abs().max(1.0)
}

/// Every address-path format decodes and encodes as Metal's texture buffers do (the oracle),
/// for float, uint and sint views of the same bytes, plus 32-bit atomics on an R32_UINT view
/// (eng review E4: the shared helpers cover each format the executor sends them).
#[test]
fn typed_buffer_address_path_matches_texture_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    let mut x = 0x2545_f491u32;
    let src: Vec<u8> = (0..64 * 16)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    // (float views, uint views, sint views) by texel size
    type Group<'a> = (&'a [u32], &'a [u32], &'a [u32], u32);
    let groups: [Group; 5] = [
        (&[2], &[3], &[4], 16),
        (&[10, 11, 13, 16], &[12, 17], &[14, 18], 8),
        (
            &[24, 26, 28, 31, 34, 35, 37, 41, 87],
            &[25, 30, 36, 42],
            &[32, 38, 43],
            4,
        ),
        (&[49, 51, 54, 56, 58], &[50, 57], &[52, 59], 2),
        (&[61, 63, 65], &[62], &[64], 1),
    ];
    let mut failures = Vec::new();
    for (fl, ul, sl, bpp) in groups {
        let n = fl.len().max(ul.len()).max(sl.len());
        for k in 0..n {
            let f = (fl[k % fl.len()], ul[k % ul.len()], sl[k % sl.len()], bpp);
            let (ot, wft, wut, at, et) = typed_heap_run(false, f, &src);
            let (oa, wfa, wua, aa, ea) = typed_heap_run(true, f, &src);
            assert_eq!(et, Vec::<String>::new(), "texture path {f:?}");
            assert_eq!(ea, Vec::<String>::new(), "address path {f:?}");
            for t in 0..64 {
                let (b, e) = (t * 12, t * 12 + 12);
                for c in 0..4 {
                    if !same_float(ot[b + c], oa[b + c]) {
                        failures.push(format!(
                            "F {} thread {t} comp {c}: {:#x} vs {:#x}",
                            f.0,
                            ot[b + c],
                            oa[b + c]
                        ));
                    }
                }
                if ot[b + 4..e] != oa[b + 4..e] {
                    failures.push(format!(
                        "U {} / S {} thread {t}: {:x?} vs {:x?}",
                        f.1,
                        f.2,
                        &ot[b + 4..e],
                        &oa[b + 4..e]
                    ));
                }
            }
            if wut != wua {
                failures.push(format!("WU {} store: {wut:x?} vs {wua:x?}", f.1));
            }
            // half stores: Metal's texture writes and MSL's half() may round the last bit
            // differently (D3D allows either for float -> float16): 1 ulp
            let halves = matches!(f.0, 10 | 34 | 54);
            let wf_ok = if halves {
                wft.chunks(2).zip(wfa.chunks(2)).all(|(a, b)| {
                    let (a, b) = (
                        u16::from_le_bytes([a[0], a[1]]),
                        u16::from_le_bytes([b[0], b[1]]),
                    );
                    a.abs_diff(b) <= 1
                })
            } else {
                wft == wfa
            };
            if !wf_ok {
                let d = wft.iter().zip(&wfa).filter(|(a, b)| a != b).count();
                failures.push(format!("WF {} store: {d} bytes differ", f.0));
            }
            let sum: u32 = (1..=64).sum();
            assert_eq!(at[1], sum, "InterlockedAdd on the texture path {f:?}");
            assert_eq!(aa[1], sum, "InterlockedAdd on the address path {f:?}");
            assert!(
                at[0] < sum && aa[0] < sum,
                "InterlockedMax of the old values {f:?}"
            );
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A typed view of more than 2^28 texels (Metal's texture-buffer limit; R8 views of 256 MiB +
/// 16 bytes, eng review T3) reads its last texel through the address path instead of zeros.
#[test]
fn typed_buffer_past_2_28_texels_reads_its_last_texel() {
    vmmate_gpulock::gpu_test_guard!();
    let n = (1u32 << 28) + 16;
    let tail: Vec<u8> = (0..16).map(|i| 0xF0 | i as u8).collect();
    let (o, _, _, _, e) = typed_heap_run_with(false, (61, 62, 64, 1), Src::Big(n, &tail));
    assert_eq!(e, Vec::<String>::new());
    let t = 63 * 12;
    assert_eq!(o[t + 4], 0xFF, "R8_UINT last texel (U)");
    assert_eq!(
        o[t + 8] as i32,
        0xFF_u8 as i8 as i32,
        "R8_SINT last texel (S)"
    );
    assert_eq!(f32::from_bits(o[t]), 1.0, "R8_UNORM last texel (F)");
    // thread 0 reads texel 0 (zeros)
    assert_eq!(&o[4..8], &[0, 0, 0, 1]);
}
