//! Compute shaders: raw / structured buffers, TGSM with barriers, atomics, typed UAVs.

use super::probe::{
    RET_FLOAT, RET_UINT, dcl_raw, dcl_structured, dcl_tex, dcl_tgsm_raw, dcl_thread_group,
    dcl_uav_raw, dcl_uav_structured, dcl_uav_typed, dim,
};
use super::temps;
use vmmate_dxbc::ShaderKind::Compute;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

fn cs(group: [u32; 3], body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Compute, 5, 0);
    temps(&mut a, 4);
    dcl_thread_group(&mut a, group[0], group[1], group[2]);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[], &[], &a)
}

fn tid(swz: &str) -> Opnd {
    Opnd::src(reg::INPUT_THREAD_ID, &[], swz)
}

fn lidx() -> Opnd {
    Opnd::scalar(reg::INPUT_THREAD_ID_IN_GROUP_FLATTENED, &[])
}

fn x(i: u32) -> Opnd {
    Opnd::sel1(reg::TEMP, &[i], "x")
}

fn imm(v: u32) -> Opnd {
    Opnd::imm1(v)
}

/// u0[16 i ..] = ld_raw(t0, 16 i) + 1000 (per word); u1.xy = (bufinfo t0, bufinfo u0).
pub fn raw_copy() -> Vec<u8> {
    cs([8, 1, 1], |a| {
        dcl_raw(a, 0);
        dcl_uav_raw(a, 0);
        dcl_uav_raw(a, 1);
        a.ins("ishl", &[r(0, "x"), tid("x"), imm(4)])
            .ins("ld_raw", &[r(1, "xyzw"), x(0), t(0, "xyzw")])
            .ins("iadd", &[r(1, "xyzw"), rs(1, "xyzw"), Opnd::imm([1000; 4])])
            .ins("store_raw", &[u(0, "xyzw"), x(0), rs(1, "xyzw")])
            .ins("bufinfo", &[r(2, "x"), t(0, "xxxx")])
            .ins(
                "bufinfo",
                &[
                    r(2, "y"),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
                ],
            )
            .ins("store_raw", &[u(1, "xy"), imm(0), rs(2, "xyxx")]);
    })
}

/// u1[i] (stride 8) = t1[i] (stride 12) words at byte offset 4.
pub fn structured_copy() -> Vec<u8> {
    cs([6, 1, 1], |a| {
        dcl_structured(a, 1, 12);
        dcl_uav_structured(a, 1, 8);
        a.ins(
            "ld_structured",
            &[r(0, "xy"), tid("x"), imm(4), t(1, "xyxx")],
        )
        .ins(
            "store_structured",
            &[u(1, "xy"), tid("x"), imm(0), rs(0, "xyxx")],
        );
    })
}

/// 64-thread groups: g0[l] = l + 1; barrier; u0[group * 64 + l] = g0[63 - l].
pub fn tgsm_barrier() -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_tgsm_raw(a, 0, 256);
        dcl_uav_raw(a, 0);
        a.ins("iadd", &[r(0, "x"), lidx(), imm(1)])
            .ins("ishl", &[r(1, "x"), lidx(), imm(2)])
            .ins("store_raw", &[g(0, "x"), x(1), rs(0, "x")])
            // sync_g_t: thread group sync + TGSM fence
            .insc("sync", 3, &[])
            .ins("ineg", &[r(2, "x"), lidx()])
            .ins("iadd", &[r(2, "x"), rs(2, "x"), imm(63)])
            .ins("ishl", &[r(2, "x"), rs(2, "x"), imm(2)])
            .ins(
                "ld_raw",
                &[
                    r(3, "x"),
                    x(2),
                    Opnd::src(reg::THREAD_GROUP_SHARED_MEMORY, &[0], "xxxx"),
                ],
            )
            .ins("ishl", &[r(1, "y"), tid("x"), imm(2)])
            .ins(
                "store_raw",
                &[u(0, "x"), Opnd::sel1(reg::TEMP, &[1], "y"), rs(3, "x")],
            );
    })
}

