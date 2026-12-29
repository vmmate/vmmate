//! Compute shaders and unordered access views through the ring (protocol 1.3), with
//! exact results read back through `Readback` (the path Map(READ) takes): raw,
//! structured and typed buffer UAVs, texture UAVs, dispatches feeding draws (vertex and
//! index buffers written on the GPU), indirect dispatches (with GPU-written arguments),
//! UAV clears, pixel-shader UAVs ordered between draws, structure counts, and hostile
//! streams. Runs on arm64 and x86_64 (Rosetta, check.sh).
#![cfg(target_os = "macos")]
mod common;
#[path = "../../vmmate-dxbc/tests/shaders/mod.rs"]
mod shaders;

use common::*;
use shaders::probe::{RET_SINT, dcl_raw, dcl_thread_group, dcl_uav_raw, dcl_uav_typed, dim};
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const OFF: u64 = 1 << 20;
const SENTINEL: u32 = 0xdead_beef;
const R32_TYPELESS: u32 = 39;
const R32_FLOAT: u32 = 41;
const R32_UINT: u32 = 42;
const R16_UINT: u32 = 57;
const BIND_VB: u32 = 1;
const BIND_IB: u32 = 2;
const BIND_SRV: u32 = 8;
const BIND_UAV: u32 = 0x80;

fn rig() -> Rig {
    let mut rig = Rig::new();
    rig.heap = vec![0; 4 << 20];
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

fn to_floats(b: &[u8]) -> Vec<f32> {
    to_words(b).into_iter().map(f32::from_bits).collect()
}

fn run(rig: &mut Rig, cmds: &[Any<'_>]) {
    rig.exec_cmds(cmds);
}

/// Readback + Fence of `len` bytes of `resource`'s `sub` (pre-filled with 0xcd).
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
    let errors = rig.take_errors();
    assert_eq!(errors, vec![], "readback of {resource}");
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.p.completed_fence(), fence, "fence after the readback");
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

/// A buffer whose initial bytes go through the upload heap (too large for the ring).
fn big_buffer(rig: &mut Rig, id: u32, init: &[u8], at: u64) {
    rig.heap[at as usize..at as usize + init.len()].copy_from_slice(init);
    run(
        rig,
        &[Cmd::CreateBuffer {
            id,
            desc: BufferDesc {
                size: init.len() as u32,
                bind_flags: BIND_SRV | BIND_UAV,
                ..Default::default()
            },
            init: Data::Heap {
                offset: at,
                len: init.len() as u64,
            },
        }
        .into()],
    );
}

fn uav(
    id: u32,
    resource: u32,
    format: u32,
    dimension: u32,
    first: u32,
    count: u32,
) -> Any<'static> {
    Ext::CreateUnorderedAccessView {
        id,
        desc: UavDesc {
            resource,
            format,
            dimension,
            mip: 0,
            first,
            count,
            flags: u32::from(format == R32_TYPELESS),
        },
    }
    .into()
}

/// Raw UAV over 32-bit words first..first + count.
fn raw_uav(id: u32, resource: u32, first: u32, count: u32) -> Any<'static> {
    uav(id, resource, R32_TYPELESS, 1, first, count)
}

/// Buffer SRV (BUFFEREX): raw for R32_TYPELESS, structured for UNKNOWN.
fn buffer_srv(id: u32, resource: u32, format: u32, first: u32, count: u32) -> Any<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource,
            format,
            dimension: 11,
            mip: first,
            mip_levels: count,
            ..Default::default()
        },
    }
    .into()
}

fn cs_shader(id: u32, dxbc: &[u8]) -> Any<'_> {
    Cmd::CreateShader {
        id,
        stage: ShaderStage::Compute,
        dxbc: Data::Inline(dxbc),
    }
    .into()
}

fn set_cs(shader: u32) -> Any<'static> {
    Ext::SetComputeShader { shader }.into()
}

fn cs_srvs(start_slot: u32, views: &[u32]) -> Any<'_> {
    Cmd::SetShaderResources {
        stage: ShaderStage::Compute,
        start_slot,
        views: List::Slice(views),
    }
    .into()
}

fn uavs(stage: ShaderStage, start_slot: u32, views: &[u32]) -> Any<'_> {
    Ext::SetUnorderedAccessViews {
        stage,
        start_slot,
        views: List::Slice(views),
        counts: List::Slice(&[]),
    }
    .into()
}

fn dispatch(x: u32, y: u32, z: u32) -> Any<'static> {
    Ext::Dispatch { x, y, z }.into()
}

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn cs(group: [u32; 3], body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    shaders::temps(&mut a, 3);
    dcl_thread_group(&mut a, group[0], group[1], group[2]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

/// cs_5_0, 64-thread groups: u0 word i = t0 word i + `add` (raw views; out-of-range
/// loads read 0, stores are dropped).
fn copy_words(add: u32) -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_raw(a, 0);
        dcl_uav_raw(a, 0);
        a.ins("ishl", &[r(0, "x"), tid("x"), Opnd::imm1(2)])
            .ins("ld_raw", &[r(1, "x"), x(0), t(0, "xxxx")])
            .ins("iadd", &[r(1, "x"), x(1), Opnd::imm1(add)])
            .ins("store_raw", &[u(0, "x"), x(0), x(1)]);
    })
}

/// Raw u0 = SRC (t0) + 1000 per word and u1 = (bufinfo t0, bufinfo u0): the translator's
/// own raw-buffer test shader, now bound by the executor from ring commands.
#[test]
fn compute_writes_a_buffer_read_back_exactly() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let src: Vec<u32> = (0..20).collect();
    let (src, dst, info) = (words(&src), words(&[SENTINEL; 40]), words(&[SENTINEL; 4]));
    let shader = shaders::cs::raw_copy();
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &dst, BIND_UAV, 0),
            buffer(3, &info, BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 0, 20),
            raw_uav(11, 2, 0, 24), // 96 bytes: threads 6 and 7 write past it
            raw_uav(12, 3, 0, 2),
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(0, &[10]),
            uavs(ShaderStage::Compute, 0, &[11, 12]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let got = to_words(&readback(&mut rig, 2, 0, 160));
    for (i, w) in got.iter().enumerate() {
        let want = match i {
            0..20 => i as u32 + 1000,
            20..24 => 1000, // out-of-range load reads 0
            _ => SENTINEL,  // out-of-range store dropped
        };
        assert_eq!(*w, want, "word {i}");
    }
    assert_eq!(
        to_words(&readback(&mut rig, 3, 0, 16)),
        [80, 96, SENTINEL, SENTINEL]
    );
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.dispatches, s.shaders_compiled), (1, 1));
}

/// Structured views use the buffer's StructureByteStride (SRV stride 12, UAV stride 8).
#[test]
fn structured_views_index_by_the_buffer_stride() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let src: Vec<u32> = (0..4)
        .flat_map(|i| [i * 10, i * 10 + 1, i * 10 + 2])
        .collect();
    let (src, dst) = (words(&src), words(&[SENTINEL; 16]));
    let shader = shaders::cs::structured_copy();
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 12),
            buffer(2, &dst, BIND_UAV, 8),
            buffer_srv(10, 1, 0, 0, 4),
            uav(11, 2, 0, 1, 0, 5), // 5 structures of 8 bytes
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(1, &[10]),
            uavs(ShaderStage::Compute, 1, &[11]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let mut want = Vec::new();
    for i in 0..4 {
        want.extend([i * 10 + 1, i * 10 + 2]);
    }
    want.extend([0, 0]); // structure 4 read past the 4-structure SRV
    want.extend([SENTINEL; 6]); // structure 5 is outside u1
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 64)), want);
}

/// A typed texture UAV (R32_FLOAT 4x4) written and read back by the same thread, plus a
/// raw buffer UAV; out-of-range texel writes are dropped.
#[test]
fn typed_texture_uav_written_and_read_back() {
    vmmate_gpulock::gpu_test_guard!();
    typed_texture_uav(4);
}

/// The same through a one-slice 2D array UAV view (D3D12 apps such as Godot bind their
/// RWTexture2D UAVs that way): a 2D view of it is bound (`bind::uav_adaptable`).
#[test]
fn one_slice_array_uav_views_bind_as_2d() {
    vmmate_gpulock::gpu_test_guard!();
    typed_texture_uav(5);
}

