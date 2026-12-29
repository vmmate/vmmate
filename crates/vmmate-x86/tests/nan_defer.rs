//! Deferred exact-NaN checks (x86-emulator.md 10.38, `jit/translate/defer.rs`): runs of float
//! operations checked once at their end, with a rollback and a second pass per operation when
//! one produced a NaN. Runs with NaNs at every position (operands, invalid operations, both
//! precisions, SSE and VEX, YMM upper halves, saved accumulators, upper halves known to be
//! zero) agree with the interpreter bit for bit, MXCSR included; a guest fault inside a run
//! after a NaN (a host page fault in generated code, a page fault of a checked operation's
//! memory operand, the #GP check of an aligned load) sees x86's NaN results. Its own test
//! binary: the guest fault handler is process-wide.

use std::sync::atomic::Ordering;
use vmmate_x86::jit::{
    self, AVXQ_DEFER, AVXQ_FORMS, AVXQ_LANES, Config, DEFER_RETRIES, DEFER_RUNS, Tso, fault,
};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Rng};
use vmmate_x86::{CpuState, Emulator, Exit, Fault, Mode};

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-no-defer",
            Mode::Jit,
            Config {
                nan_defer: false,
                ..Config::default()
            },
        ),
        (
            "jit-exact-de",
            Mode::Jit,
            Config {
                exact_de: true,
                ..Config::default()
            },
        ),
        (
            "jit-tso-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
        // OPT-NANACC2 (Config::nan_acc2): two accumulators, alone and with the pool registers
        // holding YMM upper halves (AVXQ, a self-loop's head)
        (
            "jit-nanacc2",
            Mode::Jit,
            Config {
                nan_acc2: true,
                ..Config::default()
            },
        ),
        (
            "jit-nanacc2-avxq",
            Mode::Jit,
            Config {
                nan_acc2: true,
                avxq: AVXQ_FORMS | AVXQ_LANES | AVXQ_DEFER,
                ycache_loop: true,
                ..Config::default()
            },
        ),
        (
            "jit-vra",
            Mode::Jit,
            Config {
                vra: true,
                nan_acc2: true,
                avxq: AVXQ_FORMS | AVXQ_LANES | AVXQ_DEFER,
                ycache_loop: true,
                statemap: true,
                ywb: true,
                ..Config::default()
            },
        ),
    ]
}

const S32: &[u32] = &[
    0x7fc0_0000, // QNaN (Arm's default NaN)
    0xffc0_0000, // x86's real indefinite
    0x7fe1_2345, // QNaN with a payload
    0xff91_0001, // SNaN, negative
    0x7f80_0000, // inf
    0xff80_0000, // -inf
    0,
    0x8000_0000,
    0x0000_0001, // denormal
    0x3f80_0000,
    0xbf80_0000,
    0x4040_0000,
];
const S64: &[u64] = &[
    0x7ff8_0000_0000_0000,
    0xfff8_0000_0000_0000,
    0x7ffc_0000_1234_0000,
    0xfff4_0000_0000_0001,
    0x7ff0_0000_0000_0000,
    0xfff0_0000_0000_0000,
    0,
    1,
    0x3ff0_0000_0000_0000,
    0xbff0_0000_0000_0000,
    0x4008_0000_0000_0000,
];

/// A value for an 8-byte slot: special singles or doubles `1 / rate` of the time, else
/// ordinary values (so most runs take their fast path and some a NaN in the middle).
fn value(rng: &mut Rng, rate: u64) -> u64 {
    let ordinary = |rng: &mut Rng| match rng.below(2) {
        0 => (0x3f80_0000 + rng.below(0x0100_0000)) | (0x3f80_0000 + rng.below(0x0100_0000)) << 32,
        _ => 0x3ff0_0000_0000_0000 + rng.below(1 << 52),
    };
    if rng.below(rate) != 0 {
        return ordinary(rng);
    }
    match rng.below(3) {
        0 => *rng.pick(S64),
        1 => *rng.pick(S32) as u64 | (*rng.pick(S32) as u64) << 32,
        _ => (*rng.pick(S32) as u64) | (0x3f80_0000 + rng.below(0x0100_0000)) << 32,
    }
}

