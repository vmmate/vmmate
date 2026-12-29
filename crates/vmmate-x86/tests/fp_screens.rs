//! NaN screens that hold on a thread in the x86-64 compatibility mode (nanprobe):
//! there FMAX and FMIN return the second operand when either is a NaN and raise IOC for a
//! quiet one, so a screen built on them misses a NaN in the first operand (x87: FSW.ZE for
//! NaN / 0 and the special-operand path skipped; SSE and AVX runs: MXCSR.IE from the
//! accumulator). Crate tests cannot enter the mode, so:
//! - no translated block (x87 per-op code and double runs, SSE and AVX runs with deferred
//!   NaN checks), also under Config::afp (FPCR.AH = 1, where FMAX returns the second operand
//!   for a NaN as well), holds a binary FMAX or FMIN: the screens use FABS + CMHI + BIT, FCMEQ +
//!   BIT/BSL, FMAXP/FMAXV and FCMP, which nanprobe shows give the same answers in the mode;
//!   under Config::afp, where FMAXV and FMAXP give the second operand too, none of those either
//!   (the reduction is FCMEQ + UMINV);
//! - the same bodies, a NaN in the first operand and finite values after it, agree with the
//!   interpreter on a plain thread (results, status word, MXCSR), ZE and IE clear where x86
//!   leaves them clear: the new screens still find every NaN, in tier 1 and tier 2.
//!
//! x64 everywhere; i386 runs where the window below 4 GiB can be mapped, on macOS in the
//! signed runner.

use vmmate_x86::Mode;
use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};

/// Data (B the base register): doubles at 0x40, four 16-byte vectors at 0x80, four 32-byte
/// ones at 0x100, the control word at 0x3f0, MXCSR at 0x3f4; outputs from 0x200.
const X87: &str = "fninit; fldcw 0x3f0(B); ldmxcsr 0x3f4(B); \
    fldl 0x40(B); fldl 0x48(B); fdivrp; fstpl 0x200(B); fnstsw 0x208(B); fnclex; \
    fldl 0x48(B); fldl 0x40(B); fdivrp; fstpl 0x210(B); fnstsw 0x218(B); fnclex; \
    fldl 0x40(B); fldl 0x48(B); fdivp; fstpl 0x220(B); fnstsw 0x228(B); fnclex; \
    fldl 0x40(B); fdivl 0x48(B); fstpl 0x230(B); fnstsw 0x238(B); fnclex; \
    fldl 0x40(B); fmull 0x48(B); fstpl 0x240(B); fnstsw 0x248(B); fnclex; \
    fldl 0x40(B); faddl 0x48(B); fstpl 0x250(B); fnstsw 0x258(B); fnclex; \
    fldl 0x48(B); fsubrl 0x40(B); fstpl 0x260(B); fnstsw 0x268(B); fnclex; \
    stmxcsr 0x26c(B)";

/// x87 runs (Config::x87_f64: the registers read first are screened together).
const X87_RUN: &str = "fninit; fldcw 0x3f0(B); ldmxcsr 0x3f4(B); \
    fldl 0x40(B); fldl 0x48(B); fldl 0x50(B); fmul %st(1), %st; faddp; fdivp; \
    fmull 0x58(B); fstpl 0x270(B); fnstsw 0x278(B); fnclex; \
    fldl 0x48(B); fldl 0x40(B); fmul %st(1), %st; fdivl 0x50(B); faddp; fstpl 0x280(B); \
    fnstsw 0x288(B); stmxcsr 0x28c(B)";

/// An x87 run whose registers come from the block before it (the x87f64 guard screens them):
/// ST0 + ST1 of two NaNs is the one with the larger significand on x87, the first on Arm.
const X87_SPLIT: &str = "fninit; fldcw 0x3f0(B); ldmxcsr 0x3f4(B); fldl 0x50(B); fldl 0x48(B); \
    fldl 0x40(B); test %eax, %eax; jz 1f; 1: fadd %st(1), %st; fadd %st(2), %st; fmul %st(1), %st; \
    fstpl 0x290(B); fnstsw 0x298(B); fstp %st(0); fstp %st(0); stmxcsr 0x29c(B)";

