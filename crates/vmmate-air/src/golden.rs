//! Golden kernels: small AIR compute kernels with known outputs. They are the C1 acceptance test
//! on the Mac (each must load through newLibraryWithData, build a compute pipeline and produce
//! its expected buffer contents) and the seed of the executor's start-up self-test.

use crate::air::{self, Access, AddrSpace, AirTarget, AtomicOp, Builtin, KernelArg, KernelSig};
use crate::bitcode::BitcodeOptions;
use crate::ir::{BinOp, CastOp, FastMath, IntPred, Module, NSW, NUW, Value};

/// One buffer of a golden dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenBuffer {
    pub index: u32,
    pub init: Vec<u8>,
    /// Expected contents after the dispatch (None: not checked).
    pub expect: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoldenCase {
    /// Kernel (function) name.
    pub kernel: &'static str,
    /// Threads per grid (x) and per threadgroup (x); y = z = 1.
    pub grid: u32,
    pub threadgroup: u32,
    pub buffers: Vec<GoldenBuffer>,
}

fn u32s(v: impl IntoIterator<Item = u32>) -> Vec<u8> {
    v.into_iter().flat_map(u32::to_le_bytes).collect()
}

fn f32s(v: impl IntoIterator<Item = f32>) -> Vec<u8> {
    v.into_iter().flat_map(f32::to_le_bytes).collect()
}

pub const FILL: &str = "air_golden_fill";
pub const SAXPY: &str = "air_golden_saxpy";
pub const REDUCE: &str = "air_golden_reduce";
pub const N: u32 = 256;
pub const TG: u32 = 64;

/// out[gid] = gid * 3 + 7
pub fn add_fill(m: &mut Module) {
    let i32t = m.i32();
    let f = air::define_kernel(
        m,
        &KernelSig {
            name: FILL.into(),
            args: vec![
                KernelArg::Buffer {
                    name: "out".into(),
                    elem: i32t,
                    type_name: "uint".into(),
                    addrspace: AddrSpace::Device,
                    access: Access::ReadWrite,
                    location: 0,
                },
                KernelArg::Builtin(Builtin::ThreadPositionInGrid),
            ],
            ..Default::default()
        },
    );
    let (three, seven, zero) = (m.const_u32(3), m.const_u32(7), m.const_u32(0));
    let i64t = m.i64();
    let mut b = m.builder(f);
    b.set_arg_name(0, "out");
    b.set_arg_name(1, "gid");
    let e = b.add_block("entry");
    b.position_at_end(e);
    let g = b.extract_element(Value::Arg(1), zero);
    let x = b.bin(BinOp::Mul, g, three, NUW | NSW);
    let v = b.bin(BinOp::Add, x, seven, NUW | NSW);
    let i = b.cast(CastOp::ZExt, g, i64t);
    let p = b.gep(true, Value::Arg(0), &[i]);
    b.store(v, p, 4, false);
    b.ret(None);
}

/// y[gid] = a * x[gid] + y[gid], with a in a constant buffer.
pub fn add_saxpy(m: &mut Module) {
    let ft = m.float();
    let buf = |name: &str, addrspace, access, location| KernelArg::Buffer {
        name: name.into(),
        elem: ft,
        type_name: "float".into(),
        addrspace,
        access,
        location,
    };
    let f = air::define_kernel(
        m,
        &KernelSig {
            name: SAXPY.into(),
            args: vec![
                buf("y", AddrSpace::Device, Access::ReadWrite, 0),
                buf("x", AddrSpace::Device, Access::Read, 1),
                buf("a", AddrSpace::Constant, Access::Read, 2),
                KernelArg::Builtin(Builtin::ThreadPositionInGrid),
            ],
            ..Default::default()
        },
    );
    let zero = m.const_u32(0);
    let i64t = m.i64();
    let mut b = m.builder(f);
    let e = b.add_block("entry");
    b.position_at_end(e);
    let g = b.extract_element(Value::Arg(3), zero);
    let i = b.cast(CastOp::ZExt, g, i64t);
    let px = b.gep(true, Value::Arg(1), &[i]);
    let py = b.gep(true, Value::Arg(0), &[i]);
    let x = b.load(px, 4, false);
    let y = b.load(py, 4, false);
    let a = b.load(Value::Arg(2), 4, false);
    let ax = b.fbin(BinOp::FMul, a, x, FastMath::NONE);
    let r = b.fbin(BinOp::FAdd, ax, y, FastMath::NONE);
    b.store(r, py, 4, false);
    b.ret(None);
}