fn start(rng: &mut Rng, rate: u64, data: &mut Vec<u8>) -> CpuState {
    data.clear();
    while data.len() < 4096 {
        let v = value(rng, rate);
        data.extend_from_slice(&v.to_le_bytes());
    }
    let snap = testkit::random_snap(rng, data.len() as u64);
    let mut c = snap.to_cpu(0);
    for k in 0..16 {
        c.xmm[k] = [value(rng, rate), value(rng, rate)];
        c.ymmh[k] = [value(rng, rate), value(rng, rate)];
    }
    c.gpr[reg::RSI] = testkit::window().data;
    c.gpr[reg::RDI] = testkit::window().data + 2048;
    c
}

fn code_of(body: &str) -> testkit::Object {
    testkit::assemble(&format!(
        ".globl _t\n_t:\n{}\n.globl _end\n_end:\n",
        body.replace("; ", "\n")
    ))
    .unwrap_or_else(|e| panic!("{body}: {e}"))
}

fn run(
    code: &[u8],
    stop: usize,
    data: &[u8],
    c: &mut CpuState,
    mode: Mode,
    cfg: Config,
) -> (Exit, Vec<u8>) {
    let w = testkit::window();
    // SAFETY: the window is ours while we hold testkit::lock (the callers do).
    unsafe {
        std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
        std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        std::ptr::copy_nonoverlapping(data.as_ptr(), w.data as *mut u8, data.len());
    }
    let mut emu = Emulator::with_config(mode, cfg);
    emu.add_exit(w.code + stop as u64);
    c.rip = w.code;
    // SAFETY: the code touches the window's data region only (or the page a test maps).
    let exit = unsafe { emu.run(c) };
    let mut out = vec![0u8; data.len()];
    // SAFETY: as above.
    unsafe { std::ptr::copy_nonoverlapping(w.data as *const u8, out.as_mut_ptr(), data.len()) };
    (exit, out)
}

fn state_diff(a: &CpuState, b: &CpuState, de: bool) -> String {
    let mut d = String::new();
    for k in 0..16 {
        if a.gpr[k] != b.gpr[k] {
            d += &format!("r{k} {:#x} vs {:#x}\n", a.gpr[k], b.gpr[k]);
        }
        if a.xmm[k] != b.xmm[k] {
            d += &format!("xmm{k} {:x?} vs {:x?}\n", a.xmm[k], b.xmm[k]);
        }
        if a.ymmh[k] != b.ymmh[k] {
            d += &format!("ymmh{k} {:x?} vs {:x?}\n", a.ymmh[k], b.ymmh[k]);
        }
    }
    if (a.rflags() ^ b.rflags()) & fl::ARITH != 0 {
        d += &format!("rflags {:#x} vs {:#x}\n", a.rflags(), b.rflags());
    }
    // (MXCSR.DE: generated code raises it with exact_de only)
    let m = if de { !0 } else { !2 };
    if (a.mxcsr ^ b.mxcsr) & m != 0 {
        d += &format!("mxcsr {:#x} vs {:#x}\n", a.mxcsr, b.mxcsr);
    }
    if a.rip != b.rip {
        d += &format!("rip {:#x} vs {:#x}\n", a.rip, b.rip);
    }
    d
}