/// 64 threads: atomics on raw u0 (iadd, umax, imin, cmp_exch, an out-of-range add),
/// returned originals of an iadd to u1, and typed-UAV atomics on u2 (4x1 R32Uint).
pub fn atomics() -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_uav_raw(a, 0);
        dcl_uav_raw(a, 1);
        dcl_uav_typed(a, 2, dim::TEX2D, RET_UINT);
        a.ins("atomic_iadd", &[u(0, "x"), imm(0), imm(1)])
            .ins("imm_atomic_umax", &[r(0, "x"), u(0, "x"), imm(4), tid("x")])
            .ins("ineg", &[r(1, "x"), tid("x")])
            .ins("atomic_imin", &[u(0, "x"), imm(8), x(1)])
            .ins("iadd", &[r(1, "y"), tid("x"), imm(1000)])
            .ins(
                "imm_atomic_cmp_exch",
                &[
                    r(0, "y"),
                    u(0, "x"),
                    imm(12),
                    tid("x"),
                    Opnd::sel1(reg::TEMP, &[1], "y"),
                ],
            )
            .ins("imm_atomic_iadd", &[r(0, "z"), u(0, "x"), imm(16), imm(1)])
            // out of range (u0 is 5 words): dropped
            .ins("atomic_iadd", &[u(0, "x"), imm(20), imm(1)])
            .ins("ishl", &[r(2, "x"), tid("x"), imm(2)])
            .ins(
                "store_raw",
                &[u(1, "x"), x(2), Opnd::sel1(reg::TEMP, &[0], "z")],
            )
            .ins("and", &[r(3, "x"), tid("x"), imm(3)])
            .ins("mov", &[r(3, "yzw"), Opnd::imm([0; 4])])
            .ins("atomic_iadd", &[u(2, "x"), rs(3, "xyzw"), imm(1)]);
    })
}

/// 5x5 threads over a 4x4 R32Float typed UAV u0: write x + 10 y, read it back (same
/// thread), u1[y * 5 + x] = value + 0.5 (out-of-range writes dropped, reads 0).
pub fn typed_uav() -> Vec<u8> {
    cs([5, 5, 1], |a| {
        dcl_uav_typed(a, 0, dim::TEX2D, RET_FLOAT);
        dcl_uav_raw(a, 1);
        a.ins("utof", &[r(0, "xy"), tid("xyxx")])
            .ins(
                "mad",
                &[
                    r(0, "z"),
                    Opnd::sel1(reg::TEMP, &[0], "y"),
                    Opnd::imm1(10f32.to_bits()),
                    x(0),
                ],
            )
            .ins(
                "store_uav_typed",
                &[u(0, "xyzw"), tid("xyyy"), rs(0, "zzzz")],
            )
            .ins(
                "ld_uav_typed",
                &[
                    r(1, "x"),
                    tid("xyyy"),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
                ],
            )
            .ins("add", &[r(1, "x"), x(1), Opnd::imm1(0.5f32.to_bits())])
            .ins("imad", &[r(2, "x"), tid("y"), imm(5), tid("x")])
            .ins("ishl", &[r(2, "x"), x(2), imm(2)])
            .ins("store_raw", &[u(1, "x"), x(2), rs(1, "x")]);
    })
}

/// u0 (float) is only stored to, u1 (uint) only loaded: the translator declares them
/// access::write and access::read (Metal has no read_write for bgra8Unorm, RG*, RGB10A2).
/// u2[i] = u1[tid.xy].x; u0[tid.xy] = 0.25.
pub fn typed_uav_access() -> Vec<u8> {
    cs([4, 4, 1], |a| {
        dcl_uav_typed(a, 0, dim::TEX2D, RET_FLOAT);
        dcl_uav_typed(a, 1, dim::TEX2D, RET_UINT);
        dcl_uav_raw(a, 2);
        a.ins(
            "store_uav_typed",
            &[u(0, "xyzw"), tid("xyyy"), Opnd::immf([0.25; 4])],
        )
        .ins(
            "ld_uav_typed",
            &[
                r(1, "x"),
                tid("xyyy"),
                Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[1], "xxxx"),
            ],
        )
        .ins("imad", &[r(2, "x"), tid("y"), imm(4), tid("x")])
        .ins("ishl", &[r(2, "x"), x(2), imm(2)])
        .ins("store_raw", &[u(2, "x"), x(2), rs(1, "x")]);
    })
}