/// A threadgroup tree sum of input[] in threadgroup memory (barriers, a loop with a phi), then
/// one device atomic add per threadgroup into total[0].
pub fn add_reduce(m: &mut Module) {
    let i32t = m.i32();
    let f = air::define_kernel(
        m,
        &KernelSig {
            name: REDUCE.into(),
            args: vec![
                KernelArg::Buffer {
                    name: "input".into(),
                    elem: i32t,
                    type_name: "uint".into(),
                    addrspace: AddrSpace::Device,
                    access: Access::Read,
                    location: 0,
                },
                KernelArg::Buffer {
                    name: "total".into(),
                    elem: i32t,
                    type_name: "uint".into(),
                    addrspace: AddrSpace::Device,
                    access: Access::ReadWrite,
                    location: 1,
                },
                KernelArg::Builtin(Builtin::ThreadPositionInThreadgroup),
                KernelArg::Builtin(Builtin::ThreadPositionInGrid),
            ],
            max_work_group_size: Some(TG),
            ..Default::default()
        },
    );
    let scratch = air::threadgroup_array(m, "air_golden_reduce.scratch", i32t, u64::from(TG), 4);
    let (zero, one, half) = (m.const_u32(0), m.const_u32(1), m.const_u32(TG / 2));
    let zero64 = m.const_i64(0);
    let i64t = m.i64();
    let mut b = m.builder(f);
    let entry = b.add_block("entry");
    let lp = b.add_block("loop");
    let add = b.add_block("add");
    let cont = b.add_block("cont");
    let tail = b.add_block("tail");
    let write = b.add_block("write");
    let exit = b.add_block("exit");

    b.position_at_end(entry);
    let lid = b.extract_element(Value::Arg(2), zero);
    let gid = b.extract_element(Value::Arg(3), zero);
    let g64 = b.cast(CastOp::ZExt, gid, i64t);
    let l64 = b.cast(CastOp::ZExt, lid, i64t);
    let pin = b.gep(true, Value::Arg(0), &[g64]);
    let v = b.load(pin, 4, false);
    let mine = b.gep(true, scratch, &[zero64, l64]);
    b.store(v, mine, 4, false);
    air::wg_barrier(&mut b, air::MEM_THREADGROUP);
    b.br(lp);

    b.position_at_end(lp);
    let s = b.phi(i32t);
    b.add_incoming(s, half, entry);
    let active = b.icmp(IntPred::Ult, lid, s);
    b.cond_br(active, add, cont);

    b.position_at_end(add);
    let other = b.bin(BinOp::Add, lid, s, NUW);
    let o64 = b.cast(CastOp::ZExt, other, i64t);
    let po = b.gep(true, scratch, &[zero64, o64]);
    let a = b.load(po, 4, false);
    let c = b.load(mine, 4, false);
    let sum = b.add(a, c);
    b.store(sum, mine, 4, false);
    b.br(cont);

    b.position_at_end(cont);
    air::wg_barrier(&mut b, air::MEM_THREADGROUP);
    let s2 = b.lshr(s, one);
    b.add_incoming(s, s2, cont);
    let done = b.icmp(IntPred::Eq, s2, zero);
    b.cond_br(done, tail, lp);

    b.position_at_end(tail);
    let first = b.icmp(IntPred::Eq, lid, zero);
    b.cond_br(first, write, exit);

    b.position_at_end(write);
    let p0 = b.gep(true, scratch, &[zero64, zero64]);
    let r = b.load(p0, 4, false);
    let dst = b.gep(true, Value::Arg(1), &[zero64]);
    air::atomic_rmw_i32(&mut b, AtomicOp::Add, dst, r);
    b.br(exit);

    b.position_at_end(exit);
    b.ret(None);
}