/// Runs of float operations of every kind the planner takes, and what ends them.
const BODIES: &[&str] = &[
    // SSE packed singles: loads, MIN/MAX, a compare mask, SQRT, then a store
    "movaps (%rsi),%xmm2; subps %xmm8,%xmm2; mulps %xmm6,%xmm2; movaps 16(%rsi),%xmm3; \
     subps %xmm7,%xmm3; mulps %xmm11,%xmm3; minps %xmm3,%xmm4; maxps %xmm2,%xmm4; \
     addps %xmm4,%xmm1; divps %xmm5,%xmm1; sqrtps %xmm1,%xmm9; cmpltps %xmm9,%xmm10; \
     movaps %xmm10,(%rdi); addps %xmm10,%xmm1",
    // scalar singles with general-register loads, merges and a store
    "mov (%rsi),%rdx; lea 8(%rsi),%rcx; mulss 4(%rsi),%xmm0; addss %xmm1,%xmm0; \
     movss 12(%rsi),%xmm3; divss %xmm3,%xmm0; sqrtss %xmm0,%xmm5; subss %xmm5,%xmm1; \
     mov %rdx,%rax; movss %xmm1,%xmm6; addss %xmm6,%xmm6; maxss 16(%rcx),%xmm6; \
     cmpless %xmm6,%xmm0; movss %xmm6,8(%rdi)",
    // doubles: scalar and packed in one run, memory operands
    "addsd %xmm1,%xmm0; mulsd 8(%rsi),%xmm0; subpd %xmm2,%xmm3; divpd 16(%rsi),%xmm3; \
     sqrtsd %xmm3,%xmm4; maxsd %xmm4,%xmm0; cmpltsd %xmm0,%xmm4; addpd %xmm0,%xmm3; \
     movapd %xmm3,%xmm12; mulpd %xmm12,%xmm12; movsd %xmm12,(%rdi)",
    // accumulators read before their write (saved), loads by index: clamped polynomial and
    // weighted sum over two rows with an integer load in the middle and a compare mask
    "mov $64,%rcx; vmovaps (%rsi,%rcx),%ymm2; vmulps %ymm8,%ymm0,%ymm0; \
     vmulps %ymm9,%ymm2,%ymm4; vaddps %ymm4,%ymm0,%ymm0; vmulps %ymm2,%ymm2,%ymm4; \
     vmulps %ymm10,%ymm4,%ymm4; vaddps %ymm4,%ymm0,%ymm0; mov 128(%rsi,%rcx),%rdx; \
     vmovaps 32(%rsi,%rcx),%ymm3; vmaxps %ymm3,%ymm1,%ymm1; vmulps %ymm11,%ymm3,%ymm6; \
     vaddps %ymm6,%ymm1,%ymm1; vminps %ymm12,%ymm0,%ymm0; vaddps %ymm1,%ymm0,%ymm0; \
     vcmpleps %ymm1,%ymm0,%ymm5; vmovmskps %ymm5,%eax",
    // VEX.128 and VEX.256 mixed, scalar VEX, SQRT, a register move, then doubles
    "vaddps %xmm1,%xmm2,%xmm3; vmulps %ymm3,%ymm4,%ymm5; vaddss %xmm5,%xmm6,%xmm6; \
     vsqrtps %ymm6,%ymm7; vmovaps %xmm7,%xmm8; vdivps %ymm8,%ymm7,%ymm9; \
     vminps %ymm9,%ymm3,%ymm3; vmovaps %ymm3,%ymm10; vsubpd %ymm1,%ymm2,%ymm2; \
     vaddpd %ymm2,%ymm2,%ymm2; vmulsd %xmm2,%xmm10,%xmm11",
    // upper halves known to be zero (after VZEROUPPER) written and read again in a run
    "vzeroupper; vaddps %xmm1,%xmm2,%xmm3; vmulps %ymm3,%ymm4,%ymm3; vaddps %xmm3,%xmm3,%xmm3; \
     vmulps %ymm3,%ymm3,%ymm4; vaddps %ymm4,%ymm3,%ymm5",
    // the same register read and written by every operation (each saved once)
    "vmulps %ymm0,%ymm0,%ymm0; vaddps %ymm0,%ymm1,%ymm0; vsubps %ymm2,%ymm0,%ymm0; \
     vdivps %ymm0,%ymm3,%ymm0; mulps %xmm0,%xmm0; addps %xmm1,%xmm0",
    // a loop: the block branches to its own start
    "mov $3,%r9d; 1: vmulps %ymm1,%ymm2,%ymm2; vaddps %ymm2,%ymm3,%ymm3; mulss %xmm3,%xmm4; \
     addss %xmm4,%xmm5; dec %r9d; jnz 1b; vmovaps %ymm3,%ymm6",
];

