//! Shared by the AIR test binaries (air.rs, air_off.rs, air_selftest_off.rs): compute shaders
//! the AIR front end emits, one it does not (it reads an SRV), and a rig run that binds raw
//! UAVs (and an optional raw SRV), dispatches and reads every UAV back.
#![allow(dead_code, reason = "each AIR test binary uses a part of the rig")]

use crate::common::*;
use crate::shaders;
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const OFF: u64 = 1 << 15;
pub const SENTINEL: u32 = 0xdead_beef;
const R32_TYPELESS: u32 = 39;
const BIND_SRV: u32 = 8;
const BIND_UAV: u32 = 0x80;

pub struct Case {
    pub name: &'static str,
    pub dxbc: Vec<u8>,
    /// Words of each raw UAV u0, u1, .. (filled with SENTINEL).
    pub uavs: Vec<u32>,
    /// The raw SRV t0's words, if the shader reads one.
    pub srv: Option<Vec<u32>>,
    pub groups: u32,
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

fn cs(body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    a.full("dcl_temps", 0, &[], &[], &[4]);
    a.full("dcl_thread_group", 0, &[], &[], &[64, 1, 1]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn imm(v: u32) -> Opnd {
    Opnd::imm1(v)
}

fn uav_raw(a: &mut Asm, n: u32) {
    a.ins(
        "dcl_unordered_access_view_raw",
        &[Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n])],
    );
}

/// Integer and float ALU, a loop with a conditional break, if/else: u0[tid] per thread.
fn alu_loops() -> Vec<u8> {
    cs(|a| {
        uav_raw(a, 0);
        a.ins("mov", &[r(0, "x"), imm(0)])
            .ins("mov", &[r(1, "x"), imm(0)])
            .ins("loop", &[])
            .ins("uge", &[r(2, "x"), x(1), tid("x")])
            .insc("breakc", 0x80, &[x(2)])
            .ins("iadd", &[r(0, "x"), x(0), x(1)])
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("endloop", &[])
            .ins("and", &[r(2, "x"), tid("x"), imm(1)])
            .insc("if", 0x80, &[x(2)])
            .ins("utof", &[r(3, "x"), x(0)])
            .ins("mul", &[r(3, "x"), x(3), Opnd::immf([2.0; 4])])
            .ins("add", &[r(3, "x"), x(3), Opnd::immf([0.5; 4])])
            .ins("ftou", &[r(0, "x"), x(3)])
            .ins("else", &[])
            .ins("ishl", &[r(2, "x"), x(0), imm(1)])
            .ins("iadd", &[r(0, "x"), x(0), x(2)])
            .ins("xor", &[r(0, "x"), x(0), imm(0x5a5a)])
            .ins("endif", &[])
            .ins("ishl", &[r(1, "x"), tid("x"), imm(2)])
            .ins("store_raw", &[u(0, "x"), x(1), x(0)]);
    })
}

/// NaN and Inf survive float compares and the usual NaN sanitising: x is +Inf for even threads
/// and a quiet NaN for odd ones (from the thread id, so nothing folds it), and u0[4 * tid..] =
/// (x != x, x == x, x != x ? 0 : x, x >= 1e30). A backend that assumes no NaN or Inf (LLVM
/// nnan/ninf) folds these.
fn nan_inf() -> Vec<u8> {
    cs(|a| {
        uav_raw(a, 0);
        a.ins("and", &[r(0, "x"), tid("x"), imm(1)])
            .ins("ishl", &[r(0, "x"), x(0), imm(22)])
            .ins("or", &[r(0, "x"), x(0), imm(0x7f80_0000)])
            .ins("ne", &[r(1, "x"), x(0), x(0)])
            .ins("eq", &[r(1, "y"), x(0), x(0)])
            .ins("movc", &[r(1, "z"), x(1), imm(0), x(0)])
            .ins("ge", &[r(1, "w"), x(0), Opnd::immf([1e30; 4])])
            .ins("ishl", &[r(2, "x"), tid("x"), imm(4)])
            .ins(
                "store_raw",
                &[u(0, "xyzw"), x(2), Opnd::src(reg::TEMP, &[1], "xyzw")],
            );
    })
}

/// The inputs of [`ftoi_edge`]: NaN, +-Inf, out of range both ways, in range, and past u32.
pub const EDGE: [f32; 8] = [
    f32::NAN,
    f32::INFINITY,
    f32::NEG_INFINITY,
    3e9,
    -3e9,
    1.5,
    -1.5,
    5e9,
];

/// D3D float-to-integer conversions at their edges (NaN gives 0, out of range saturates), with
/// source modifiers: x = icb[tid & 7].x from [`EDGE`] (an index the compiler cannot fold),
/// u0[4 * tid..] = (ftoi x, ftou x, ftoi -x, ftou |x|).
fn ftoi_edge() -> Vec<u8> {
    cs(|a| {
        uav_raw(a, 0);
        let rows: Vec<u32> = EDGE.iter().flat_map(|v| [v.to_bits(), 0, 0, 0]).collect();
        a.icb(&rows);
        a.ins("and", &[r(0, "x"), tid("x"), imm(7)])
            .ins(
                "mov",
                &[
                    r(1, "x"),
                    Opnd::new(
                        reg::IMMEDIATE_CONSTANT_BUFFER,
                        4,
                        (1, 0),
                        &[Idx::Rel(0, x(0))],
                    ),
                ],
            )
            .ins("ftoi", &[r(2, "x"), x(1)])
            .ins("ftou", &[r(2, "y"), x(1)])
            .ins("ftoi", &[r(2, "z"), x(1).negate()])
            .ins("ftou", &[r(2, "w"), x(1).abs()])
            .ins("ishl", &[r(3, "x"), tid("x"), imm(4)])
            .ins(
                "store_raw",
                &[u(0, "xyzw"), x(3), Opnd::src(reg::TEMP, &[2], "xyzw")],
            );
    })
}

/// An immediate constant buffer indexed by the thread: u0[tid] = icb[tid & 7].x + tid.
fn icb() -> Vec<u8> {
    cs(|a| {
        uav_raw(a, 0);
        a.icb(&[
            3, 0, 0, 0, 5, 0, 0, 0, 7, 0, 0, 0, 11, 0, 0, 0, 13, 0, 0, 0, 17, 0, 0, 0, 19, 0, 0, 0,
            23, 0, 0, 0,
        ]);
        a.ins("and", &[r(0, "x"), tid("x"), imm(7)])
            .ins(
                "mov",
                &[
                    r(1, "x"),
                    Opnd::new(
                        reg::IMMEDIATE_CONSTANT_BUFFER,
                        4,
                        (1, 0),
                        &[Idx::Rel(0, x(0))],
                    ),
                ],
            )
            .ins("iadd", &[r(1, "x"), x(1), tid("x")])
            .ins("ishl", &[r(0, "x"), tid("x"), imm(2)])
            .ins("store_raw", &[u(0, "x"), x(0), x(1)]);
    })
}

/// TGSM, a group barrier and buffer atomics whose sum is order-free: u0[0] += g0[63 - l] for
/// every thread, u1[tid] = 3 * g0[63 - l].
fn tgsm_atomics() -> Vec<u8> {
    cs(|a| {
        uav_raw(a, 0);
        uav_raw(a, 1);
        a.full(
            "dcl_thread_group_shared_memory_raw",
            0,
            &[],
            &[Opnd::bare(reg::THREAD_GROUP_SHARED_MEMORY, &[0])],
            &[256],
        );
        let lid = Opnd::scalar(reg::INPUT_THREAD_ID_IN_GROUP_FLATTENED, &[]);
        a.ins("ishl", &[r(0, "x"), lid.clone(), imm(2)])
            .ins("iadd", &[r(1, "x"), tid("x"), imm(100)])
            .ins("store_raw", &[g(0, "x"), x(0), x(1)])
            .insc("sync", 3, &[])
            .ins("ineg", &[r(2, "x"), lid])
            .ins("iadd", &[r(2, "x"), x(2), imm(63)])
            .ins("ishl", &[r(2, "x"), x(2), imm(2)])
            .ins(
                "ld_raw",
                &[
                    r(3, "x"),
                    x(2),
                    Opnd::src(reg::THREAD_GROUP_SHARED_MEMORY, &[0], "xxxx"),
                ],
            )
            .ins("atomic_iadd", &[u(0, "x"), imm(0), x(3)])
            .ins("ishl", &[r(2, "x"), x(3), imm(1)])
            .ins("iadd", &[r(3, "x"), x(3), x(2)])
            .ins("ishl", &[r(0, "x"), tid("x"), imm(2)])
            .ins("store_raw", &[u(1, "x"), x(0), x(3)]);
    })
}

/// The compute shaders the AIR front end emits (two thread groups each).
pub fn air_cases() -> Vec<Case> {
    vec![
        Case {
            name: "alu_loops",
            dxbc: alu_loops(),
            uavs: vec![130],
            srv: None,
            groups: 2,
        },
        Case {
            name: "icb",
            dxbc: icb(),
            uavs: vec![130],
            srv: None,
            groups: 2,
        },
        Case {
            name: "tgsm_atomics",
            dxbc: tgsm_atomics(),
            uavs: vec![1, 130],
            srv: None,
            groups: 2,
        },
        Case {
            name: "nan_inf",
            dxbc: nan_inf(),
            uavs: vec![514],
            srv: None,
            groups: 2,
        },
        Case {
            name: "ftoi_edge",
            dxbc: ftoi_edge(),
            uavs: vec![514],
            srv: None,
            groups: 2,
        },
        Case {
            name: "tgsm_barrier",
            dxbc: shaders::cs::tgsm_barrier(),
            uavs: vec![130],
            srv: None,
            groups: 2,
        },
    ]
}

/// A shader the AIR front end leaves on MSL (it reads a raw SRV): the translator's raw copy.
pub fn srv_case() -> Case {
    Case {
        name: "raw_copy",
        dxbc: shaders::cs::raw_copy(),
        uavs: vec![24, 2],
        srv: Some((0..20).collect()),
        groups: 1,
    }
}

/// The words each case's shader leaves in its UAVs, computed on the CPU (two 64-thread groups).
pub fn expected(name: &str) -> Option<Vec<Vec<u32>>> {
    let threads = 0..128u32;
    let pad = |mut v: Vec<u32>, n: usize| {
        v.resize(n, SENTINEL);
        v
    };
    Some(match name {
        "alu_loops" => vec![pad(
            threads
                .map(|t| {
                    let s = (0..t).sum::<u32>();
                    if t & 1 == 1 {
                        (s as f32 * 2.0 + 0.5) as u32
                    } else {
                        s.wrapping_mul(3) ^ 0x5a5a
                    }
                })
                .collect(),
            130,
        )],
        "icb" => {
            let icb = [3u32, 5, 7, 11, 13, 17, 19, 23];
            vec![pad(
                threads.map(|t| icb[(t & 7) as usize] + t).collect(),
                130,
            )]
        }
        "tgsm_atomics" => {
            let per = |t: u32| (t & !63) + (63 - (t & 63)) + 100;
            let sum = threads.clone().map(per).fold(SENTINEL, u32::wrapping_add);
            vec![vec![sum], pad(threads.map(|t| per(t) * 3).collect(), 130)]
        }
        "tgsm_barrier" => vec![pad(threads.map(|t| 64 - (t & 63)).collect(), 130)],
        "nan_inf" => vec![pad(
            threads
                .flat_map(|t| {
                    if t & 1 == 1 {
                        [!0, 0, 0, 0]
                    } else {
                        [0, !0, 0x7f80_0000, !0]
                    }
                })
                .collect(),
            514,
        )],
        "ftoi_edge" => vec![pad(
            threads
                .flat_map(|t| {
                    let x = EDGE[(t & 7) as usize];
                    [
                        x as i32 as u32,
                        x as u32,
                        (-x) as i32 as u32,
                        x.abs() as u32,
                    ]
                })
                .collect(),
            514,
        )],
        "raw_copy" => vec![
            (0..24)
                .map(|i| if i < 20 { i + 1000 } else { 1000 })
                .collect(),
            vec![80, 96],
        ],
        _ => return None,
    })
}

/// The AIR rig compares AIR and MSL builds of the same shader, so the per-thread loop budget
/// (`VMMATE_SHADER_LOOP_BUDGET`, default on) is off for these binaries: with it on,
/// a looping kernel stays on the MSL route by design ("loop budget" fallback) and has no AIR arm.
/// The budget has its own tests in vmmate-dxbc and vmmate-gpu.
fn loop_budget_off() {
    static DONE: std::sync::Once = std::sync::Once::new();
    // SAFETY: before any executor of this binary exists (run() is the rig's only way to one, and
    // every test holds the GPU test lock; Once blocks any other caller until it returns).
    DONE.call_once(|| unsafe { std::env::set_var("VMMATE_SHADER_LOOP_BUDGET", "0") });
}

/// Runs `case` on a fresh executor: its UAVs' words after one dispatch, and the rig's stats.
pub fn run(case: &Case) -> (Vec<Vec<u32>>, vmmate_gpu::Stats) {
    loop_budget_off();
    let mut rig = Rig::new();
    rig.heap = vec![0; 1 << 20];
    let mut cmds: Vec<Any<'_>> = Vec::new();
    let inits: Vec<Vec<u8>> = case
        .uavs
        .iter()
        .map(|&n| words(&vec![SENTINEL; n as usize]))
        .collect();
    let srv = case.srv.as_ref().map(|w| words(w));
    let mut views = Vec::new();
    for (i, (init, &n)) in inits.iter().zip(&case.uavs).enumerate() {
        let id = i as u32 + 1;
        cmds.push(buffer(id, init, BIND_UAV));
        cmds.push(raw_uav(100 + id, id, n));
        views.push(100 + id);
    }
    if let (Some(s), Some(w)) = (&srv, &case.srv) {
        cmds.push(buffer(50, s, BIND_SRV));
        cmds.push(raw_srv(150, 50, w.len() as u32));
    }
    cmds.push(
        Cmd::CreateShader {
            id: 200,
            stage: ShaderStage::Compute,
            dxbc: Data::Inline(&case.dxbc),
        }
        .into(),
    );
    cmds.push(Ext::SetComputeShader { shader: 200 }.into());
    if case.srv.is_some() {
        cmds.push(
            Cmd::SetShaderResources {
                stage: ShaderStage::Compute,
                start_slot: 0,
                views: List::Slice(&[150]),
            }
            .into(),
        );
    }
    cmds.push(
        Ext::SetUnorderedAccessViews {
            stage: ShaderStage::Compute,
            start_slot: 0,
            views: List::Slice(&views),
            counts: List::Slice(&[]),
        }
        .into(),
    );
    cmds.push(
        Ext::Dispatch {
            x: case.groups,
            y: 1,
            z: 1,
        }
        .into(),
    );
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![], "{}", case.name);
    let out = case
        .uavs
        .iter()
        .enumerate()
        .map(|(i, &n)| to_words(&readback(&mut rig, i as u32 + 1, u64::from(n) * 4)))
        .collect();
    assert_eq!(rig.take_errors(), vec![], "{}", case.name);
    (out, rig.stats())
}

fn buffer(id: u32, init: &[u8], bind_flags: u32) -> Any<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: init.len() as u32,
            bind_flags,
            ..Default::default()
        },
        init: Data::Inline(init),
    }
    .into()
}

fn raw_uav(id: u32, resource: u32, count: u32) -> Any<'static> {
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

fn raw_srv(id: u32, resource: u32, count: u32) -> Any<'static> {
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
    assert_eq!(rig.p.completed_fence(), fence, "fence after the readback");
    rig.heap[range].to_vec()
}