/// An SRV at t# (a high register: D3D11 allows t0-t127) next to a typed UAV u0 (Metal
/// texture(112)): loads t# and stores it to u0.
pub fn high_srv_with_typed_uav(t: u32) -> Vec<u8> {
    cs([4, 4, 1], |a| {
        dcl_tex(a, t, dim::TEX2D, RET_FLOAT);
        dcl_uav_typed(a, 0, dim::TEX2D, RET_FLOAT);
        a.ins(
            "ld",
            &[
                r(0, "xyzw"),
                tid("xyyy"),
                Opnd::src(reg::RESOURCE, &[t], "xyzw"),
            ],
        )
        .ins(
            "store_uav_typed",
            &[u(0, "xyzw"), tid("xyyy"), rs(0, "xyzw")],
        );
    })
}

/// Append / consume: each of 64 threads consumes one element of u0 (stride 4) and appends
/// it + 1 to u1 (stride 4) through the UAVs' hidden counters (buffer(8), buffer(9)).
pub fn append_consume() -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_uav_structured(a, 0, 4);
        dcl_uav_structured(a, 1, 4);
        a.ins("imm_atomic_consume", &[r(0, "x"), u(0, "x")])
            .ins(
                "ld_structured",
                &[
                    r(1, "x"),
                    x(0),
                    imm(0),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
                ],
            )
            .ins("iadd", &[r(1, "x"), x(1), imm(1)])
            .ins("imm_atomic_alloc", &[r(0, "y"), u(1, "x")])
            .ins(
                "store_structured",
                &[u(1, "x"), Opnd::sel1(reg::TEMP, &[0], "y"), imm(0), x(1)],
            );
    })
}

/// A hidden counter where the slot model has no room: `counter` on u`n` (an append),
/// with `raw` an extra raw UAV register declared beside it.
pub fn counter_on(n: u32, raw: Option<u32>, typed: bool) -> Vec<u8> {
    cs([1, 1, 1], |a| {
        if typed {
            dcl_uav_typed(a, n, dim::BUFFER, RET_UINT);
        } else {
            dcl_uav_structured(a, n, 4);
        }
        if let Some(m) = raw {
            dcl_uav_raw(a, m);
        }
        a.ins("imm_atomic_alloc", &[r(0, "x"), u(n, "x")]);
    })
}

/// One thread's wide store, word load and atomic on the same words:
/// thread i writes u0[4i..4i+4] = (i, i+1, i+2, i+3), loads word 4i+1, adds it to word 4i+2
/// atomically, and stores (loaded, atomic original) at u1[2i..2i+2].
pub fn wide_alias() -> Vec<u8> {
    cs([4, 1, 1], |a| {
        dcl_uav_raw(a, 0);
        dcl_uav_raw(a, 1);
        a.ins("ishl", &[r(0, "x"), tid("x"), imm(4)])
            .ins(
                "iadd",
                &[r(1, "xyzw"), tid("xxxx"), Opnd::imm([0, 1, 2, 3])],
            )
            .ins("store_raw", &[u(0, "xyzw"), x(0), rs(1, "xyzw")])
            .ins("iadd", &[r(0, "y"), x(0), imm(4)])
            .ins(
                "ld_raw",
                &[
                    r(2, "x"),
                    Opnd::sel1(reg::TEMP, &[0], "y"),
                    Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[0], "xxxx"),
                ],
            )
            .ins("iadd", &[r(0, "z"), x(0), imm(8)])
            .ins(
                "imm_atomic_iadd",
                &[r(2, "y"), u(0, "x"), Opnd::sel1(reg::TEMP, &[0], "z"), x(2)],
            )
            .ins("ishl", &[r(3, "x"), tid("x"), imm(3)])
            .ins("store_raw", &[u(1, "xy"), x(3), rs(2, "xyxx")]);
    })
}