/// `typed_uav` (u0 RWTexture2D, R32_FLOAT 4x4) through a UAV view of `dimension`
/// (4 TEXTURE2D, 5 TEXTURE2DARRAY of one slice).
fn typed_texture_uav(dimension: u32) {
    let mut rig = rig();
    let init = words(&[(-1.0f32).to_bits(); 16]);
    let out = words(&[SENTINEL; 25]);
    let shader = shaders::cs::typed_uav();
    run(
        &mut rig,
        &[
            Cmd::CreateTexture2D {
                id: 1,
                desc: Texture2DDesc {
                    bind_flags: BIND_SRV | BIND_UAV,
                    ..tex_desc(R32_FLOAT, 4, 4)
                },
                row_pitch: 0,
                init: Data::Inline(&init),
            }
            .into(),
            buffer(2, &out, BIND_UAV, 0),
            uav(10, 1, 0, dimension, 0, 1),
            raw_uav(11, 2, 0, 25),
            cs_shader(20, &shader),
            set_cs(20),
            uavs(ShaderStage::Compute, 0, &[10, 11]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let tex = to_floats(&readback(&mut rig, 1, 0, 64));
    for y in 0..4 {
        for x in 0..4 {
            assert_eq!(tex[y * 4 + x], (x + 10 * y) as f32, "texel {x},{y}");
        }
    }
    let got = to_floats(&readback(&mut rig, 2, 0, 100));
    for y in 0..5 {
        for x in 0..5 {
            let v = if x < 4 && y < 4 {
                (x + 10 * y) as f32
            } else {
                0.0
            };
            assert_eq!(got[y * 5 + x], v + 0.5, "thread {x},{y}");
        }
    }
}

/// A dispatch writes the vertex and index buffers an indexed draw then reads: the
/// triangle must come out exactly as the canned scene's (the CPU-side index range check
/// waits for the GPU's writes; Metal orders the draw after the dispatch).
#[test]
fn dispatch_feeds_an_indexed_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let verts = triangle();
    let idx: Vec<u8> = [0u16, 1, 2, 0]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let zeros_v = vec![0u8; verts.len()];
    let shader = copy_words(0);
    // One drain: the draw's index range check finds the dispatch's writes not even
    // committed, and must commit and wait for them.
    let mut cmds = vec![
        buffer(40, &verts, BIND_SRV, 0),
        buffer(41, &zeros_v, BIND_VB | BIND_UAV, 0),
        buffer(42, &idx, BIND_SRV, 0),
        buffer(43, &[0; 8], BIND_IB | BIND_UAV, 0),
        buffer_srv(50, 40, R32_TYPELESS, 0, 18),
        raw_uav(51, 41, 0, 18),
        buffer_srv(52, 42, R32_TYPELESS, 0, 2),
        raw_uav(53, 43, 0, 2),
        cs_shader(60, &shader),
        set_cs(60),
        cs_srvs(0, &[50]),
        uavs(ShaderStage::Compute, 0, &[51]),
        dispatch(1, 1, 1),
        cs_srvs(0, &[52]),
        uavs(ShaderStage::Compute, 0, &[53]),
        dispatch(1, 1, 1),
    ];
    let vbs = [VertexBuffer {
        buffer: 41,
        stride: 24,
        offset: 0,
    }];
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut frame: Vec<Any<'_>> = frame_cmds(&ps_cb).into_iter().map(Any::from).collect();
    // draw from the GPU-written buffers instead of the canned ones
    frame.retain(|c| {
        !matches!(
            c,
            Any::Core(Cmd::Draw { .. } | Cmd::SetVertexBuffers { .. })
        )
    });
    let draw_at = frame
        .iter()
        .position(|c| matches!(c, Any::Core(Cmd::EndPass)))
        .unwrap();
    frame.splice(
        draw_at..draw_at,
        [
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: List::Slice(&vbs),
            }
            .into(),
            Cmd::SetIndexBuffer {
                buffer: 43,
                format: R16_UINT,
                offset: 0,
            }
            .into(),
            Cmd::DrawIndexed {
                index_count: 3,
                instance_count: 1,
                start_index: 0,
                base_vertex: 0,
                start_instance: 0,
            }
            .into(),
        ],
    );
    cmds.extend(frame);
    run(&mut rig, &cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[0];
    assert_eq!(f.px(8, 8), [51, 51, 153, 255], "triangle centre (BGRA)");
    assert_eq!(f.px(1, 1), [255, 0, 0, 255], "clear (blue) outside");
    let s = rig.stats();
    assert_eq!(s.dispatches, 2);
    assert!(
        s.gpu_write_syncs >= 1,
        "the index range check waited: {s:?}"
    );
}

/// A typed buffer UAV (a texture buffer aliasing the vertex buffer's memory) written by a
/// dispatch right before the draw that fetches it, in the same command buffer, 24 frames
/// with a different colour each: Metal must order the vertex fetch after the texture
/// writes (hazard tracking through the texture buffer to its buffer).
#[test]
fn typed_buffer_uav_feeds_the_next_draw() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    // cs: u0[i] (R32_FLOAT typed buffer) = asfloat(t0 word i)
    let shader = cs([64, 1, 1], |a| {
        dcl_raw(a, 0);
        shaders::probe::dcl_uav_typed(a, 0, shaders::probe::dim::BUFFER, shaders::probe::RET_FLOAT);
        a.ins("ishl", &[r(0, "x"), tid("x"), Opnd::imm1(2)])
            .ins("ld_raw", &[r(1, "x"), x(0), t(0, "xxxx")])
            .ins(
                "store_uav_typed",
                &[u(0, "xyzw"), tid("xxxx"), rs(1, "xxxx")],
            );
    });
    const FRAMES: u32 = 24;
    let srcs: Vec<Vec<u8>> = (0..FRAMES)
        .map(|i| {
            let mut v: Vec<f32> = triangle()
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect();
            for vert in 0..3 {
                v[vert * 6 + 2] = (16 * i) as f32 / 255.0; // red, halved by the VS cb
            }
            v.iter().flat_map(|f| f.to_le_bytes()).collect()
        })
        .collect();
    let zeros = vec![0u8; 72];
    let mut setup = vec![
        buffer(41, &zeros, BIND_VB | BIND_UAV, 0),
        uav(51, 41, R32_FLOAT, 1, 0, 18),
        cs_shader(60, &shader),
        set_cs(60),
        uavs(ShaderStage::Compute, 0, &[51]),
    ];
    for (i, s) in srcs.iter().enumerate() {
        setup.push(buffer(100 + i as u32, s, BIND_SRV, 0));
        setup.push(buffer_srv(
            200 + i as u32,
            100 + i as u32,
            R32_TYPELESS,
            0,
            18,
        ));
    }
    run(&mut rig, &setup);
    assert_eq!(rig.take_errors(), vec![]);
    let vbs = [VertexBuffer {
        buffer: 41,
        stride: 24,
        offset: 0,
    }];
    let ps_cb = floats(&[0.0; 4]);
    let views: Vec<[u32; 1]> = (0..FRAMES).map(|i| [200 + i]).collect();
    let mut cmds: Vec<Any<'_>> = Vec::new();
    for v in &views {
        cmds.push(cs_srvs(0, v));
        cmds.push(dispatch(1, 1, 1));
        for c in frame_cmds(&ps_cb) {
            cmds.push(
                match c {
                    Cmd::SetVertexBuffers { .. } => Cmd::SetVertexBuffers {
                        start_slot: 0,
                        buffers: List::Slice(&vbs),
                    },
                    c => c,
                }
                .into(),
            );
        }
    }
    run(&mut rig, &cmds);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames.len(), FRAMES as usize);
    for (i, f) in rig.frames.iter().enumerate() {
        // BGRA: (0.2, 0.5) green/blue; red = 0.5 * 16 i / 255 = 8 i / 255
        assert_eq!(f.px(8, 8), [128, 51, 8 * i as u8, 255], "frame {i}");
    }
}

/// D3D's implicit ordering between dispatches: dispatch A writes 256K words, dispatch B
/// reads them through a shader resource view of the same buffer and writes another; the
/// result is exact (serial compute encoder + Metal hazard tracking across the aliasing
/// texture buffer).
#[test]
fn dependent_dispatches_see_each_others_writes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    const N: u32 = 256 * 1024;
    let src: Vec<u32> = (0..N).map(|i| i.wrapping_mul(2_654_435_761)).collect();
    big_buffer(&mut rig, 1, &words(&src), 0);
    big_buffer(&mut rig, 2, &vec![0; N as usize * 4], 0);
    big_buffer(&mut rig, 3, &vec![0; N as usize * 4], 0);
    let add1 = copy_words(1);
    let add2 = copy_words(2);
    run(
        &mut rig,
        &[
            buffer_srv(10, 1, R32_TYPELESS, 0, N),
            raw_uav(11, 2, 0, N),
            buffer_srv(12, 2, R32_TYPELESS, 0, N),
            raw_uav(13, 3, 0, N),
            cs_shader(20, &add1),
            cs_shader(21, &add2),
        ],
    );
    for round in 0..3 {
        run(
            &mut rig,
            &[
                set_cs(20),
                cs_srvs(0, &[10]),
                uavs(ShaderStage::Compute, 0, &[11]),
                dispatch(N / 64, 1, 1),
                set_cs(21),
                cs_srvs(0, &[12]),
                uavs(ShaderStage::Compute, 0, &[13]),
                dispatch(N / 64, 1, 1),
                // unbind before the next round rebinds buffer 2 as a UAV
                cs_srvs(0, &[0]),
            ],
        );
        assert_eq!(rig.take_errors(), vec![]);
        let got = to_words(&readback(&mut rig, 3, 0, u64::from(N) * 4));
        for (i, w) in got.iter().enumerate() {
            assert_eq!(*w, src[i].wrapping_add(3), "round {round}, word {i}");
        }
    }
}

/// DispatchIndirect: counts from a buffer (here first written by another dispatch on the
/// GPU); counts over 65535 run nothing; out-of-range offsets are reported.
#[test]
fn indirect_dispatch_reads_gpu_written_arguments() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let src: Vec<u32> = (0..64).collect();
    let args_src = words(&[1, 1, 1, 70_000, 1, 1]);
    let shader = copy_words(5);
    let (src, out, args) = (words(&src), words(&[SENTINEL; 64]), [0u8; 24]);
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &out, BIND_UAV, 0),
            buffer(3, &args_src, BIND_SRV, 0),
            buffer(4, &args, BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 0, 64),
            raw_uav(11, 2, 0, 64),
            buffer_srv(12, 3, R32_TYPELESS, 0, 6),
            raw_uav(13, 4, 0, 6),
            cs_shader(20, &shader),
            set_cs(20),
            // the arguments themselves come from a dispatch: args = args_src + 5
            cs_srvs(0, &[12]),
            uavs(ShaderStage::Compute, 0, &[13]),
            dispatch(1, 1, 1),
        ],
    );
    // args now [6, 6, 6, 70005, 6, 6]: the first triple is 6 groups (384 threads, 64 in
    // range), the second exceeds 65535 and runs nothing.
    run(
        &mut rig,
        &[
            cs_srvs(0, &[10]),
            uavs(ShaderStage::Compute, 0, &[11]),
            Ext::DispatchIndirect {
                buffer: 4,
                offset: 12,
            }
            .into(),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_words(&readback(&mut rig, 2, 0, 256)),
        vec![SENTINEL; 64],
        "dropped"
    );
    run(
        &mut rig,
        &[
            Ext::DispatchIndirect {
                buffer: 4,
                offset: 0,
            }
            .into(),
            Ext::DispatchIndirect {
                buffer: 4,
                offset: 16,
            }
            .into(),
        ],
    );
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::OutOfRange {
            op: op::DISPATCH_INDIRECT,
            what: "indirect arguments",
            slot: 0,
        }]
    );
    let want: Vec<u32> = (0..64).map(|i| i + 5).collect();
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 256)), want);
    assert_eq!(
        to_words(&readback(&mut rig, 4, 0, 24)),
        [6, 6, 6, 70_005, 6, 6]
    );
    assert_eq!(rig.stats().dispatches, 3);
}