const SSE_PS: &str = "ldmxcsr 0x3f4(B); movups 0x80(B), %xmm0; movups 0x90(B), %xmm1; \
    movups 0xa0(B), %xmm2; movups 0xb0(B), %xmm3; addps %xmm1, %xmm0; mulps %xmm3, %xmm2; \
    addps %xmm3, %xmm2; subps %xmm1, %xmm2; mulps %xmm0, %xmm1; movups %xmm0, 0x290(B); \
    movups %xmm2, 0x2a0(B); movups %xmm1, 0x2b0(B); stmxcsr 0x2c0(B)";

const SSE_PD: &str = "ldmxcsr 0x3f4(B); movups 0x80(B), %xmm0; movups 0x90(B), %xmm1; \
    movups 0xa0(B), %xmm2; movups 0xb0(B), %xmm3; addpd %xmm1, %xmm0; mulpd %xmm3, %xmm2; \
    addpd %xmm3, %xmm2; addsd %xmm1, %xmm1; mulsd %xmm3, %xmm2; movups %xmm0, 0x290(B); \
    movups %xmm2, 0x2a0(B); movups %xmm1, 0x2b0(B); stmxcsr 0x2c0(B)";

/// 256-bit: a NaN in either half (any_nan2 and the deferred accumulator's upper half).
const AVX_PS: &str = "ldmxcsr 0x3f4(B); vmovups 0x100(B), %ymm0; vmovups 0x120(B), %ymm1; \
    vmovups 0x140(B), %ymm2; vaddps %ymm1, %ymm0, %ymm0; vmulps %ymm2, %ymm2, %ymm3; \
    vaddps %ymm2, %ymm3, %ymm3; vaddsubps %ymm1, %ymm0, %ymm4; vmovups %ymm0, 0x2d0(B); \
    vmovups %ymm3, 0x2f0(B); vmovups %ymm4, 0x310(B); stmxcsr 0x330(B); vzeroupper";

/// Tier 2's SSE runs (one screen per run, tier2/lower.rs close_run): the inner loop, entered
/// again by the outer one, tiers up (as tests/tier2_count.rs).
const T2_PS: &str = "ldmxcsr 0x3f4(B); mov $16, %edx; 2: mov $64, %ecx; 1: movups 0x80(B), %xmm0; \
    movups 0x90(B), %xmm1; movups 0xa0(B), %xmm2; movups 0xb0(B), %xmm3; movups 0x80(B), %xmm4; \
    addps %xmm1, %xmm0; mulps %xmm3, %xmm2; addps %xmm3, %xmm2; subps %xmm1, %xmm2; \
    mulps %xmm3, %xmm4; movups %xmm0, 0x290(B); movups %xmm2, 0x2a0(B); movups %xmm4, 0x2b0(B); \
    dec %ecx; jnz 1b; dec %edx; jnz 2b; stmxcsr 0x2c0(B)";

const QA64: u64 = 0x7ff8_0000_0000_0001;
const NQ64: u64 = 0xfff8_0000_0000_0005;
const QA32: u32 = 0x7fc0_0001;
const NQ32: u32 = 0xffc0_0005;

/// A binary FMAX or FMIN, vector (3-same) or scalar: the instructions whose NaN results the
/// compatibility mode changes (FMAXP/FMAXV and FMAXNM/FMINNM are not matched).
fn fmax_fmin(w: u32) -> bool {
    w & 0xbf20_fc00 == 0x0e20_f400 || w & 0xff20_ec00 == 0x1e20_4800
}

/// FMAXV/FMINV, FMAXP/FMINP (scalar and vector): under FPCR.AH = 1 they too give the second
/// operand for a NaN.
fn fmax_reduce(w: u32) -> bool {
    w & 0xbf7f_fc00 == 0x2e30_f800
        || w & 0xff3f_fc00 == 0x7e30_f800
        || w & 0xbf20_fc00 == 0x2e20_f400
}