#[test]
fn runs_match_the_interpreter() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let runs0 = DEFER_RUNS.load(Ordering::Relaxed);
    let mut failures = Vec::new();
    for (b, body) in BODIES.iter().enumerate() {
        let obj = code_of(body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for seed in 0..40u64 {
            let mut rng = Rng(0x0064_6566_6572 ^ (b as u64 * 7919 + seed));
            let mut data = Vec::new();
            // NaNs and other specials everywhere, now and then, or never
            let rate = [2, 12, 60, 1 << 40][seed as usize % 4];
            let c0 = start(&mut rng, rate, &mut data);
            let mut first: Option<(CpuState, Vec<u8>)> = None;
            for (name, mode, cfg) in modes() {
                let mut c = c0.clone();
                let (exit, mem) = run(code, code.len(), &data, &mut c, mode, cfg);
                assert!(
                    matches!(exit, Exit::Boundary(_)),
                    "{body} [{name}]: {exit:?}"
                );
                match &first {
                    None => first = Some((c, mem)),
                    Some((w, wm)) => {
                        let mut d = state_diff(w, &c, cfg.exact_de);
                        if *wm != mem {
                            d += "memory differs\n";
                        }
                        if !d.is_empty() {
                            failures.push(format!("body {b} seed {seed} [{name}]:\n{d}"));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        DEFER_RUNS.load(Ordering::Relaxed) > runs0,
        "no deferred run translated"
    );
    assert_eq!(DEFER_RETRIES.load(Ordering::Relaxed), 0);
}

/// One run with an invalid operation at each of its first four operations in turn (lane 0 of
/// the low or the upper half): Arm's default NaN against x86's negative one, then carried
/// through the rest of the run (both sources NaN, MAX's selection).
#[test]
fn a_nan_at_every_position() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let body = "vmulps %ymm1,%ymm2,%ymm3; vsubps %ymm4,%ymm5,%ymm6; vaddps %ymm7,%ymm8,%ymm9; \
                vdivps %ymm10,%ymm11,%ymm12; vmulps %ymm3,%ymm6,%ymm13; vaddps %ymm9,%ymm12,%ymm14; \
                vmaxps %ymm13,%ymm14,%ymm15; vsubps %ymm15,%ymm13,%ymm0";
    let obj = code_of(body);
    let code = &obj.text[obj.sym("t")..obj.sym("end")];
    let (inf, ninf) = (0x7f80_0000u64, 0xff80_0000u64);
    // (first source, its lane, second source, its lane): 0 * inf, inf - inf, inf + -inf, 0 / 0
    let ops: &[(usize, u64, usize, u64)] = &[
        (2, 0, 1, inf),
        (5, inf, 4, inf),
        (8, inf, 7, ninf),
        (11, 0, 10, 0),
    ];
    let mut failures = Vec::new();
    for (p, &(a, va, b, vb)) in ops.iter().enumerate() {
        for lane_hi in [false, true] {
            let mut rng = Rng(0x0070_6f73 + p as u64);
            let mut data = Vec::new();
            let mut c0 = start(&mut rng, 1 << 40, &mut data);
            if lane_hi {
                c0.ymmh[a][1] = c0.ymmh[a][1] & !0xffff_ffff | va;
                c0.ymmh[b][1] = c0.ymmh[b][1] & !0xffff_ffff | vb;
            } else {
                c0.xmm[a][0] = c0.xmm[a][0] & !0xffff_ffff | va;
                c0.xmm[b][0] = c0.xmm[b][0] & !0xffff_ffff | vb;
            }
            let mut want = c0.clone();
            run(
                code,
                code.len(),
                &data,
                &mut want,
                Mode::Interp,
                Config::default(),
            );
            for (name, mode, cfg) in modes().into_iter().skip(1) {
                let mut c = c0.clone();
                run(code, code.len(), &data, &mut c, mode, cfg);
                let d = state_diff(&want, &c, cfg.exact_de);
                if !d.is_empty() {
                    failures.push(format!("position {p} hi {lane_hi} [{name}]:\n{d}"));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A mapping of our own that is never accessible.
fn bad_page() -> u64 {
    static P: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        // SAFETY: a fresh anonymous mapping, never accessible.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                0x4000,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        assert_ne!(p, libc::MAP_FAILED);
        p as u64
    })
}

/// A guest fault in a run after an operation made a NaN: the state at the fault (RIP at the
/// faulting instruction) is the interpreter's, x86's NaN bits included.
#[test]
fn faults_after_a_nan_see_x86_nans() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    // xmm1/ymm1 = inf, xmm2/ymm2 = 0 in every lane: the first VMULPS makes NaNs (0 * inf); in
    // the second prefix the first checked operation is clean and the NaN comes from the second,
    // the one Config::nan_acc2 folds into its second accumulator alone (v30, read from the
    // signal context by a host fault)
    let prefixes = [
        "vmulps %ymm1,%ymm2,%ymm3; vaddps %ymm3,%ymm4,%ymm5; mulps %xmm1,%xmm2; \
         vmovaps %ymm5,%ymm6",
        "vaddps %ymm2,%ymm2,%ymm3; vmulps %ymm1,%ymm2,%ymm5; vmovaps %ymm5,%ymm6",
    ];
    // (RBX = the inaccessible page; RSI + 1 is not 32-byte aligned)
    let faulting = [
        ("load", "vmovups (%rbx),%ymm9", Fault::PageFault),
        (
            "aligned load #GP",
            "vmovaps 1(%rsi),%ymm9",
            Fault::GeneralProtection,
        ),
        ("operand", "vsubps 0x40(%rbx),%ymm5,%ymm9", Fault::PageFault),
        ("legacy operand", "addps 0x40(%rbx),%xmm5", Fault::PageFault),
        (
            "general register load",
            "mov 8(%rbx),%rdx",
            Fault::PageFault,
        ),
        (
            "legacy aligned #GP",
            "movaps 1(%rsi),%xmm9",
            Fault::GeneralProtection,
        ),
    ];
    let rb0 = fault::NAN_ROLLBACKS.load(Ordering::Relaxed);
    for (prefix, (what, f, kind)) in prefixes
        .iter()
        .flat_map(|p| faulting.iter().map(move |x| (p, *x)))
    {
        let obj = code_of(&format!(
            "{prefix}; .globl _f; _f: {f}; vaddps %ymm5,%ymm5,%ymm5; vmulps %ymm5,%ymm3,%ymm7"
        ));
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        let at = obj.sym("f") - obj.sym("t");
        for seed in 0..4u64 {
            let mut rng = Rng(0x0066_6175_6c74 + seed);
            let mut data = Vec::new();
            let mut c0 = start(&mut rng, 1 << 40, &mut data);
            c0.gpr[reg::RBX] = bad_page();
            let inf = 0x7f80_0000_7f80_0000u64;
            c0.xmm[1] = [inf, inf];
            c0.ymmh[1] = [inf, inf];
            c0.xmm[2] = [0, 0];
            c0.ymmh[2] = [0, 0];
            let mut want = c0.clone();
            let (exit, _) = run(code, at, &data, &mut want, Mode::Interp, Config::default());
            assert!(matches!(exit, Exit::Boundary(_)));
            for (name, mode, cfg) in modes().into_iter().skip(1) {
                let mut jit = c0.clone();
                let (exit, _) = run(code, code.len(), &data, &mut jit, mode, cfg);
                assert_eq!(exit, Exit::Fault(kind), "{what} [{name}] {prefix}");
                let d = state_diff(&want, &jit, cfg.exact_de);
                assert!(d.is_empty(), "{what} seed {seed} [{name}] {prefix}:\n{d}");
            }
        }
    }
    assert!(
        fault::NAN_ROLLBACKS.load(Ordering::Relaxed) > rb0,
        "no host fault went through a rollback"
    );
}

/// Under Config::nan_acc2 no deferred run's code holds a binary FMAX or FMIN (on a thread in
/// the x86-64 compatibility mode they return the second operand for a NaN and raise IOC for a
/// quiet one: nanprobe), nor, under Config::afp (FPCR.AH = 1, where FMAXV and FMAXP
/// give the second operand too), an across-lane FMAXV/FMAXP; both accumulators are folded at
/// every check, the run's end and each fault exit's (FCMEQ v18, v31, v31, then BSL v18, v30,
/// v31, then the NaN-lane reduction of v18): as many such checks as the same block has checks
/// of v31 alone without Config::nan_acc2, and none of v31 alone. Translated only: crate tests
/// cannot enter the compatibility mode and the M2 has no FEAT_AFP.
#[test]
fn two_accumulators_never_fmax() {
    let fmax_fmin = |w: u32| w & 0xbf20_fc00 == 0x0e20_f400 || w & 0xff20_ec00 == 0x1e20_4800;
    let fmax_reduce = |w: u32| {
        w & 0xbf7f_fc00 == 0x2e30_f800
            || w & 0xff3f_fc00 == 0x7e30_f800
            || w & 0xbf20_fc00 == 0x2e20_f400
    };
    // (FCMEQ v18, v31, v31 for singles or doubles; BSL v18.16b, v30.16b, v31.16b)
    let fold = |w: u32| w & !0x0040_0000 == 0x4e20_e400 | 31 << 16 | 31 << 5 | 18;
    let bsl = 0x6e60_1c00 | 31 << 16 | 30 << 5 | 18;
    // (the NaN-lane reduction of v`r` into s18/d18 at word k: FMAXV s18 / FMAXP d18, or under
    // afp FCMEQ v18, vr, vr + UMINV s18, v18.4s)
    let uminv = 0x6eb1_a800 | 18 << 5 | 18;
    let _g = testkit::lock();
    let w = testkit::window();
    let reduces = |w: &[u32], k: usize, r: u32, afp: bool| {
        if afp {
            w[k] & !0x0040_0000 == 0x4e20_e400 | r << 16 | r << 5 | 18
                && w.get(k + 1) == Some(&uminv)
        } else {
            w[k] == 0x6e30_f800 | r << 5 | 18 || w[k] == 0x7e70_f800 | r << 5 | 18
        }
    };
    let translate = |code: &[u8], cfg: Config| {
        // SAFETY: the window's code region, under the lock.
        unsafe {
            std::ptr::write_bytes(w.code as *mut u8, 0xcc, testkit::CODE_LIMIT);
            std::ptr::copy_nonoverlapping(code.as_ptr(), w.code as *mut u8, code.len());
        }
        let mut j = jit::Jit::new(cfg);
        jit::test_translate_words(&mut j, w.code).expect("translates")
    };
    let mut bodies: Vec<&str> = BODIES.to_vec();
    bodies.extend(CHECKED);
    // (a run with fault exits after its first checked operation: their checks too)
    bodies.push(
        "vmulps %ymm1,%ymm2,%ymm3; vaddps %ymm3,%ymm4,%ymm5; vmovups (%rbx),%ymm9; \
         vsubps 0x40(%rbx),%ymm5,%ymm9; vaddps %ymm5,%ymm5,%ymm5; vmulps %ymm5,%ymm3,%ymm7",
    );
    let mut folds = 0;
    let mut most = 0;
    for body in bodies {
        let obj = code_of(body);
        let code = &obj.text[obj.sym("t")..obj.sym("end")];
        for (name, mode, cfg) in modes() {
            if mode != Mode::Jit || !cfg.nan_acc2 {
                continue;
            }
            for afp in [false, true] {
                let words = translate(code, Config { afp, ..cfg });
                let one = translate(
                    code,
                    Config {
                        afp,
                        nan_acc2: false,
                        ..cfg
                    },
                );
                let sites = (0..one.len())
                    .filter(|&k| reduces(&one, k, 31, afp))
                    .count();
                let alone = (0..words.len())
                    .filter(|&k| reduces(&words, k, 31, afp))
                    .count();
                let pairs: Vec<usize> = (0..words.len().saturating_sub(1))
                    .filter(|&k| fold(words[k]) && words[k + 1] == bsl)
                    .collect();
                let checks = pairs
                    .iter()
                    .filter(|&&k| k + 2 < words.len() && reduces(&words, k + 2, 18, afp))
                    .count();
                assert!(
                    alone == 0 && checks == sites && pairs.len() == sites,
                    "[{name}] afp {afp} {body}: {sites} checks without nan_acc2, {} folds, \
                     {checks} folded checks, {alone} of v31 alone",
                    pairs.len()
                );
                folds += checks;
                most = most.max(checks);
                let bad: Vec<String> = words
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| fmax_fmin(**w) || afp && fmax_reduce(**w))
                    .map(|(k, w)| format!("word {k}: {w:#010x}"))
                    .collect();
                assert!(bad.is_empty(), "[{name}] afp {afp} {body}: {bad:?}");
            }
        }
    }
    assert!(folds > 0, "no check folded both accumulators");
    assert!(
        most > 1,
        "no block with a fault exit's check beside its run end's"
    );
}

/// Bodies of four independent checked operations (each its own result register, so a NaN
/// lands in one accumulator alone: the 1st and 3rd go to ACC, the 2nd and 4th to ACC2 under
/// Config::nan_acc2): 256-bit singles and doubles (8 and 4 lanes, the upper ones through the
/// second operand of the fold) and 128-bit singles (the first operation's plain copy).
const CHECKED: &[&str] = &[
    "vmulps %ymm1,%ymm2,%ymm3; vmulps %ymm4,%ymm5,%ymm6; vmulps %ymm7,%ymm8,%ymm9; \
     vmulps %ymm10,%ymm11,%ymm12",
    "vmulpd %ymm1,%ymm2,%ymm3; vmulpd %ymm4,%ymm5,%ymm6; vmulpd %ymm7,%ymm8,%ymm9; \
     vmulpd %ymm10,%ymm11,%ymm12",
    "movaps %xmm1,%xmm3; mulps %xmm2,%xmm3; movaps %xmm4,%xmm6; mulps %xmm5,%xmm6; \
     movaps %xmm7,%xmm9; mulps %xmm8,%xmm9; movaps %xmm10,%xmm12; mulps %xmm11,%xmm12",
];

/// One invalid operation (0 * inf) in one lane of one of a run's four independent checked
/// operations, every operation and every lane in turn, so each accumulator (the first and,
/// under Config::nan_acc2, the second) holds the run's only NaN in each of its lanes: x86's
/// NaN bits at the run's end (the check folds both) and at a guest fault after the run's
/// operations (the fault handler reads both registers), in every mode against the
/// interpreter. Config::afp modes join where the host has FEAT_AFP.
#[test]
fn a_nan_in_each_accumulator_and_lane() {
    fault::install_guest_faults();
    let _g = testkit::lock();
    let mut ms = modes();
    if jit::has_afp() {
        ms.extend(
            modes()
                .into_iter()
                .filter(|(_, m, _)| *m == Mode::Jit)
                .map(|(n, m, c)| (n, m, Config { afp: true, ..c })),
        );
    }
    let rb0 = fault::NAN_ROLLBACKS.load(Ordering::Relaxed);
    let mut failures = Vec::new();
    for (b, body) in CHECKED.iter().enumerate() {
        let (dbl, lanes) = match b {
            0 => (false, 8),
            1 => (true, 4),
            _ => (false, 4),
        };
        let (inf, one) = if dbl {
            (0x7ff0_0000_0000_0000u64, 0x3ff0_0000_0000_0000u64)
        } else {
            (0x7f80_0000_7f80_0000, 0x3f80_0000_3f80_0000)
        };
        for fault_after in [false, true] {
            let src = if fault_after {
                format!("{body}; .globl _f; _f: vmovups (%rbx),%ymm13; vaddps %ymm3,%ymm6,%ymm14")
            } else {
                format!("{body}; .globl _f; _f: nop")
            };
            let obj = code_of(&src);
            let code = &obj.text[obj.sym("t")..obj.sym("end")];
            let at = obj.sym("f") - obj.sym("t");
            for op in 0..4usize {
                for lane in 0..lanes {
                    let mut rng = Rng(0x0061_6363 + (b * 64 + op * 8 + lane) as u64);
                    let mut data = Vec::new();
                    let mut c0 = start(&mut rng, 1 << 40, &mut data);
                    c0.gpr[reg::RBX] = bad_page();
                    for k in 1..13 {
                        c0.xmm[k] = [one, one];
                        c0.ymmh[k] = [one, one];
                    }
                    // (operation op reads registers 3 * op + 1 and 3 * op + 2)
                    let (x, y) = (3 * op + 1, 3 * op + 2);
                    let (half, word) = (
                        lane * if dbl { 8 } else { 4 } / 16,
                        lane % (if dbl { 2 } else { 4 }),
                    );
                    let (q, sh) = if dbl {
                        (word, 0)
                    } else {
                        (word / 2, word % 2 * 32)
                    };
                    let mask = if dbl { !0u64 } else { 0xffff_ffffu64 << sh };
                    let rx = slot(&mut c0, x, half, q);
                    *rx = *rx & !mask | inf & mask;
                    *slot(&mut c0, y, half, q) &= !mask;
                    let mut want = c0.clone();
                    let stop = if fault_after { at } else { code.len() };
                    run(
                        code,
                        stop,
                        &data,
                        &mut want,
                        Mode::Interp,
                        Config::default(),
                    );
                    for (name, mode, cfg) in ms.iter().skip(1) {
                        let mut c = c0.clone();
                        let (exit, _) = run(code, code.len(), &data, &mut c, *mode, *cfg);
                        let ok = if fault_after {
                            exit == Exit::Fault(Fault::PageFault)
                        } else {
                            matches!(exit, Exit::Boundary(_))
                        };
                        let d = state_diff(&want, &c, cfg.exact_de);
                        if !ok || !d.is_empty() {
                            failures.push(format!(
                                "body {b} op {op} lane {lane} fault {fault_after} [{name} afp {}]: {exit:?}\n{d}",
                                cfg.afp
                            ));
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert!(
        fault::NAN_ROLLBACKS.load(Ordering::Relaxed) > rb0,
        "no host fault went through a rollback"
    );
}

/// The 64-bit word `q` of XMM`k` (`half` 0) or of YMM`k`'s upper half.
fn slot(c: &mut CpuState, k: usize, half: usize, q: usize) -> &mut u64 {
    if half == 0 {
        &mut c.xmm[k][q]
    } else {
        &mut c.ymmh[k][q]
    }
}