/// ClearUnorderedAccessView{Uint,Float}: raw buffer ranges, typed buffers (format
/// conversion), 2D-array and 3D textures (every slice / plane), and Float on an integer
/// view (D3D: not defined, nothing written).
#[test]
fn uav_clears_store_d3d_bits() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let clear = |view, float, values| -> Any<'static> {
        Ext::ClearUnorderedAccessView {
            view,
            float,
            values,
        }
        .into()
    };
    let f = |v: [f32; 4]| v.map(f32::to_bits);
    let b = words(&[SENTINEL; 8]);
    run(
        &mut rig,
        &[
            buffer(1, &b, BIND_UAV, 0),
            raw_uav(10, 1, 2, 3),
            buffer(2, &b, BIND_UAV, 0),
            uav(11, 2, DXGI_R8G8B8A8_UNORM, 1, 4, 3), // texture buffers start 16-byte aligned
            Cmd::CreateTexture2D {
                id: 3,
                desc: Texture2DDesc {
                    array_size: 2,
                    bind_flags: BIND_SRV | BIND_UAV,
                    ..tex_desc(R32_UINT, 4, 2)
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            uav(12, 3, 0, 5, 0, 2),
            Ext::CreateTexture3D {
                id: 4,
                desc: Texture3DDesc {
                    width: 4,
                    height: 2,
                    depth: 3,
                    mip_levels: 1,
                    format: R32_FLOAT,
                    bind_flags: BIND_SRV | BIND_UAV,
                    ..Default::default()
                },
                row_pitch: 0,
                depth_pitch: 0,
                init: Data::None,
            }
            .into(),
            uav(13, 4, 0, 8, 0, u32::MAX),
            // R16: 6 bytes (the byte kernel), 8 bytes (the word kernel, pattern repeated)
            buffer(5, &b, BIND_UAV, 0),
            uav(14, 5, R16_UINT, 1, 0, 3),
            buffer(6, &b, BIND_UAV, 0),
            uav(15, 6, R16_UINT, 1, 0, 4),
            // zero: aligned raw words 1..4, R16 x3
            buffer(7, &b, BIND_UAV, 0),
            raw_uav(16, 7, 1, 3),
            buffer(8, &b, BIND_UAV, 0),
            uav(17, 8, R16_UINT, 1, 0, 3),
            clear(16, false, [0, 9, 9, 9]),
            clear(17, false, [0, 9, 9, 9]),
            clear(14, false, [0xabcd, 9, 9, 9]),
            clear(15, false, [0x1234, 9, 9, 9]),
            clear(10, false, [0x0102_0304, 9, 9, 9]),
            clear(11, true, f([1.0, 0.5, 0.0, 1.0])),
            clear(12, false, [SENTINEL, 0, 0, 0]),
            clear(13, true, f([0.25, 0.0, 0.0, 0.0])),
            clear(12, true, f([1.0, 1.0, 1.0, 1.0])), // Float on R32_UINT: nothing
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_words(&readback(&mut rig, 1, 0, 32)),
        [
            SENTINEL,
            SENTINEL,
            0x0102_0304,
            0x0102_0304,
            0x0102_0304,
            SENTINEL,
            SENTINEL,
            SENTINEL
        ]
    );
    let mut want = vec![SENTINEL; 4];
    want.extend([u32::from_le_bytes([255, 128, 0, 255]); 3]);
    want.push(SENTINEL);
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 32)), want);
    for slice in 0..2 {
        assert_eq!(
            to_words(&readback(&mut rig, 3, slice, 32)),
            [SENTINEL; 8],
            "slice {slice}"
        );
    }
    assert_eq!(to_floats(&readback(&mut rig, 4, 0, 96)), [0.25; 24]);
    let mut want = vec![0xabcd_abcd, (SENTINEL & 0xffff_0000) | 0xabcd];
    want.extend([SENTINEL; 6]);
    assert_eq!(to_words(&readback(&mut rig, 5, 0, 32)), want, "R16 x3");
    let mut want = vec![0x1234_1234; 2];
    want.extend([SENTINEL; 6]);
    assert_eq!(to_words(&readback(&mut rig, 6, 0, 32)), want, "R16 x4");
    let mut want = vec![SENTINEL, 0, 0, 0];
    want.extend([SENTINEL; 4]);
    assert_eq!(to_words(&readback(&mut rig, 7, 0, 32)), want, "zero words");
    let mut want = vec![0, SENTINEL & 0xffff_0000];
    want.extend([SENTINEL; 6]);
    assert_eq!(to_words(&readback(&mut rig, 8, 0, 32)), want, "zero R16 x3");
    assert_eq!(rig.stats().uav_clears, 8);
}

/// Pixel shader UAVs (OMSetRenderTargetsAndUnorderedAccessViews): draw A stores
/// `pixel index + 1` per pixel into u1, draw B in the same pass loads it back and
/// outputs red where it matches: D3D orders UAV writes between draws, which takes a
/// new render encoder on Metal (the pass resumes). An atomic counter counts both draws' pixels.
#[test]
fn pixel_shader_uavs_are_ordered_between_draws() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let fs = shaders::fullscreen_vs();
    // i = y * 16 + x; u1[i] = i + 1 (raw), u2[0] += 1
    let writer = ps_uav(|a| {
        a.ins("store_raw", &[u(1, "x"), x(1), x(2)]);
    });
    // o0 = (u1[i] == i + 1 ? 1 : 0, 0, 0, 1), u2[0] += 1
    let reader = ps_uav(|a| {
        a.ins(
            "ld_raw",
            &[
                r(0, "z"),
                x(1),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[1], "xxxx"),
            ],
        )
        .ins("ieq", &[r(0, "z"), Opnd::sel1(reg::TEMP, &[0], "z"), x(2)])
        .ins(
            "and",
            &[
                o(0, "x"),
                Opnd::sel1(reg::TEMP, &[0], "z"),
                Opnd::imm1(1.0f32.to_bits()),
            ],
        );
    });
    let counter = [0u8; 4];
    let zeros = vec![0u8; 16 * 16 * 4];
    run(
        &mut rig,
        &[
            Cmd::CreateShader {
                id: 70,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&fs),
            }
            .into(),
            Cmd::CreateShader {
                id: 71,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&writer),
            }
            .into(),
            Cmd::CreateShader {
                id: 72,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&reader),
            }
            .into(),
            Cmd::CreateRasterizerState {
                id: 73,
                desc: RasterizerDesc {
                    fill: 3,
                    cull: 1,
                    depth_clip: true,
                    ..Default::default()
                },
            }
            .into(),
            buffer(74, &zeros, BIND_UAV, 0),
            buffer(75, &counter, BIND_UAV, 0),
            raw_uav(76, 74, 0, 256),
            raw_uav(77, 75, 0, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let st = |ps| PipelineState {
        vs: 70,
        ps,
        input_layout: 0,
        rasterizer: 73,
        ..state()
    };
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    run(
        &mut rig,
        &[
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            }
            .into(),
            uavs(ShaderStage::Pixel, 1, &[76, 77]),
            Cmd::SetState { state: st(71) }.into(),
            draw.into(),
            Cmd::SetState { state: st(72) }.into(),
            draw.into(),
            Cmd::EndPass.into(),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let px = readback(&mut rig, RT, 0, 16 * 16 * 4);
    for (i, p) in px.as_chunks::<4>().0.iter().enumerate() {
        assert_eq!(*p, [255, 0, 0, 255], "pixel {i} (RGBA)");
    }
    assert_eq!(
        to_words(&readback(&mut rig, 75, 0, 4)),
        [512],
        "pixels shaded"
    );
    let want: Vec<u32> = (1..=256).collect();
    assert_eq!(to_words(&readback(&mut rig, 74, 0, 1024)), want);
}

/// An attachment-less pass (UAV-only rendering) is as large as its viewport (d3d12-p5: the
/// 16384x16384 maximum cost a tile walk per draw); a later draw with a taller viewport
/// reopens it larger, so every pixel of the second viewport is still shaded.
#[test]
fn attachment_less_pass_grows_with_the_viewport() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let fs = shaders::fullscreen_vs();
    let writer = ps_uav(|a| {
        a.ins("store_raw", &[u(1, "x"), x(1), x(2)]);
    });
    // 16 x 48 pixels, i = y * 16 + x
    let rows = 48u32;
    let zeros = vec![0u8; (16 * rows * 4) as usize];
    let counter = [0u8; 4];
    run(
        &mut rig,
        &[
            Cmd::CreateShader {
                id: 70,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&fs),
            }
            .into(),
            Cmd::CreateShader {
                id: 71,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&writer),
            }
            .into(),
            Cmd::CreateRasterizerState {
                id: 73,
                desc: RasterizerDesc {
                    fill: 3,
                    cull: 1,
                    depth_clip: true,
                    ..Default::default()
                },
            }
            .into(),
            buffer(74, &zeros, BIND_UAV, 0),
            buffer(75, &counter, BIND_UAV, 0),
            raw_uav(76, 74, 0, 16 * rows),
            raw_uav(77, 75, 0, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let st = PipelineState {
        vs: 70,
        ps: 71,
        input_layout: 0,
        rasterizer: 73,
        ..state()
    };
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let vp = |w: f32, h: f32| Viewport {
        x: 0.0,
        y: 0.0,
        width: w,
        height: h,
        min_depth: 0.0,
        max_depth: 1.0,
    };
    let (small, tall) = ([vp(8.0, 8.0)], [vp(16.0, rows as f32)]);
    let before = rig.stats();
    run(
        &mut rig,
        &[
            Cmd::BeginPass {
                colors: List::Slice(&[]),
                depth: DepthAttachment::default(),
            }
            .into(),
            uavs(ShaderStage::Pixel, 1, &[76, 77]),
            Cmd::SetState { state: st }.into(),
            Cmd::SetViewports {
                viewports: List::Slice(&small),
            }
            .into(),
            draw.into(),
            Cmd::SetViewports {
                viewports: List::Slice(&tall),
            }
            .into(),
            draw.into(),
            Cmd::EndPass.into(),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let want: Vec<u32> = (1..=16 * rows).collect();
    assert_eq!(
        to_words(&readback(&mut rig, 74, 0, u64::from(16 * rows * 4))),
        want
    );
    assert_eq!(
        to_words(&readback(&mut rig, 75, 0, 4)),
        [64 + 16 * rows],
        "pixels shaded"
    );
    // The pass opens at its first draw, 8x8 -> one 32x32 tile block, then reopens at
    // 16x48 -> 32x64 (not 16384x16384 when it opened at BeginPass, before any viewport).
    assert_eq!(
        rig.stats().empty_pass_kpixels - before.empty_pass_kpixels,
        1 + 2,
        "render area of the attachment-less encoders"
    );
}

/// ps_5_0 with SV_Position: r0.xy = pixel, r1.x = byte offset of pixel i = y * 16 + x,
/// r2.x = i + 1, atomic u2[0] += 1, o0 = (0, 0, 0, 1), then `body`.
fn ps_uav(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    shaders::ps(&[shaders::pos_in()], |a| {
        shaders::temps(a, 3);
        dcl_uav_raw(a, 1);
        dcl_uav_raw(a, 2);
        a.ins("ftou", &[r(0, "xy"), v(0, "xyxx")])
            .ins(
                "imad",
                &[
                    r(1, "x"),
                    Opnd::sel1(reg::TEMP, &[0], "y"),
                    Opnd::imm1(16),
                    x(0),
                ],
            )
            .ins("iadd", &[r(2, "x"), x(1), Opnd::imm1(1)])
            .ins("ishl", &[r(1, "x"), x(1), Opnd::imm1(2)])
            .ins("atomic_iadd", &[u(2, "x"), Opnd::imm1(0), Opnd::imm1(1)])
            .ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])]);
        body(a);
    })
}

/// CopyStructureCount writes the counter value the UAV was last bound with.
#[test]
fn copy_structure_count_writes_the_initial_count() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let b = words(&[SENTINEL; 4]);
    run(
        &mut rig,
        &[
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
                    flags: 2, // APPEND
                },
            }
            .into(),
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: 3,
                views: List::Slice(&[10]),
                counts: List::Slice(&[7]),
            }
            .into(),
            Ext::CopyStructureCount {
                dst: 2,
                offset: 4,
                view: 10,
            }
            .into(),
            // -1 keeps the counter
            Ext::SetUnorderedAccessViews {
                stage: ShaderStage::Compute,
                start_slot: 3,
                views: List::Slice(&[10]),
                counts: List::Slice(&[u32::MAX]),
            }
            .into(),
            Ext::CopyStructureCount {
                dst: 2,
                offset: 12,
                view: 10,
            }
            .into(),
            Ext::CopyStructureCount {
                dst: 2,
                offset: 16,
                view: 10,
            }
            .into(),
        ],
    );
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::BadValue {
            op: op::COPY_STRUCTURE_COUNT,
            what: "structure count offset outside the buffer",
        }]
    );
    assert_eq!(
        to_words(&readback(&mut rig, 2, 0, 16)),
        [SENTINEL, 7, SENTINEL, 7]
    );
}