fn asm(body: &str, bits32: bool) -> Vec<u8> {
    let b = if bits32 { "%ebx" } else { "%rbx" };
    let src = format!(
        "{}_p:\n{}\n_e:\n",
        if bits32 { ".code32\n" } else { "" },
        body.replace("(B)", &format!("({b})")).replace("; ", "\n")
    );
    testkit::assemble(&src)
        .expect("assemble")
        .func("p")
        .to_vec()
}

fn configs(bits32: bool) -> Vec<(&'static str, Config)> {
    let base = Config {
        bits32,
        ..Config::default()
    };
    let x87 = Config {
        x87_carry: true,
        x87_pe_sticky: true,
        x87_vcache: true,
        x87_screen_run: true,
        ..base
    };
    vec![
        ("default", base),
        (
            "no-defer",
            Config {
                nan_defer: false,
                ..base
            },
        ),
        ("x87-levers", x87),
        // the double runs and their guard (x87f64.rs), never part of "every"
        (
            "x87-f64",
            Config {
                x87_f64: true,
                ..x87
            },
        ),
        (
            "x87-range",
            Config {
                x87_f64: true,
                x87_range: true,
                x87_static: true,
                ..x87
            },
        ),
        ("every", x87.with_levers("every").expect("every")),
        (
            "tier2",
            Config {
                tier2: 8,
                tier2_i386: bits32,
                ..base
            },
        ),
    ]
}

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

fn data(d: [u64; 4], v: [[u8; 16]; 4], y: [[u8; 32]; 3]) -> Vec<u8> {
    let mut b = vec![0u8; 0x400];
    for (k, x) in d.iter().enumerate() {
        b[0x40 + 8 * k..0x48 + 8 * k].copy_from_slice(&x.to_le_bytes());
    }
    for (k, x) in v.iter().enumerate() {
        b[0x80 + 16 * k..0x90 + 16 * k].copy_from_slice(x);
    }
    for (k, x) in y.iter().enumerate() {
        b[0x100 + 32 * k..0x120 + 32 * k].copy_from_slice(x);
    }
    b[0x3f0..0x3f2].copy_from_slice(&0x27fu16.to_le_bytes());
    b[0x3f4..0x3f8].copy_from_slice(&0x1f80u32.to_le_bytes());
    b
}

fn ps(l: [u32; 4]) -> [u8; 16] {
    let mut b = [0u8; 16];
    for (k, x) in l.iter().enumerate() {
        b[4 * k..4 * k + 4].copy_from_slice(&x.to_le_bytes());
    }
    b
}

fn pd(l: [u64; 2]) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&l[0].to_le_bytes());
    b[8..].copy_from_slice(&l[1].to_le_bytes());
    b
}

fn ps8(l: [u32; 8]) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[..16].copy_from_slice(&ps([l[0], l[1], l[2], l[3]]));
    b[16..].copy_from_slice(&ps([l[4], l[5], l[6], l[7]]));
    b
}