pub fn all() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("cs_raw_copy", raw_copy()),
        ("cs_structured_copy", structured_copy()),
        ("cs_tgsm_barrier", tgsm_barrier()),
        ("cs_atomics", atomics()),
        ("cs_typed_uav", typed_uav()),
        ("cs_typed_uav_access", typed_uav_access()),
        ("cs_wide_alias", wide_alias()),
        ("cs_coherent_uavs", coherent_uavs()),
    ]
}

/// D3D11_SB_GLOBALLY_COHERENT_ACCESS in a UAV declaration's controls (opcode token bit 16).
const GLOBALLY_COHERENT: u32 = 1 << 5;

/// globallycoherent u0 (raw), u2 (structured, stride 8) and u3 (typed 2D uint) beside plain u1
/// (raw) and u4 (typed 2D uint): u0[4 i ..] += 1, u2[i].xy and u3[i, 0] are read, u3[i, 0] =
/// u0[4 i], u1[4 i] = u3[i, 0], u4[i, 0] = u2[i].x.
pub fn coherent_uavs() -> Vec<u8> {
    let uav = |n| Opnd::bare(reg::UNORDERED_ACCESS_VIEW, &[n]);
    let usrc = |n, swz| Opnd::src(reg::UNORDERED_ACCESS_VIEW, &[n], swz);
    cs([8, 1, 1], |a| {
        a.full(
            "dcl_unordered_access_view_raw",
            GLOBALLY_COHERENT,
            &[],
            &[uav(0)],
            &[],
        );
        dcl_uav_raw(a, 1);
        a.full(
            "dcl_unordered_access_view_structured",
            GLOBALLY_COHERENT,
            &[],
            &[uav(2)],
            &[8],
        );
        a.full(
            "dcl_unordered_access_view_typed",
            dim::TEX2D | GLOBALLY_COHERENT,
            &[],
            &[uav(3)],
            &[RET_UINT],
        );
        dcl_uav_typed(a, 4, dim::TEX2D, RET_UINT);
        a.ins("ishl", &[r(0, "x"), tid("x"), imm(4)])
            .ins("ld_raw", &[r(1, "xyzw"), x(0), usrc(0, "xyzw")])
            .ins("iadd", &[r(1, "xyzw"), rs(1, "xyzw"), Opnd::imm([1; 4])])
            .ins("store_raw", &[u(0, "xyzw"), x(0), rs(1, "xyzw")])
            .ins(
                "ld_structured",
                &[r(2, "xy"), tid("x"), imm(0), usrc(2, "xyxx")],
            )
            .ins("ld_uav_typed", &[r(3, "x"), tid("xyyy"), usrc(3, "xxxx")])
            .ins(
                "store_uav_typed",
                &[u(3, "xyzw"), tid("xyyy"), rs(1, "xxxx")],
            )
            .ins("store_raw", &[u(1, "x"), x(0), rs(3, "x")])
            .ins(
                "store_uav_typed",
                &[u(4, "xyzw"), tid("xyyy"), rs(2, "xxxx")],
            );
    })
}

/// 64-thread groups: a divergent loop (thread l runs l iterations), then a loop that
/// holds group syncs and leaves when g0[0] is 0, with a divergent loop nested in it.
pub fn barrier_loops() -> Vec<u8> {
    cs([64, 1, 1], |a| {
        dcl_tgsm_raw(a, 0, 256);
        let g0 = Opnd::src(reg::THREAD_GROUP_SHARED_MEMORY, &[0], "xxxx");
        a.ins("mov", &[r(0, "x"), lidx()])
            .ins("loop", &[])
            .insc("breakc", 0, &[x(0)])
            .ins("iadd", &[r(0, "x"), rs(0, "x"), imm(u32::MAX)])
            .ins("endloop", &[])
            .ins("loop", &[])
            .insc("sync", 3, &[])
            .ins("ld_raw", &[r(1, "x"), imm(0), g0])
            .insc("breakc", 0, &[x(1)])
            .ins("mov", &[r(2, "x"), lidx()])
            .ins("loop", &[])
            .insc("breakc", 0, &[x(2)])
            .ins("iadd", &[r(2, "x"), rs(2, "x"), imm(u32::MAX)])
            .ins("endloop", &[])
            .insc("sync", 3, &[])
            .ins("endloop", &[]);
    })
}