/// A golden module: one kernel, or all three when kernel is None.
pub fn module(target: &AirTarget, kernel: Option<&str>) -> Module {
    let mut m = air::new_module(target, "vmmate_air_golden.metal");
    let all = kernel.is_none();
    if all || kernel == Some(FILL) {
        add_fill(&mut m);
    }
    if all || kernel == Some(SAXPY) {
        add_saxpy(&mut m);
    }
    if all || kernel == Some(REDUCE) {
        add_reduce(&mut m);
    }
    m
}

/// The three golden kernels, each in its own module (the layout of the all-in-one library).
pub fn modules(target: &AirTarget) -> Vec<Module> {
    [FILL, SAXPY, REDUCE]
        .iter()
        .map(|k| module(target, Some(k)))
        .collect()
}

/// The golden library for one kernel, or for all three (one module per kernel) when kernel is None.
pub fn library(
    target: &AirTarget,
    kernel: Option<&str>,
    opts: &BitcodeOptions,
) -> Result<Vec<u8>, String> {
    let mods = match kernel {
        Some(k) => vec![module(target, Some(k))],
        None => modules(target),
    };
    air::metallib(&mods.iter().collect::<Vec<_>>(), target, opts)
}

/// The dispatches and their expected results.
pub fn cases() -> Vec<GoldenCase> {
    let input: Vec<u32> = (0..N)
        .map(|i| i.wrapping_mul(2_654_435_761) >> 20)
        .collect();
    let total: u32 = input.iter().fold(0u32, |a, &b| a.wrapping_add(b));
    vec![
        GoldenCase {
            kernel: FILL,
            grid: N,
            threadgroup: TG,
            buffers: vec![GoldenBuffer {
                index: 0,
                init: u32s((0..N).map(|_| 0xdead_beef)),
                expect: Some(u32s((0..N).map(|i| i * 3 + 7))),
            }],
        },
        GoldenCase {
            kernel: SAXPY,
            grid: N,
            threadgroup: TG,
            buffers: vec![
                GoldenBuffer {
                    index: 0,
                    init: f32s((0..N).map(|i| i as f32 * 0.5)),
                    expect: Some(f32s((0..N).map(|i| 2.0 * i as f32 + i as f32 * 0.5))),
                },
                GoldenBuffer {
                    index: 1,
                    init: f32s((0..N).map(|i| i as f32)),
                    expect: None,
                },
                GoldenBuffer {
                    index: 2,
                    init: f32s([2.0]),
                    expect: None,
                },
            ],
        },
        GoldenCase {
            kernel: REDUCE,
            grid: N,
            threadgroup: TG,
            buffers: vec![
                GoldenBuffer {
                    index: 0,
                    init: u32s(input),
                    expect: None,
                },
                GoldenBuffer {
                    index: 1,
                    init: u32s([0]),
                    expect: Some(u32s([total])),
                },
            ],
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_modules_verify_and_encode() {
        for k in [Some(FILL), Some(SAXPY), Some(REDUCE), None] {
            let m = module(&AirTarget::default(), k);
            assert!(m.verify().is_ok(), "{k:?}: {:?}", m.errors);
            let lib = library(&AirTarget::default(), k, &Default::default()).unwrap();
            let p = crate::metallib::parse(&lib).unwrap();
            assert_eq!(p.functions.len(), if k.is_some() { 1 } else { 3 });
        }
        let all = module(&AirTarget::default(), None);
        assert!(
            air::metallib(&[&all], &AirTarget::default(), &Default::default()).is_err(),
            "a module with three kernels is refused"
        );
        let fill = module(&AirTarget::default(), Some(FILL));
        let saxpy = module(&AirTarget::default(), Some(SAXPY));
        let t = AirTarget::default();
        assert!(air::metallib(&[&fill, &saxpy], &t, &Default::default()).is_ok());
        let e = air::metallib(&[&fill, &saxpy, &fill], &t, &Default::default()).unwrap_err();
        assert!(e.contains("more than one module"), "{e}");
    }

    #[test]
    fn expected_values_are_exact() {
        let c = cases();
        assert_eq!(c.len(), 3);
        // saxpy inputs are exact in f32, so a fused or unfused multiply-add gives the same bits
        for i in 0..N {
            let a = 2.0f32 * i as f32 + i as f32 * 0.5;
            assert_eq!(a, 2.0f32.mul_add(i as f32, i as f32 * 0.5));
        }
    }
}