/// Every operand set: x87 doubles (a QNaN against zeros and finite values in both orders),
/// vectors with a QNaN in one lane of the first operand or the second, the rest finite.
fn cases() -> Vec<(String, Vec<u8>)> {
    let one = 1.0f64.to_bits();
    let vals = [
        QA64,
        NQ64,
        0,
        0x8000_0000_0000_0000,
        one,
        f64::INFINITY.to_bits(),
        (-1.5f64).to_bits(),
    ];
    let f = |x: f32| x.to_bits();
    let fin = [f(1.5), f(-2.0), f(0.25), f(3.0)];
    let mut out = Vec::new();
    for (i, &a) in vals.iter().enumerate() {
        for (j, &b) in vals.iter().enumerate() {
            let v = [ps(fin), ps(fin), ps(fin), ps(fin)];
            let y = [ps8([fin[0]; 8]), ps8([fin[1]; 8]), ps8([fin[2]; 8])];
            out.push((
                format!("x87 {i} {j}"),
                data([a, b, one, 3.0f64.to_bits()], v, y),
            ));
        }
    }
    for nan in [QA32, NQ32] {
        for lane in 0..8 {
            for which in 0..2 {
                let mut l = [fin[0]; 8];
                l[lane] = nan;
                let mut v = [ps(fin), ps(fin), ps(fin), ps(fin)];
                v[which] = ps([l[0], l[1], l[2], l[3]]);
                if lane >= 4 {
                    v[which] = ps(fin);
                }
                let mut y = [ps8([fin[0]; 8]), ps8([fin[1]; 8]), ps8([fin[2]; 8])];
                y[which] = ps8(l);
                let d = [one, one, one, one];
                out.push((format!("ps {nan:#x} lane {lane} op {which}"), data(d, v, y)));
            }
        }
    }
    let g = |x: f64| x.to_bits();
    for nan in [QA64, NQ64] {
        for lane in 0..2 {
            for which in 0..2 {
                let mut l = [g(1.5), g(-2.0)];
                l[lane] = nan;
                let mut v = [pd([g(1.5), g(-2.0)]); 4];
                v[which] = pd(l);
                let y = [ps8([fin[0]; 8]), ps8([fin[1]; 8]), ps8([fin[2]; 8])];
                out.push((
                    format!("pd {nan:#x} lane {lane} op {which}"),
                    data([one; 4], v, y),
                ));
            }
        }
    }
    // lanes where x86's NaN is not Arm's (only the fixup makes it right), at a run's first,
    // second and last operation: an accumulator that loses the NaN leaves Arm's (operands of
    // the SSE bodies' xmm0-xmm3 and the AVX one's ymm0-ymm2)
    let (inf32, ninf32) = (f(f32::INFINITY), f(f32::NEG_INFINITY));
    let (inf64, ninf64) = (g(f64::INFINITY), g(f64::NEG_INFINITY));
    let (sa32, qb32, sa64, qb64) = (
        0x7f80_0003,
        0x7fc0_0002,
        0x7ff0_0000_0000_0003,
        0x7ff8_0000_0000_0002,
    );
    type Pat = (&'static str, [Option<u32>; 4], [Option<u64>; 4]);
    let pats: [Pat; 6] = [
        (
            "inf-inf first",
            [Some(inf32), Some(ninf32), None, None],
            [Some(inf64), Some(ninf64), None, None],
        ),
        (
            "qnan,snan first",
            [Some(QA32), Some(sa32), None, None],
            [Some(QA64), Some(sa64), None, None],
        ),
        (
            "inf*0 second",
            [None, None, Some(inf32), Some(0)],
            [None, None, Some(inf64), Some(0)],
        ),
        (
            "0*inf last",
            [Some(inf32), Some(0), None, None],
            [Some(inf64), Some(0), None, None],
        ),
        (
            "two qnans",
            [Some(QA32), Some(qb32), None, None],
            [Some(QA64), Some(qb64), None, None],
        ),
        // (tier 2's third pending result, T2_PS's xmm4 = xmm0 * xmm3)
        (
            "inf*0 third",
            [Some(inf32), None, None, Some(0)],
            [Some(inf64), None, None, Some(0)],
        ),
    ];
    for (pat, ops32, ops64) in pats {
        for lane in 0..8 {
            let mut r32 = [[fin[0]; 8], [fin[1]; 8], [fin[2]; 8], [fin[3]; 8]];
            for (k, x) in ops32.iter().enumerate() {
                if let Some(b) = *x {
                    r32[k][lane] = b;
                }
            }
            let lo = |r: [u32; 8]| {
                if lane < 4 {
                    ps([r[0], r[1], r[2], r[3]])
                } else {
                    ps(fin)
                }
            };
            let v = [lo(r32[0]), lo(r32[1]), lo(r32[2]), lo(r32[3])];
            let y = [ps8(r32[0]), ps8(r32[1]), ps8(r32[2])];
            out.push((format!("fix ps {pat} lane {lane}"), data([one; 4], v, y)));
            if lane < 2 {
                let mut r64 = [[g(1.5), g(-2.0)]; 4];
                for (k, x) in ops64.iter().enumerate() {
                    if let Some(b) = *x {
                        r64[k][lane] = b;
                    }
                }
                let v = [pd(r64[0]), pd(r64[1]), pd(r64[2]), pd(r64[3])];
                let y = [ps8([fin[0]; 8]), ps8([fin[1]; 8]), ps8([fin[2]; 8])];
                out.push((format!("fix pd {pat} lane {lane}"), data([one; 4], v, y)));
            }
        }
    }
    // (each case under MXCSR's DAZ|FTZ and DAZ alone as well)
    let more: Vec<_> = out
        .iter()
        .flat_map(|(w, d)| {
            [0x9fc0u32, 0x1fc0].map(|mx| {
                let mut d = d.clone();
                d[0x3f4..0x3f8].copy_from_slice(&mx.to_le_bytes());
                (format!("{w} mxcsr {mx:#x}"), d)
            })
        })
        .collect();
    out.extend(more);
    out
}

fn run(bits32: bool, code: &[u8], data: &[u8], mode: Mode, cfg: Config) -> Vec<u8> {
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "fp_screens",
        code,
        data,
        snap: s,
        flag_mask: 0,
    };
    let r = if bits32 {
        testkit::run_emulated32(&case, mode, cfg)
    } else {
        testkit::run_emulated(&case, mode, cfg)
    };
    r.unwrap_or_else(|f| panic!("{mode:?}: {f:?}")).1
}