/// Hostile and wrong streams are reported, never panic, and leave the executor working.
#[test]
fn hostile_compute_streams_are_reported() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let ps = shaders::ps_color();
    let copy = copy_words(0);
    let typed = shaders::cs::typed_uav();
    let b = words(&[1, 2, 3, 4]);
    let cmds: Vec<Any<'_>> = vec![
        dispatch(1, 1, 1), // no shader
        set_cs(VS),        // a vertex shader
        Cmd::CreateShader {
            id: 30,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&ps),
        }
        .into(), // bytecode of another stage
        buffer(31, &b, BIND_UAV, 0),
        raw_uav(32, 31, 2, 3),                // past the end
        raw_uav(32, 31, 0, 0),                // empty
        uav(32, 31, 0, 1, 0, 1),              // structured without a stride
        uav(32, 31, R32_FLOAT, 4, 0, 1),      // texture dimension on a buffer
        uav(32, RT, 0, 4, 0, 1),              // texture without UAV bind
        uav(32, 999, 0, 4, 0, 1),             // unknown resource
        uav(32, VS, 0, 4, 0, 1),              // not a resource
        uavs(ShaderStage::Compute, 0, &[VS]), // not a UAV
        cs_shader(33, &copy),
        set_cs(33),
        dispatch(1, 1, 1), // t0 unbound: reads zeros (D3D11), runs
        set_cs(999),       // unknown: unbinds the shader
        dispatch(1, 1, 1), // no stale shader runs
        set_cs(33),
        cs_srvs(0, &[RTV]), // wrong view kind (an RTV)
        Ext::DispatchIndirect {
            buffer: 31,
            offset: 8,
        }
        .into(), // arguments past the end
        cs_shader(34, &typed),
        set_cs(34),
        raw_uav(35, 31, 0, 4),
        uavs(ShaderStage::Compute, 0, &[35, 35]),
        dispatch(1, 1, 1), // raw view at a typed slot
        Ext::ClearUnorderedAccessView {
            view: 31,
            float: false,
            values: [0; 4],
        }
        .into(), // a buffer, not a UAV
        Ext::CopyStructureCount {
            dst: 35,
            offset: 0,
            view: 35,
        }
        .into(), // a UAV, not a buffer
    ];
    run(&mut rig, &cmds);
    let errors = rig.take_errors();
    let ops: Vec<u16> = errors
        .iter()
        .map(|e| match e {
            ExecError::NoState { op }
            | ExecError::WrongKind { op, .. }
            | ExecError::BadValue { op, .. }
            | ExecError::UnknownId { op, .. }
            | ExecError::Unbound { op, .. }
            | ExecError::OutOfRange { op, .. } => *op,
            ExecError::Shader { .. } => op::CREATE_SHADER,
            e => panic!("unexpected {e:?}"),
        })
        .collect();
    assert_eq!(
        ops,
        [
            op::DISPATCH,
            op::SET_COMPUTE_SHADER,
            op::CREATE_SHADER,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::CREATE_UAV,
            op::SET_UAVS,
            op::SET_COMPUTE_SHADER,
            op::DISPATCH,
            op::SET_SHADER_RESOURCES,
            op::DISPATCH_INDIRECT,
            op::DISPATCH,
            op::CLEAR_UAV,
            op::COPY_STRUCTURE_COUNT,
        ],
        "{errors:#?}"
    );
    let no_state = errors
        .iter()
        .filter(|e| matches!(e, ExecError::NoState { .. }))
        .count();
    assert_eq!(no_state, 2, "no shader bound, twice (not a stale one)");
    assert_eq!(rig.stats().dispatches, 1, "only the one with t0 unbound");
    // still drawing
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames.last().unwrap().px(8, 8), [51, 51, 153, 255]);
}

/// An unbound raw UAV slot drops its stores (zero-size dummy), like D3D.
#[test]
fn unbound_raw_uav_slots_drop_writes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let shader = shaders::cs::raw_copy();
    let src = words(&(0..20).collect::<Vec<u32>>());
    let dst = words(&[SENTINEL; 24]);
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &dst, BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 0, 20),
            raw_uav(11, 2, 0, 24),
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(0, &[10]),
            uavs(ShaderStage::Compute, 0, &[11]), // u1 left unbound
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let want: Vec<u32> = (0..20).map(|i| i + 1000).chain([1000; 4]).collect();
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 96)), want);
}

/// A compute pass between draws of one render pass: the render encoder ends, the
/// dispatch runs, the pass resumes with Load and its bindings re-sent by the executor.
#[test]
fn dispatch_inside_a_pass_resumes_the_pass() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let shader = copy_words(7);
    let src = words(&[1, 2, 3, 4]);
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    run(
        &mut rig,
        &[
            buffer(40, &src, BIND_SRV, 0),
            buffer(41, &[0; 16], BIND_UAV, 0),
            buffer_srv(50, 40, R32_TYPELESS, 0, 4),
            raw_uav(51, 41, 0, 4),
            cs_shader(60, &shader),
            set_cs(60),
            cs_srvs(0, &[50]),
            uavs(ShaderStage::Compute, 0, &[51]),
        ],
    );
    let mut frame: Vec<Any<'_>> = frame_cmds(&ps_cb).into_iter().map(Any::from).collect();
    let at = frame
        .iter()
        .position(|c| matches!(c, Any::Core(Cmd::Draw { .. })))
        .unwrap();
    frame.insert(at, dispatch(1, 1, 1));
    frame.insert(at + 2, dispatch(1, 1, 1));
    run(&mut rig, &frame);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames[0].px(8, 8), [51, 51, 153, 255]);
    assert_eq!(rig.frames[0].px(1, 1), [255, 0, 0, 255]);
    assert_eq!(to_words(&readback(&mut rig, 41, 0, 16)), [8, 9, 10, 11]);
}

/// The executor's per-dispatch cost on this machine and architecture (run the x86_64
/// build for Rosetta): 2000 dispatches of a 64-thread kernel with one SRV and one UAV,
/// rebinding nothing (steady state) and rebinding both every time.
#[test]
fn dispatch_overhead() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let shader = copy_words(1);
    let src = words(&[0; 64]);
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &src, BIND_UAV, 0),
            buffer(3, &src, BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 0, 64),
            raw_uav(11, 2, 0, 64),
            raw_uav(12, 3, 0, 64),
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(0, &[10]),
            uavs(ShaderStage::Compute, 0, &[11]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let _ = readback(&mut rig, 2, 0, 256); // pipeline built, GPU idle
    const N: usize = 2000;
    let same = vec![dispatch(1, 1, 1); N];
    let mut swap = Vec::with_capacity(N * 2);
    for i in 0..N {
        swap.push(uavs(
            ShaderStage::Compute,
            0,
            if i % 2 == 0 { &[12] } else { &[11] },
        ));
        swap.push(dispatch(1, 1, 1));
    }
    const ROUNDS: usize = 5;
    // (encode us per dispatch, encode + GPU until idle us per dispatch), best of ROUNDS
    let mut best = [(f64::MAX, f64::MAX); 2];
    for _ in 0..ROUNDS {
        for (k, cmds) in [&same, &swap].into_iter().enumerate() {
            for c in cmds.iter() {
                rig.p.try_push(c).expect("ring has room");
            }
            rig.p.commit();
            let t = std::time::Instant::now();
            rig.exec
                .drain_mut(&mut rig.c, &mut rig.heap, &mut |_| {})
                .unwrap();
            let encode = t.elapsed();
            rig.exec.wait_idle(&rig.c);
            let total = t.elapsed();
            let per = |d: std::time::Duration| d.as_secs_f64() * 1e6 / N as f64;
            best[k].0 = best[k].0.min(per(encode));
            best[k].1 = best[k].1.min(per(total));
        }
    }
    for (k, name) in ["steady", "rebinding a UAV"].iter().enumerate() {
        println!(
            "dispatch overhead ({}, {name}): {:.3} us encode, {:.3} us encode + GPU per dispatch ({N} per drain, best of {ROUNDS})",
            std::env::consts::ARCH,
            best[k].0,
            best[k].1
        );
    }
    // One dispatch per drain, waited for: the round trip of a lone dispatch.
    let mut lone = f64::MAX;
    for _ in 0..ROUNDS {
        let t = std::time::Instant::now();
        for _ in 0..100 {
            rig.p.try_push(&dispatch(1, 1, 1)).expect("room");
            rig.p.commit();
            rig.exec
                .drain_mut(&mut rig.c, &mut rig.heap, &mut |_| {})
                .unwrap();
            rig.exec.wait_idle(&rig.c);
        }
        lone = lone.min(t.elapsed().as_secs_f64() * 1e6 / 100.0);
    }
    println!(
        "dispatch overhead ({}): {lone:.1} us per lone dispatch (drain, commit, GPU, wait)",
        std::env::consts::ARCH
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.stats().dispatches,
        1 + (2 * N * ROUNDS + 100 * ROUNDS) as u64
    );
    let _ = readback(&mut rig, 2, 0, 256);
}

/// Old consumers skip what they do not know: a stream with 1.3 commands decoded by a
/// pre-1.3 executor would see unknown opcodes; this executor, given an unknown opcode
/// in the middle of a compute sequence, reports it and runs the rest.
#[test]
fn unknown_opcodes_between_compute_commands_are_skipped() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let shader = copy_words(1);
    let src = words(&[5; 4]);
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &[0; 16], BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 0, 4),
            raw_uav(11, 2, 0, 4),
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(0, &[10]),
        ],
    );
    // a record with an opcode nobody knows (a future 1.x command), framed correctly
    struct Future;
    impl vmmate_gpucmd::Command for Future {
        fn opcode(&self) -> u16 {
            0x7ffe
        }
        fn encode_payload<S: vmmate_gpucmd::wire::Sink>(&self, s: &mut S) {
            s.u32(1);
            s.u32(2);
        }
    }
    rig.p.try_push(&Future).expect("room");
    run(
        &mut rig,
        &[uavs(ShaderStage::Compute, 0, &[11]), dispatch(1, 1, 1)],
    );
    assert_eq!(rig.stats().decode_errors, 1);
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::Decode(
            vmmate_gpucmd::DecodeError::UnknownOpcode(0x7ffe)
        )]
    );
    assert_eq!(to_words(&readback(&mut rig, 2, 0, 16)), [6; 4]);
}

/// xorshift64* (deterministic).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }
}