#[test]
fn screens_emit_no_fmax_or_fmin() {
    assert!(fmax_fmin(0x4e20_f400) && fmax_fmin(0x4ee0_f400) && fmax_fmin(0x0e20_f400));
    assert!(fmax_fmin(0x1e60_4800) && fmax_fmin(0x1e20_5800));
    // FMAXP, FMAXV, FMAXNM (scalar and vector), FCMEQ, FADD d, FDIV d: not matched
    for w in [
        0x6e20_f400,
        0x6e30_f800,
        0x7e70_f800,
        0x1e60_6800,
        0x4e20_c400,
        0x4e20_e400,
    ] {
        assert!(!fmax_fmin(w), "{w:#x}");
    }
    assert!(!fmax_fmin(0x1e60_2800) && !fmax_fmin(0x1e60_1800));
    // FMAXV, FMINV, FMAXP d and s, FMINP d, FMAXP 4s and 2d: matched; FMAXNMV, UMINV, FCMEQ,
    // FMAX, FADDP d: not
    for w in [
        0x6e30_f800,
        0x6eb0_f800,
        0x7e70_f800,
        0x7e30_f800,
        0x7ef0_f800,
        0x6e20_f400,
        0x6e60_f400,
    ] {
        assert!(fmax_reduce(w), "{w:#x}");
    }
    for w in [
        0x6e30_c800,
        0x6eb1_a800,
        0x4e20_e400,
        0x4e20_f400,
        0x7e70_d800,
    ] {
        assert!(!fmax_reduce(w), "{w:#x}");
    }
    let _g = testkit::lock();
    for &bits32 in testkit::guest_widths() {
        let w = window(bits32);
        for body in [X87, X87_RUN, X87_SPLIT, SSE_PS, SSE_PD, AVX_PS] {
            let code = asm(body, bits32);
            // (Config::afp: generated code under FPCR.AH = 1, where FMAX, FMAXV and FMAXP also
            // return the second operand for a NaN; translated only: the M2 has no FEAT_AFP)
            let afp = configs(bits32)
                .into_iter()
                .map(|(n, c)| (n, Config { afp: true, ..c }));
            for (name, cfg) in configs(bits32).into_iter().chain(afp) {
                // SAFETY: the window's code region, under the lock.
                unsafe {
                    let c = std::slice::from_raw_parts_mut(w.code as *mut u8, code.len() + 16);
                    c.fill(0xcc);
                    c[..code.len()].copy_from_slice(&code);
                }
                let ah = cfg.afp;
                let mut j = jit::Jit::new(cfg);
                let words = jit::test_translate_words(&mut j, w.code).expect("translates");
                let bad: Vec<String> = words
                    .iter()
                    .enumerate()
                    .filter(|(_, w)| fmax_fmin(**w) || ah && fmax_reduce(**w))
                    .map(|(k, w)| format!("word {k}: {w:#010x}"))
                    .collect();
                assert!(
                    bad.is_empty(),
                    "i386 {bits32} {name}: FMAX/FMIN in {body}: {bad:?}"
                );
            }
        }
    }
}

#[test]
fn nans_in_the_first_operand_match_the_interpreter() {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let cases = cases();
    let t2 = jit::tier2_stats().regions;
    let u16_at = |b: &[u8], at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
    let u32_at = |b: &[u8], at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap());
    let u64_at = |b: &[u8], at: usize| u64::from_le_bytes(b[at..at + 8].try_into().unwrap());
    let nan = |x: u64| x << 1 > 0xffe0_0000_0000_0000;
    for &bits32 in testkit::guest_widths() {
        for body in [X87, X87_RUN, X87_SPLIT, SSE_PS, SSE_PD, AVX_PS, T2_PS] {
            let code = asm(body, bits32);
            let x87 = body == X87 || body == X87_RUN || body == X87_SPLIT;
            // (MXCSR's offset, the status words' offsets)
            let (mx, sws) = match body {
                X87 => (0x26c, (0x208..=0x268).step_by(0x10).collect::<Vec<_>>()),
                X87_RUN => (0x28c, vec![0x278, 0x288]),
                X87_SPLIT => (0x29c, vec![0x298]),
                AVX_PS => (0x330, vec![]),
                _ => (0x2c0, vec![]),
            };
            for (what, d) in cases.iter().filter(|(w, _)| w.starts_with("x87") == x87) {
                let want = run(bits32, &code, d, Mode::Interp, Config::default());
                // x87 code may add to MXCSR the flags it sets in the status word (the
                // documented deviation, x86-emulator.md "x87 code adds its flags to MXCSR")
                let sw = sws
                    .iter()
                    .fold(0, |f, &s| f | u16_at(&want, s) as u32 & 0x3f);
                let nan_operand = nan(u64_at(d, 0x40)) || nan(u64_at(d, 0x48));
                for (name, cfg) in configs(bits32) {
                    let at = format!("i386 {bits32} {name} {what}");
                    let mut got = run(bits32, &code, d, Mode::Jit, cfg);
                    let (g, w) = (u32_at(&got, mx) & 0x3f, u32_at(&want, mx) & 0x3f);
                    if x87 {
                        assert_eq!(
                            g & !(w | sw),
                            0,
                            "{at}: MXCSR {g:#x}, status {sw:#x}\n{body}"
                        );
                        got[mx..mx + 4].copy_from_slice(&want[mx..mx + 4]);
                    } else {
                        // a QNaN propagates quietly: no IE
                        if !what.starts_with("fix") {
                            assert_eq!(g & 1, 0, "{at}: MXCSR.IE\n{body}");
                        }
                        // (MXCSR.DE only with Config::exact_de, as tests/nan_defer.rs)
                        if !cfg.exact_de {
                            got[mx] = got[mx] & !0x2 | want[mx] & 0x2;
                        }
                    }
                    // a QNaN divided by (or into) zero or a finite value raises no ZE
                    if body == X87 && nan_operand {
                        for s in [0x208, 0x218, 0x228, 0x238] {
                            assert_eq!(u16_at(&got, s) & 0x4, 0, "{at}: ZE at {s:#x}");
                        }
                    }
                    let diff: Vec<String> = (0x200..0x340)
                        .filter(|&k| got[k] != want[k])
                        .map(|k| format!("{k:#x}: {:#04x} want {:#04x}", got[k], want[k]))
                        .collect();
                    assert!(diff.is_empty(), "{at}: {diff:?}\n{body}");
                }
            }
        }
    }
    assert!(
        jit::tier2_stats().regions > t2,
        "tier 2 compiled no region: {:#?}",
        jit::tier2_log()
    );
}