/// Random compute streams (UAVs of random ranges, formats and dimensions over buffers
/// and textures, bindings in both stages, dispatches of random sizes, indirect ones over
/// random offsets, clears, counts, destroys, draws in between) never panic, and leave an
/// executor that still computes exactly.
#[test]
fn random_compute_soup_never_panics() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let bytes: Vec<u8> = (0..4096u32).map(|i| (i * 31) as u8).collect();
    let shaders_ = [
        copy_words(3),
        shaders::cs::raw_copy(),
        shaders::cs::typed_uav(),
        shaders::cs::structured_copy(),
        shaders::cs::atomics(),
    ];
    let mut setup = vec![
        buffer(101, &bytes[..256], BIND_SRV | BIND_UAV, 0),
        buffer(102, &bytes[..1024], BIND_UAV, 8),
        buffer(103, &bytes[..48], BIND_UAV, 12),
        buffer(104, &bytes[..64], BIND_UAV, 0),
        Cmd::CreateTexture2D {
            id: 105,
            desc: Texture2DDesc {
                bind_flags: BIND_SRV | BIND_UAV,
                ..tex_desc(R32_FLOAT, 4, 4)
            },
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        Cmd::CreateTexture2D {
            id: 106,
            desc: Texture2DDesc {
                array_size: 3,
                bind_flags: BIND_SRV | BIND_UAV,
                ..tex_desc(R32_UINT, 8, 8)
            },
            row_pitch: 0,
            init: Data::None,
        }
        .into(),
        buffer_srv(109, 101, R32_TYPELESS, 0, 64),
    ];
    for (i, s) in shaders_.iter().enumerate() {
        setup.push(cs_shader(130 + i as u32, s));
    }
    run(&mut rig, &setup);
    assert_eq!(rig.take_errors(), vec![]);
    let formats = [
        0,
        R32_TYPELESS,
        R32_FLOAT,
        R32_UINT,
        DXGI_R8G8B8A8_UNORM,
        99,
        2,
    ];
    let views: [u32; 8] = [0, 110, 111, 112, 113, 114, 109, 105];
    let mut dispatches = 0;
    for _round in 0..30 {
        let mut cmds: Vec<Any<'_>> = Vec::new();
        for _ in 0..80 {
            let uav_id = 110 + rng.below(5);
            let n = rng.below(4) as usize;
            let c: Any<'_> = match rng.below(12) {
                0 | 1 => Ext::CreateUnorderedAccessView {
                    id: uav_id,
                    desc: UavDesc {
                        resource: 101 + rng.below(7),
                        format: formats[rng.below(formats.len() as u64) as usize],
                        dimension: [1, 2, 3, 4, 5, 8, 0][rng.below(7) as usize],
                        mip: rng.below(2),
                        first: rng.below(20),
                        count: [0, 1, 4, 16, 64, 300, u32::MAX][rng.below(7) as usize],
                        flags: rng.below(8),
                    },
                }
                .into(),
                2 => Cmd::Destroy { id: uav_id }.into(),
                3 => Ext::SetComputeShader {
                    shader: [130, 131, 132, 133, 134, 0, 105][rng.below(7) as usize],
                }
                .into(),
                4 => Ext::SetUnorderedAccessViews {
                    stage: [ShaderStage::Compute, ShaderStage::Pixel][rng.below(2) as usize],
                    start_slot: rng.below(5),
                    views: List::Slice(&views[n..n + 1 + rng.below(3) as usize]),
                    counts: List::Slice(&[]),
                }
                .into(),
                5 => Cmd::SetShaderResources {
                    stage: ShaderStage::Compute,
                    start_slot: rng.below(3),
                    views: List::Slice(&views[n..n + 1]),
                }
                .into(),
                6 | 7 => {
                    dispatches += 1;
                    Ext::Dispatch {
                        x: rng.below(4),
                        y: 1 + rng.below(2),
                        z: 1,
                    }
                    .into()
                }
                8 => Ext::DispatchIndirect {
                    buffer: 101 + rng.below(5),
                    offset: rng.below(70) & !3,
                }
                .into(),
                9 => Ext::ClearUnorderedAccessView {
                    view: [110, 111, 112, 113, 114, 101][rng.below(6) as usize],
                    float: rng.below(2) == 0,
                    values: [rng.next() as u32, 1, 2, 3],
                }
                .into(),
                10 => Ext::CopyStructureCount {
                    dst: 101 + rng.below(6),
                    offset: rng.below(80) & !3,
                    view: uav_id,
                }
                .into(),
                _ => Cmd::SetConstantBuffer {
                    stage: ShaderStage::Compute,
                    slot: rng.below(14),
                    buffer: [0, 101, 102, 105][rng.below(4) as usize],
                    offset: rng.below(64),
                    size: 0,
                }
                .into(),
            };
            cmds.push(c);
        }
        let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
        cmds.extend(frame_cmds(&ps_cb).into_iter().map(Any::from));
        run(&mut rig, &cmds);
        // indirect counts and every dispatch come from untrusted data: still a GPU that
        // completes (no hang) and frames that render
        let f = rig.frames.last().expect("frame");
        assert_eq!(f.px(8, 8), [51, 51, 153, 255]);
    }
    let errors = rig.take_errors();
    let s = rig.stats();
    eprintln!(
        "compute soup: {} errors, {} of ~{dispatches} dispatches ran, {s:?}",
        errors.len(),
        s.dispatches
    );
    assert!(s.dispatches > 0, "some soup dispatches are valid");
    // and exact compute afterwards
    let src = words(&[1, 2, 3, 4]);
    run(
        &mut rig,
        &[
            buffer(200, &src, BIND_SRV, 0),
            buffer(201, &[0; 16], BIND_UAV, 0),
            buffer_srv(202, 200, R32_TYPELESS, 0, 4),
            raw_uav(203, 201, 0, 4),
            set_cs(130),
            cs_srvs(0, &[202]),
            uavs(ShaderStage::Compute, 0, &[203]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(to_words(&readback(&mut rig, 201, 0, 16)), [4, 5, 6, 7]);
}

/// Sixteen UAVs in one compute shader (protocol 1.13; D3D12 compute, Godot's SDFGI and
/// particles): raw u0-u14 at buffer slots 0-14, a typed texture u15 at texture slot 127;
/// each gets its own value.
#[test]
fn sixteen_compute_uavs() {
    vmmate_gpulock::gpu_test_guard!();
    use shaders::probe::{RET_FLOAT, dcl_uav_typed, dim};
    let mut rig = rig();
    let shader = cs([1, 1, 1], |a| {
        for i in 0..15 {
            dcl_uav_raw(a, i);
        }
        dcl_uav_typed(a, 15, dim::TEX2D, RET_FLOAT);
        for i in 0..15 {
            a.ins(
                "store_raw",
                &[u(i, "x"), Opnd::imm1(4), Opnd::imm1(100 + i)],
            );
        }
        a.ins(
            "store_uav_typed",
            &[u(15, "xyzw"), tid("xyyy"), Opnd::imm([7f32.to_bits(); 4])],
        );
    });
    let init = words(&[SENTINEL; 2]);
    let mut cmds: Vec<Any<'_>> = Vec::new();
    for i in 0..15u32 {
        cmds.push(buffer(100 + i, &init, BIND_UAV, 0));
        cmds.push(raw_uav(200 + i, 100 + i, 0, 2));
    }
    let tex_init = words(&[0; 4]);
    cmds.push(
        Cmd::CreateTexture2D {
            id: 115,
            desc: Texture2DDesc {
                bind_flags: BIND_SRV | BIND_UAV,
                ..tex_desc(R32_FLOAT, 2, 2)
            },
            row_pitch: 0,
            init: Data::Inline(&tex_init),
        }
        .into(),
    );
    cmds.push(uav(215, 115, 0, 4, 0, 1));
    let views: Vec<u32> = (200..216).collect();
    cmds.extend([
        cs_shader(20, &shader),
        set_cs(20),
        uavs(ShaderStage::Compute, 0, &views),
        dispatch(1, 1, 1),
    ]);
    run(&mut rig, &cmds);
    assert_eq!(rig.take_errors(), vec![]);
    for i in 0..15u32 {
        assert_eq!(
            to_words(&readback(&mut rig, 100 + i, 0, 8)),
            [SENTINEL, 100 + i],
            "u{i}"
        );
    }
    let tex = to_floats(&readback(&mut rig, 115, 0, 16));
    assert_eq!(tex, [7.0, 0.0, 0.0, 0.0], "u15");
}

/// A pixel shader with a typed texture UAV u1 (Metal texture(113)) while an SRV it does not
/// use is bound at t113 (D3D11 allows t0-t127): the SRV must not take u1's slot, the
/// stores land in the UAV texture (bind.rs sends only the SRV slots a shader uses).
#[test]
fn unused_high_srvs_keep_pixel_typed_uavs() {
    vmmate_gpulock::gpu_test_guard!();
    use shaders::probe::{RET_FLOAT, dcl_uav_typed, dim};
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 4 << 20];
    let fs = shaders::fullscreen_vs();
    // u1[pixel] = 0.75 (u0 is the render target slot)
    let ps = shaders::ps(&[shaders::pos_in()], |a| {
        shaders::temps(a, 1);
        dcl_uav_typed(a, 1, dim::TEX2D, RET_FLOAT);
        a.ins("ftou", &[r(0, "xy"), v(0, "xyxx")])
            .ins(
                "store_uav_typed",
                &[u(1, "xyzw"), rs(0, "xyyy"), Opnd::immf([0.75; 4])],
            )
            .ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])]);
    });
    let zeros = vec![0u8; 16 * 16 * 4];
    let ones = words(&[1.0f32.to_bits(); 256]);
    let tex = |id, init| -> Any<'_> {
        Cmd::CreateTexture2D {
            id,
            desc: Texture2DDesc {
                bind_flags: BIND_SRV | BIND_UAV,
                ..tex_desc(R32_FLOAT, 16, 16)
            },
            row_pitch: 0,
            init: Data::Inline(init),
        }
        .into()
    };
    run(
        &mut rig,
        &[
            Cmd::CreateShader {
                id: 70,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&fs),
            }
            .into(),
            Cmd::CreateShader {
                id: 71,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            }
            .into(),
            Cmd::CreateRasterizerState {
                id: 73,
                desc: RasterizerDesc {
                    fill: 3,
                    cull: 1,
                    depth_clip: true,
                    ..Default::default()
                },
            }
            .into(),
            tex(80, &zeros),
            tex(81, &ones),
            uav(82, 80, 0, 4, 0, 1),
            Cmd::CreateView {
                id: 83,
                kind: ViewKind::ShaderResource,
                desc: rtv_desc(81),
            }
            .into(),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    run(
        &mut rig,
        &[
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            }
            .into(),
            Cmd::SetShaderResources {
                stage: ShaderStage::Pixel,
                start_slot: 113,
                views: List::Slice(&[83]),
            }
            .into(),
            uavs(ShaderStage::Pixel, 1, &[82]),
            Cmd::SetState {
                state: PipelineState {
                    vs: 70,
                    ps: 71,
                    input_layout: 0,
                    rasterizer: 73,
                    ..state()
                },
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
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_floats(&readback(&mut rig, 80, 0, 1024)),
        [0.75; 256],
        "u1"
    );
    assert_eq!(
        to_floats(&readback(&mut rig, 81, 0, 1024)),
        [1.0; 256],
        "t113"
    );
}

/// A compute shader reading t0 as a Texture2D: unbound, it reads zeros (D3D11), and bound
/// to a one-slice 2D array view it reads that view as 2D, as draws do
/// (`Bindings::substitute_texture`): neither fails the dispatch (Godot's compute passes
/// bind views of another type).
#[test]
fn compute_srvs_of_another_type_or_unbound_are_substituted() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // u0[0] = asuint(t0.Load(0, 0).x)
    let shader = cs([1, 1, 1], |a| {
        shaders::probe::dcl_tex(a, 0, shaders::probe::dim::TEX2D, shaders::probe::RET_FLOAT);
        dcl_uav_raw(a, 0);
        a.ins(
            "ld",
            &[
                r(0, "xyzw"),
                Opnd::imm([0; 4]),
                Opnd::src(reg::RESOURCE, &[0], "xyzw"),
            ],
        )
        .ins("store_raw", &[u(0, "x"), Opnd::imm1(0), x(0)]);
    });
    let out = words(&[SENTINEL; 4]);
    let texel = words(&[0.5f32.to_bits()]);
    run(
        &mut rig,
        &[
            buffer(1, &out, BIND_UAV, 0),
            raw_uav(2, 1, 0, 4),
            Cmd::CreateTexture2D {
                id: 3,
                desc: Texture2DDesc {
                    bind_flags: BIND_SRV,
                    ..tex_desc(R32_FLOAT, 1, 1)
                },
                row_pitch: 0,
                init: Data::Inline(&texel),
            }
            .into(),
            Cmd::CreateView {
                id: 4,
                kind: ViewKind::ShaderResource,
                desc: ViewDesc {
                    resource: 3,
                    format: 0,
                    dimension: 5, // TEXTURE2DARRAY
                    mip: 0,
                    mip_levels: 1,
                    first_slice: 0,
                    slices: 1,
                },
            }
            .into(),
            cs_shader(5, &shader),
            set_cs(5),
            uavs(ShaderStage::Compute, 0, &[2]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![], "unbound t0");
    assert_eq!(to_words(&readback(&mut rig, 1, 0, 16))[0], 0, "zeros");
    run(&mut rig, &[cs_srvs(0, &[4]), dispatch(1, 1, 1)]);
    assert_eq!(rig.take_errors(), vec![], "2D array view at a 2D slot");
    assert_eq!(
        to_words(&readback(&mut rig, 1, 0, 16))[0],
        0.5f32.to_bits(),
        "the view read as 2D"
    );
}

/// Unbound multisampled and comparison (depth) slots get zero textures of their kind (a
/// 4-sample texture cleared to 0, a Depth32Float texture of NaN, so comparisons read 0 as
/// for an unbound D3D view) instead of failing the
/// dispatch (Godot's resolve passes; d3d12.md 12.5, p1j).
#[test]
fn unbound_multisampled_and_comparison_slots_read_zero_textures() {
    vmmate_gpulock::gpu_test_guard!();
    use shaders::probe::{RET_FLOAT, dcl_sampler, dcl_tex, dim};
    let mut rig = rig();
    // u0[0] = asuint(t0.Load(int2(0, 0), sample 0).x) of a Texture2DMS t0
    let ms = cs([1, 1, 1], |a| {
        dcl_tex(a, 0, dim::TEX2DMS, RET_FLOAT);
        dcl_uav_raw(a, 0);
        a.ins(
            "ld_ms",
            &[
                r(0, "xyzw"),
                Opnd::imm([0; 4]),
                Opnd::src(reg::RESOURCE, &[0], "xyzw"),
                Opnd::imm1(0),
            ],
        )
        .ins("store_raw", &[u(0, "x"), Opnd::imm1(0), x(0)]);
    });
    // u0[1] = asuint(t1.SampleCmpLevelZero(s0, (0.5, 0.5), 0.5)) (t1 a comparison slot)
    let cmp = cs([1, 1, 1], |a| {
        dcl_tex(a, 1, dim::TEX2D, RET_FLOAT);
        dcl_sampler(a, 0, true);
        dcl_uav_raw(a, 0);
        a.ins(
            "sample_c_lz",
            &[
                r(0, "xyzw"),
                Opnd::immf([0.5, 0.5, 0.0, 0.0]),
                t(1, "x"),
                Opnd::src(reg::SAMPLER, &[0], "x"),
                Opnd::imm1(0.5f32.to_bits()),
            ],
        )
        .ins("store_raw", &[u(0, "x"), Opnd::imm1(4), x(0)]);
    });
    let out = words(&[SENTINEL; 4]);
    run(
        &mut rig,
        &[
            buffer(1, &out, BIND_UAV, 0),
            raw_uav(2, 1, 0, 4),
            Cmd::CreateSampler {
                id: 3,
                // COMPARISON_MIN_MAG_MIP_POINT, CLAMP, GREATER (0.5 > a depth of 0 would be 1)
                desc: SamplerDesc {
                    comparison: 5,
                    ..sampler_desc(0x80, 3)
                },
            }
            .into(),
            cs_shader(5, &ms),
            cs_shader(6, &cmp),
            uavs(ShaderStage::Compute, 0, &[2]),
            Cmd::SetSamplers {
                stage: ShaderStage::Compute,
                start_slot: 0,
                samplers: List::Slice(&[3]),
            }
            .into(),
            set_cs(5),
            dispatch(1, 1, 1),
            set_cs(6),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(&to_words(&readback(&mut rig, 1, 0, 16))[..2], [0, 0]);
}

/// (Compute kernels read SRVs through device buffers by default again since d3d12-perf5;
/// `VMMATE_GPU_SRV_BUFFERS=ps` or `0` runs this on texture buffers, the results are the same.)
/// DXIL raw SRVs read through buffers (vmmate-dxil `Options::srv_buffers`, d3d12-perf3): the
/// view's range (not the whole buffer) bounds the reads, words past it read 0, and after the
/// SRV is unbound the shader reads 0 (nothing bound: size 0).
#[test]
fn dxil_raw_srv_buffer_reads_are_bounded_by_the_view() {
    vmmate_gpulock::gpu_test_guard!();
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../vmmate-dxil/tests/corpus/feature/cs_features-basic.cso"
    );
    let shader = std::fs::read(p).unwrap();
    let mut rig = rig();
    let src: Vec<u32> = (0..64).map(|i| 0x1000 + i).collect();
    let (src, dst) = (words(&src), words(&[SENTINEL; 64]));
    // out[i] = i * 3 + 1 + In.Load(i * 4); the view is words 8..24 of the buffer
    run(
        &mut rig,
        &[
            buffer(1, &src, BIND_SRV, 0),
            buffer(2, &dst, BIND_UAV, 0),
            buffer_srv(10, 1, R32_TYPELESS, 8, 16),
            raw_uav(11, 2, 0, 64),
            cs_shader(20, &shader),
            set_cs(20),
            cs_srvs(0, &[10]),
            uavs(ShaderStage::Compute, 0, &[11]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let got = to_words(&readback(&mut rig, 2, 0, 256));
    for (i, w) in got.iter().enumerate() {
        let v = if i < 16 { 0x1000 + 8 + i as u32 } else { 0 };
        assert_eq!(*w, i as u32 * 3 + 1 + v, "word {i}");
    }
    // the same shader with another view: its buffer and size are sent again
    run(
        &mut rig,
        &[
            buffer_srv(13, 1, R32_TYPELESS, 0, 4),
            cs_srvs(0, &[13]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let got = to_words(&readback(&mut rig, 2, 0, 256));
    for (i, w) in got.iter().enumerate() {
        let v = if i < 4 { 0x1000 + i as u32 } else { 0 };
        assert_eq!(*w, i as u32 * 3 + 1 + v, "second view: word {i}");
    }
    run(&mut rig, &[cs_srvs(0, &[0]), dispatch(1, 1, 1)]);
    assert_eq!(rig.take_errors(), vec![]);
    let got = to_words(&readback(&mut rig, 2, 0, 256));
    for (i, w) in got.iter().enumerate() {
        assert_eq!(*w, i as u32 * 3 + 1, "unbound: word {i}");
    }
}

/// Append / consume counters in app memory (protocol 1.18 `Ext::UavCounter`, D3D12's counter
/// resource; DGS ExecuteIndirect): a DXIL `IncrementCounter` over 64 threads advances the
/// counter word at byte 16 of another buffer from its initial 5 to 69, each thread gets one
/// distinct slot 5..69, and the app reads the counter back like any buffer bytes. A view
/// without a counter writes a scratch word (no error); bad offsets and views are refused.
#[test]
fn dxil_uav_counter_in_app_memory() {
    vmmate_gpulock::gpu_test_guard!();
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../vmmate-dxil/tests/slots/slots-counter_ok.cso"
    );
    let shader = std::fs::read(p).unwrap();
    let mut rig = rig();
    let mut ctr = [0u32; 8];
    ctr[4] = 5;
    // Items[i] = id.x where i = Items.IncrementCounter(); Raw1[id.x] = i
    run(
        &mut rig,
        &[
            buffer(1, &words(&[SENTINEL; 128]), BIND_UAV, 0),
            buffer(2, &words(&[SENTINEL; 64]), BIND_UAV, 0),
            buffer(3, &words(&ctr), BIND_UAV, 0),
            raw_uav(11, 1, 0, 128),
            raw_uav(12, 2, 0, 64),
            Ext::UavCounter {
                view: 11,
                buffer: 3,
                offset: 16,
            }
            .into(),
            cs_shader(20, &shader),
            set_cs(20),
            uavs(ShaderStage::Compute, 0, &[11, 12]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let c = to_words(&readback(&mut rig, 3, 0, 32));
    assert_eq!(c[4], 69, "counter after 64 increments from 5");
    assert_eq!((c[3], c[5]), (0, 0), "only the counter word changes");
    let slots = to_words(&readback(&mut rig, 2, 0, 256));
    let items = to_words(&readback(&mut rig, 1, 0, 512));
    let mut seen = slots.clone();
    seen.sort_unstable();
    assert_eq!(seen, (5..69).collect::<Vec<u32>>(), "distinct slots 5..69");
    for (t, &i) in slots.iter().enumerate() {
        assert_eq!(items[i as usize], t as u32, "Items[{i}] = thread {t}");
    }
    // a view without a counter: the shader's increments go to a scratch word
    run(
        &mut rig,
        &[
            raw_uav(13, 1, 0, 128),
            uavs(ShaderStage::Compute, 0, &[13, 12]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    // (a readback waits only for GPU writes to its resource: buffer 2's first)
    let slots = to_words(&readback(&mut rig, 2, 0, 256));
    let mut seen = slots.clone();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), 64, "distinct scratch slots");
    assert_eq!(to_words(&readback(&mut rig, 3, 0, 32))[4], 69, "untouched");
    // appends past the view's end write nothing outside it: a 32-word view of a 128-word
    // buffer, 64 increments from 0 (indices 0..63): words 0..31 hold thread ids, 32..127
    // keep their sentinel (stores are bounds-checked against the view size)
    run(
        &mut rig,
        &[
            buffer(4, &words(&[SENTINEL; 128]), BIND_UAV, 0),
            raw_uav(14, 4, 0, 32),
            Ext::UavCounter {
                view: 14,
                buffer: 3,
                offset: 24,
            }
            .into(),
            uavs(ShaderStage::Compute, 0, &[14, 12]),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_words(&readback(&mut rig, 3, 0, 32))[6],
        64,
        "64 increments"
    );
    let items = to_words(&readback(&mut rig, 4, 0, 512));
    let mut ids = items[..32].to_vec();
    ids.sort_unstable();
    ids.dedup();
    assert!(ids.len() == 32 && ids.iter().all(|&t| t < 64), "{ids:?}");
    assert!(
        items[32..].iter().all(|&w| w == SENTINEL),
        "no store past the view"
    );
    // refused: unaligned offsets, a word past the end, an unknown view or buffer
    for (view, buffer, offset) in [
        (11, 3, 18),
        (11, 3, 32),
        (11, 3, 29),
        (99, 3, 0),
        (11, 98, 0),
    ] {
        run(
            &mut rig,
            &[Ext::UavCounter {
                view,
                buffer,
                offset,
            }
            .into()],
        );
        assert_eq!(rig.take_errors().len(), 1, "{view} {buffer} {offset}");
    }
}

/// Wine d3d11.c test_draw_uav_only through the ring, repeated: a pixel shader adding 1 per
/// pixel to an R32_SINT UAV texel (Wine's bytecode), attachment-less 10x10 draws, then
/// CopyResource into a staging texture and its readback. Every draw's 100 pixels must be
/// in the copy: D3D11 orders a draw's UAV writes before a later copy (the 2026-10-17
/// board's intermittent d3d11.c:17441, 200 or 400 of 500, and 0 after one draw).
#[test]
fn uav_only_draws_land_before_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    const R32_SINT: u32 = 43;
    // RWTexture2D<int> u; InterlockedAdd(u[uint2(0, 0)], 1);
    const PS: [u32; 39] = [
        0x43425844, 0x237a8398, 0xe7b34c17, 0xa28c91a4, 0xb3614d73, 0x00000001, 0x0000009c,
        0x00000003, 0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000,
        0x00000008, 0x4e47534f, 0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x00000048,
        0x00000050, 0x00000012, 0x0100086a, 0x0400189c, 0x0011e000, 0x00000000, 0x00003333,
        0x0a0000ad, 0x0011e000, 0x00000000, 0x00004002, 0x00000000, 0x00000000, 0x00000000,
        0x00000000, 0x00004001, 0x00000001, 0x0100003e,
    ];
    let ps = words(&PS);
    let fs = shaders::fullscreen_vs();
    let mut rig = rig();
    run(
        &mut rig,
        &[
            Cmd::CreateShader {
                id: 70,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&fs),
            }
            .into(),
            Cmd::CreateShader {
                id: 71,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            }
            .into(),
            Cmd::CreateRasterizerState {
                id: 73,
                desc: RasterizerDesc {
                    fill: 3,
                    cull: 1,
                    depth_clip: true,
                    ..Default::default()
                },
            }
            .into(),
            Cmd::CreateTexture2D {
                id: 1,
                desc: Texture2DDesc {
                    bind_flags: BIND_UAV,
                    ..tex_desc(R32_SINT, 1, 1)
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into(),
            uav(10, 1, R32_SINT, 4, 0, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let st = PipelineState {
        vs: 70,
        ps: 71,
        input_layout: 0,
        rasterizer: 73,
        ..state()
    };
    let vp = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        min_depth: 0.0,
        max_depth: 0.0,
    }];
    // the producer's stream for a UAV-only draw: an attachment-less pass, its bindings
    let views = [10u32];
    let draw = || -> [Any<'_>; 6] {
        [
            Cmd::BeginPass {
                colors: List::Slice(&[]),
                depth: DepthAttachment::default(),
            }
            .into(),
            Cmd::SetState { state: st }.into(),
            uavs(ShaderStage::Pixel, 0, &views),
            Cmd::SetViewports {
                viewports: List::Slice(&vp),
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
        ]
    };
    let mut next_id = 100u32;
    let mut read = |rig: &mut Rig| -> i32 {
        next_id += 1;
        let id = next_id;
        run(
            rig,
            &[
                Cmd::CreateTexture2D {
                    id,
                    desc: Texture2DDesc {
                        bind_flags: 0,
                        usage: 3, // STAGING
                        cpu_access: 0x20000,
                        ..tex_desc(R32_SINT, 1, 1)
                    },
                    row_pitch: 0,
                    init: Data::None,
                }
                .into(),
                Ext::CopyResource { dst: id, src: 1 }.into(),
            ],
        );
        let v = to_words(&readback(rig, id, 0, 4))[0] as i32;
        run(rig, &[Cmd::Destroy { id }.into()]);
        v
    };
    let rounds = std::env::var("VMM_UAV_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200u32);
    let mut bad = Vec::new();
    for round in 0..rounds {
        let clear = Ext::ClearUnorderedAccessView {
            view: 10,
            float: false,
            values: [0; 4],
        };
        rig.exec_cmds(&[clear, clear]);
        run(&mut rig, &draw());
        let one = read(&mut rig);
        for _ in 0..4 {
            run(&mut rig, &draw());
        }
        let five = read(&mut rig);
        if (one, five) != (100, 500) && bad.len() < 16 {
            bad.push((round, one, five));
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        bad,
        Vec::new(),
        "(round, after 1 draw, after 5) of {rounds}"
    );
}

/// `work` adds `per` to word 0 of resource 1 (UAV view 10, cleared first) through UAV
/// atomics; after one `work` and after four more, CopyResource into a staging resource
/// and its readback must see every add (D3D11 orders UAV writes before a later copy).
/// Returns up to 16 wrong (round, after 1, after 5).
fn atomics_land_before_copies(
    rig: &mut Rig,
    texture: bool,
    per: i32,
    work: &dyn Fn(&mut Rig),
) -> Vec<(u32, i32, i32)> {
    const R32_SINT: u32 = 43;
    let mut next_id = 100u32;
    let mut read = |rig: &mut Rig| -> i32 {
        next_id += 1;
        let id = next_id;
        let staging: Any<'_> = if texture {
            Cmd::CreateTexture2D {
                id,
                desc: Texture2DDesc {
                    bind_flags: 0,
                    usage: 3, // STAGING
                    cpu_access: 0x20000,
                    ..tex_desc(R32_SINT, 1, 1)
                },
                row_pitch: 0,
                init: Data::None,
            }
            .into()
        } else {
            Cmd::CreateBuffer {
                id,
                desc: BufferDesc {
                    size: 4,
                    usage: 3,
                    cpu_access: 0x20000,
                    ..Default::default()
                },
                init: Data::None,
            }
            .into()
        };
        run(
            rig,
            &[staging, Ext::CopyResource { dst: id, src: 1 }.into()],
        );
        let v = to_words(&readback(rig, id, 0, 4))[0] as i32;
        run(rig, &[Cmd::Destroy { id }.into()]);
        v
    };
    let rounds = std::env::var("VMM_UAV_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200u32);
    let mut bad = Vec::new();
    for round in 0..rounds {
        let clear = Ext::ClearUnorderedAccessView {
            view: 10,
            float: false,
            values: [0; 4],
        };
        rig.exec_cmds(&[clear, clear]);
        work(rig);
        let one = read(rig);
        for _ in 0..4 {
            work(rig);
        }
        let five = read(rig);
        if (one, five) != (per, 5 * per) && bad.len() < 16 {
            bad.push((round, one, five));
        }
    }
    assert_eq!(rig.take_errors(), vec![]);
    bad
}

/// InterlockedAdd from 100 compute threads into an R32_SINT UAV texture (or a raw buffer
/// UAV), dispatches then CopyResource: every dispatch's adds must be in the copy.
fn dispatch_atomics_then_copy(texture: bool) {
    const R32_SINT: u32 = 43;
    let shader = cs([10, 10, 1], |a| {
        if texture {
            dcl_uav_typed(a, 0, dim::TEX2D, RET_SINT);
            a.ins(
                "atomic_iadd",
                &[u(0, "x"), Opnd::imm([0; 4]), Opnd::imm1(1)],
            );
        } else {
            dcl_uav_raw(a, 0);
            a.ins("atomic_iadd", &[u(0, "x"), Opnd::imm1(0), Opnd::imm1(1)]);
        }
    });
    let mut rig = rig();
    let resource: Any<'_> = if texture {
        Cmd::CreateTexture2D {
            id: 1,
            desc: Texture2DDesc {
                bind_flags: BIND_UAV,
                ..tex_desc(R32_SINT, 1, 1)
            },
            row_pitch: 0,
            init: Data::None,
        }
        .into()
    } else {
        buffer(1, &[0; 4], BIND_UAV, 0)
    };
    let view = if texture {
        uav(10, 1, R32_SINT, 4, 0, 1)
    } else {
        raw_uav(10, 1, 0, 1)
    };
    run(&mut rig, &[resource, view, cs_shader(20, &shader)]);
    assert_eq!(rig.take_errors(), vec![]);
    let work = |rig: &mut Rig| {
        run(
            rig,
            &[
                set_cs(20),
                uavs(ShaderStage::Compute, 0, &[10]),
                dispatch(1, 1, 1),
            ],
        )
    };
    let bad = atomics_land_before_copies(&mut rig, texture, 100, &work);
    assert_eq!(bad, Vec::new(), "(round, after 1 dispatch, after 5)");
}

#[test]
fn compute_texture_atomics_land_before_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    dispatch_atomics_then_copy(true);
}

#[test]
fn compute_buffer_atomics_land_before_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    dispatch_atomics_then_copy(false);
}

/// test_draw_uav_only with a raw buffer UAV: attachment-less 10x10 draws adding 1 per
/// pixel to word 0, then CopyResource into a staging buffer.
#[test]
fn uav_only_buffer_draws_land_before_a_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let ps = shaders::ps(&[shaders::pos_in()], |a| {
        dcl_uav_raw(a, 0);
        a.ins("atomic_iadd", &[u(0, "x"), Opnd::imm1(0), Opnd::imm1(1)]);
    });
    let fs = shaders::fullscreen_vs();
    let mut rig = rig();
    run(
        &mut rig,
        &[
            Cmd::CreateShader {
                id: 70,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&fs),
            }
            .into(),
            Cmd::CreateShader {
                id: 71,
                stage: ShaderStage::Pixel,
                dxbc: Data::Inline(&ps),
            }
            .into(),
            Cmd::CreateRasterizerState {
                id: 73,
                desc: RasterizerDesc {
                    fill: 3,
                    cull: 1,
                    depth_clip: true,
                    ..Default::default()
                },
            }
            .into(),
            buffer(1, &[0; 4], BIND_UAV, 0),
            raw_uav(10, 1, 0, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    let st = PipelineState {
        vs: 70,
        ps: 71,
        input_layout: 0,
        rasterizer: 73,
        ..state()
    };
    let vp = [Viewport {
        x: 0.0,
        y: 0.0,
        width: 10.0,
        height: 10.0,
        min_depth: 0.0,
        max_depth: 0.0,
    }];
    let views = [10u32];
    let work = |rig: &mut Rig| {
        run(
            rig,
            &[
                Cmd::BeginPass {
                    colors: List::Slice(&[]),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::SetState { state: st }.into(),
                uavs(ShaderStage::Pixel, 0, &views),
                Cmd::SetViewports {
                    viewports: List::Slice(&vp),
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
            ],
        )
    };
    let bad = atomics_land_before_copies(&mut rig, false, 100, &work);
    assert_eq!(bad, Vec::new(), "(round, after 1 draw, after 5)");
}

/// Under `next` with ulong atomics, an R32G32_TYPELESS UAV texture is made RG32Uint with
/// ShaderAtomic usage. Its float views still behave like D3D's: SRV, RTV and UAV views of
/// R32G32_FLOAT (the pixel-format-view upgrade, together with ShaderAtomic), CopyResource
/// and CopySubresourceRegion to and from R32G32_FLOAT textures, and a Float UAV clear
/// through a float view (review b3b MED-1). On a GPU without ulong atomics the texture
/// stays RG32Float and the same results hold.
#[test]
fn typeless_rg32_uav_textures_keep_their_float_views() {
    vmmate_gpulock::gpu_test_guard!();
    const TYPELESS: u32 = 15;
    const FLOAT: u32 = 16;
    const UINT: u32 = 17;
    let mut rig = rig();
    rig.exec.set_caps_next(true);
    let atomic = rig.exec.atomic64();
    assert_eq!(
        rig.exec.gpu_hello().flags & vmmate_gpucmd::hello_flags::ATOMIC64 != 0,
        atomic
    );
    let fl = |v: &[f32]| -> Vec<u8> { v.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let a: Vec<f32> = (0..16).map(|i| i as f32 * 0.5).collect();
    let b: Vec<f32> = (0..16).map(|i| 100.0 + i as f32).collect();
    let (a_bytes, b_bytes) = (fl(&a), fl(&b));
    fn tex(id: u32, format: u32, bind_flags: u32, init: &[u8]) -> Any<'_> {
        Cmd::CreateTexture2D {
            id,
            desc: Texture2DDesc {
                bind_flags,
                ..tex_desc(format, 4, 2)
            },
            row_pitch: 32,
            init: Data::Inline(init),
        }
        .into()
    }
    let view = |id, kind, resource, format| -> Any<'static> {
        Cmd::CreateView {
            id,
            kind,
            desc: ViewDesc {
                resource,
                format,
                dimension: 4,
                mip: 0,
                mip_levels: 1,
                first_slice: 0,
                slices: 1,
            },
        }
        .into()
    };
    run(
        &mut rig,
        &[
            tex(1, TYPELESS, 0x20 | BIND_SRV | BIND_UAV, &a_bytes),
            tex(2, FLOAT, 0x20 | BIND_SRV, &b_bytes),
            tex(3, FLOAT, 0x20 | BIND_SRV, &b_bytes),
            view(20, ViewKind::ShaderResource, 1, FLOAT),
            view(21, ViewKind::RenderTarget, 1, FLOAT),
            uav(22, 1, FLOAT, 4, 0, 1),
            uav(23, 1, UINT, 4, 0, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![], "views of the typeless texture");
    // the float SRV/RTV/UAV views did not change the texels
    assert_eq!(
        to_floats(&readback(&mut rig, 1, 0, 64)),
        a,
        "after the views"
    );
    // CopyResource out to a float texture, and a region from one into the typeless texture
    run(
        &mut rig,
        &[
            Ext::CopyResource { dst: 3, src: 1 }.into(),
            Ext::CopySubresourceRegion {
                dst: 1,
                dst_subresource: 0,
                dst_x: 1,
                dst_y: 0,
                dst_z: 0,
                src: 2,
                src_subresource: 0,
                src_box: Some(Box3 {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: 1,
                    bottom: 1,
                    back: 1,
                }),
            }
            .into(),
        ],
    );
    assert_eq!(rig.take_errors(), vec![], "copies");
    assert_eq!(
        to_floats(&readback(&mut rig, 3, 0, 64)),
        a,
        "CopyResource out"
    );
    let mut want = a.clone();
    want[2] = b[0];
    want[3] = b[1];
    assert_eq!(to_floats(&readback(&mut rig, 1, 0, 64)), want, "region in");
    // a Float clear through the float UAV view
    run(
        &mut rig,
        &[Ext::ClearUnorderedAccessView {
            view: 22,
            float: true,
            values: [0.25f32, -2.0, 7.0, 9.0].map(f32::to_bits),
        }
        .into()],
    );
    assert_eq!(rig.take_errors(), vec![], "float clear");
    assert_eq!(
        to_floats(&readback(&mut rig, 1, 0, 64)),
        [0.25, -2.0].repeat(8),
        "float clear"
    );
}

/// ER1 (`VMMATE_GPU_RESUME`, docs/designs/gpu-resume.md): after a pass whose pixel shader
/// wrote UAVs, the next pass on the same target continues the encoder when its draws do not
/// touch what was written; a later pass that binds the written UAV again splits, and its
/// draw sees every write.
#[test]
fn pixel_uav_writes_keep_the_encoder_for_draws_that_do_not_touch_them() {
    vmmate_gpulock::gpu_test_guard!();
    let frame = |resume: bool| {
        let mut rig = Rig::new();
        if resume {
            rig.exec.set_resume(vmmate_gpucmd::resume::Mode::On);
        }
        let (verts, vs, ps) = (triangle(), vertex_shader(), pixel_shader());
        let vs_cb = floats(&[0.5, 1.0, 1.0, 1.0]);
        rig.exec_cmds(&setup_cmds(&verts, &vs, &ps, &vs_cb, DXGI_R8G8B8A8_UNORM));
        assert_eq!(rig.take_errors(), vec![]);
        rig.heap = vec![0; 4 << 20];
        let fs = shaders::fullscreen_vs();
        let writer = ps_uav(|a| {
            a.ins("store_raw", &[u(1, "x"), x(1), x(2)]);
        });
        let reader = ps_uav(|a| {
            a.ins(
                "ld_raw",
                &[
                    r(0, "z"),
                    x(1),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[1], "xxxx"),
                ],
            )
            .ins("ieq", &[r(0, "z"), Opnd::sel1(reg::TEMP, &[0], "z"), x(2)])
            .ins(
                "and",
                &[
                    o(0, "x"),
                    Opnd::sel1(reg::TEMP, &[0], "z"),
                    Opnd::imm1(1.0f32.to_bits()),
                ],
            );
        });
        let green = shaders::ps(&[shaders::pos_in()], |a| {
            a.ins("mov", &[o(0, "xyzw"), Opnd::immf([0.0, 1.0, 0.0, 1.0])]);
        });
        let counter = [0u8; 4];
        let zeros = vec![0u8; 16 * 16 * 4];
        run(
            &mut rig,
            &[
                Cmd::CreateShader {
                    id: 70,
                    stage: ShaderStage::Vertex,
                    dxbc: Data::Inline(&fs),
                }
                .into(),
                Cmd::CreateShader {
                    id: 71,
                    stage: ShaderStage::Pixel,
                    dxbc: Data::Inline(&writer),
                }
                .into(),
                Cmd::CreateShader {
                    id: 72,
                    stage: ShaderStage::Pixel,
                    dxbc: Data::Inline(&reader),
                }
                .into(),
                Cmd::CreateShader {
                    id: 78,
                    stage: ShaderStage::Pixel,
                    dxbc: Data::Inline(&green),
                }
                .into(),
                Cmd::CreateRasterizerState {
                    id: 73,
                    desc: RasterizerDesc {
                        fill: 3,
                        cull: 1,
                        depth_clip: true,
                        ..Default::default()
                    },
                }
                .into(),
                buffer(74, &zeros, BIND_UAV, 0),
                buffer(75, &counter, BIND_UAV, 0),
                raw_uav(76, 74, 0, 256),
                raw_uav(77, 75, 0, 1),
            ],
        );
        assert_eq!(rig.take_errors(), vec![]);
        let st = |ps| PipelineState {
            vs: 70,
            ps,
            input_layout: 0,
            rasterizer: 73,
            ..state()
        };
        let draw = Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        };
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
        let clear = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Clear,
            clear: [0.0, 0.0, 1.0, 1.0],
        }];
        let load = [ColorAttachment {
            rtv: RTV,
            load: LoadAction::Load,
            clear: [0.0; 4],
        }];
        let before = rig.stats();
        run(
            &mut rig,
            &[
                // pass 1 writes u1 (every pixel) and counts into u2
                Cmd::BeginPass {
                    colors: List::Slice(&clear),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::SetViewports {
                    viewports: List::Slice(&VIEWPORT),
                }
                .into(),
                uavs(ShaderStage::Pixel, 1, &[76, 77]),
                Cmd::SetState { state: st(71) }.into(),
                draw.into(),
                Cmd::EndPass.into(),
                // pass 2 draws green on the left half and touches neither UAV
                Cmd::BeginPass {
                    colors: List::Slice(&load),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::SetViewports {
                    viewports: List::Slice(&left),
                }
                .into(),
                Cmd::SetState { state: st(78) }.into(),
                draw.into(),
                Cmd::EndPass.into(),
                // pass 3 reads u1 back on the right half: red where every write landed
                Cmd::BeginPass {
                    colors: List::Slice(&load),
                    depth: DepthAttachment::default(),
                }
                .into(),
                Cmd::SetViewports {
                    viewports: List::Slice(&right),
                }
                .into(),
                uavs(ShaderStage::Pixel, 1, &[76, 77]),
                Cmd::SetState { state: st(72) }.into(),
                draw.into(),
                Cmd::EndPass.into(),
            ],
        );
        assert_eq!(rig.take_errors(), vec![]);
        let s = rig.stats();
        let encoders = s.render_encoders - before.render_encoders;
        let px = readback(&mut rig, RT, 0, 16 * 16 * 4);
        for (i, p) in px.as_chunks::<4>().0.iter().enumerate() {
            let want = if i % 16 < 8 {
                [0, 255, 0, 255]
            } else {
                [255, 0, 0, 255]
            };
            assert_eq!(*p, want, "pixel {i} (RGBA), resume {resume}");
        }
        assert_eq!(to_words(&readback(&mut rig, 75, 0, 4)), [256 + 128]);
        let want: Vec<u32> = (1..=256).collect();
        assert_eq!(to_words(&readback(&mut rig, 74, 0, 1024)), want);
        (encoders, s.er1)
    };
    let (off, _) = frame(false);
    let (on, er1) = frame(true);
    assert_eq!(er1.uav_lingered, 2, "{er1:?}");
    assert_eq!(er1.uav_kept, 1, "{er1:?}");
    assert_eq!(er1.uav_split_conflict, 1, "{er1:?}");
    // one drain (a drain ends with a commit): with ER1 pass 2 continues pass 1's encoder and
    // pass 3 splits at its read of u1; without, pass 1's UAV writes end its encoder and pass 3
    // continues pass 2's
    assert_eq!((on, off), (2, 2));
}

/// A shader declaring a larger cb0 than the previous one, with no SetConstantBuffers between
/// the dispatches: the executor re-sends the slot padded to the new declared size, so rows
/// past the bound 16 bytes read 0 (a sized `constant` struct
/// may be read whole).
#[test]
fn larger_constant_buffer_declaration_reads_zeros_past_the_bound_bytes() {
    vmmate_gpulock::gpu_test_guard!();
    const BIND_CB: u32 = 4;
    let mut rig = rig();
    let small = cs([1, 1, 1], |a| {
        shaders::dcl_cb(a, 0, 1);
        dcl_uav_raw(a, 0);
        a.ins("store_raw", &[u(0, "x"), Opnd::imm1(0), cb(0, 0, "x")]);
    });
    let large = cs([1, 1, 1], |a| {
        shaders::dcl_cb(a, 0, 8);
        dcl_uav_raw(a, 0);
        for i in 0..8 {
            a.ins("store_raw", &[u(0, "x"), Opnd::imm1(4 * i), cb(0, i, "x")]);
        }
    });
    let row = words(&[7, 7, 7, 7]);
    let init = words(&[SENTINEL; 8]);
    run(
        &mut rig,
        &[
            cs_shader(130, &small),
            cs_shader(131, &large),
            buffer(100, &row, BIND_CB, 0),
            buffer(101, &init, BIND_UAV, 0),
            raw_uav(102, 101, 0, 8),
            Cmd::SetConstantBuffer {
                stage: ShaderStage::Compute,
                slot: 0,
                buffer: 100,
                offset: 0,
                size: 0,
            }
            .into(),
            uavs(ShaderStage::Compute, 0, &[102]),
            set_cs(130),
            dispatch(1, 1, 1),
            set_cs(131),
            dispatch(1, 1, 1),
        ],
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        to_words(&readback(&mut rig, 101, 0, 32)),
        [7, 0, 0, 0, 0, 0, 0, 0]
    );
}
