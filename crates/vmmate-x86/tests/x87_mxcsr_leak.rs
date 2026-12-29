//! Regression suite: x87 fast paths must not leak host FPSR flags into guest MXCSR.
//!
//! While generated code runs, host FPSR carries the guest MXCSR exception flags
//! (`IOC -> IE`, `DZC..IXC -> ZE..PE`; see `jit::fpsr_to_mxcsr` and the `Stmxcsr` lowering in
//! `jit/translate.rs`). x87 instructions must never alter guest MXCSR's `IE`/`DE`/`ZE`/`OE`/`UE`
//! flags (and on exact / no-`IXC` paths, must preserve `PE` as well).
//!
//! Every `#[test]` below compares the interpreter (`Mode::Interp`) against tier-1 JIT configs
//! (`default`, `per-op`, `all-on`; tier 2 is omitted because neither `x87_window.rs` nor
//! `x87_st64_ue.rs` enables it and tier 2 does not lower x87) in 64-bit mode (and 32-bit / i386
//! where the window below 4 GiB can be mapped, on macOS in the signed runner, matching
//! `x87_window.rs` and `x87_st64_ue.rs`). All tests assert exact memory,
//! GPR/XMM, x87 state/status word, MXCSR control bits, no lost sticky MXCSR flags, and zero
//! leaked `IE`/`DE`/`ZE`/`OE`/`UE` flags.
//!
//! What each test asserts on `MXCSR.PE`:
//!
//! - Exact MXCSR (all 6 flag bits `0x3f`, including `PE` — `StF(4)` `ColdKind::F32Wide` saves and
//!   restores host FPSR around `FCVT S<-D/D<-S` for doubles outside `897 <= e <= 1149` while
//!   keeping only the convert's `IXC` so exact conversions stay exact and `OFC`/`UFC` never leak,
//!   and `Tr::arith` screens operands outside `(-2^1023, 2^1023)` (add/sub: finite out-of-range
//!   takes the slow path directly so TwoSum cannot overflow) or `[2^-511, 2^511)` (mul/div:
//!   saves and restores FPSR around the host op while keeping only the op's `IXC`, dropping
//!   `OFC`/`UFC` so `MXCSR.PE` matches the fast path) to `ColdKind::ArWide`):
//!   - Group 1 exact conversions (`fstps_exact_f32_denormal`, `fsts_exact_f32_denormal`).
//!   - Group 4 exact / no-`IXC` arithmetic (`fadd_fsub_wide_finite`, `arith_zero_operands`,
//!     `arith_in_range_controls`, the `fsub`/`fsubr` cases of `fsub_and_rev_overflow`, the
//!     `2^600 * 2^-300` case of `fdiv_overflow_and_wide_exact_mul`, and the `2^-1074 * 2` case of
//!     `arith_denormal_operands`).
//!   - `sticky_mxcsr_oe_ue_pe_survives_arith_overflow`: pre-existing sticky MXCSR flags (`0x1fb8`,
//!     with `PE` already set) are preserved exactly without leaking or losing any flag.
//!
//! - Exact `IE`/`DE`/`ZE`/`OE`/`UE` + no lost sticky flags, `PE` superset accepted (matching
//!   `x87_window.rs::agree`, where fast paths that do not clear `IXC` may leave host `IXC`):
//!   - Group 1 inexact conversions (`fstps_min_subnormal_f64`, `fstps_rounds_to_f32_denormal`,
//!     `fstps_rounds_to_f32_zero`, `fsts_min_subnormal_f64`, `fsts_rounds_to_f32_denormal`,
//!     `fsts_rounds_to_f32_zero`): `F32Wide` keeps the convert's `IXC` (`MXCSR.PE`) like the fast
//!     path while dropping `UFC`/`OFC` (`MXCSR.UE`/`OE`).
//!   - Group 2 (`fstps_overflow_1e39`, `fstps_above_f32_max_rounds_to_max`,
//!     `fstps_overflow_f32_max_rounds_to_inf`, `fstps_overflow_f64_max`): inexact overflow /
//!     near-`FLT_MAX` conversions keep `IXC` (`MXCSR.PE`) and drop `OFC` (`MXCSR.OE`).
//!   - Group 3 (`fistps_out_of_range_and_inexact`, `fistpl_out_of_range`, `fistpl_inexact`,
//!     `fistpll_out_of_range`, `fistpll_inexact`, `fisttp_out_of_range_and_inexact`): `StI`
//!     screens `FE`'s exponent in integer registers before `FCVTZS` (`e >= 1023 + 31` for 16/32-bit,
//!     `e >= 1023 + 63` for 64-bit) so out-of-range/inf/NaN never raise host `IOC`; `FISTP m16`
//!     and `FISTTP` run in the interpreter helper.
//!   - Group 4 inexact / non-`ArWide` arithmetic (`fmul_overflow`, `fdiv_underflow`,
//!     `fadd_overflow`, `fsqrt_negative`, `fdiv_by_zero`, `fmul_underflow`, `fdivp_and_fmulp_reg`,
//!     `fimull_and_fidivl_out_of_range`, the `fdivr` cases of `fsub_and_rev_overflow`, the
//!     `1e300 / 1e-300` case of `fdiv_overflow_and_wide_exact_mul`, and the inexact tiny cases of
//!     `arith_denormal_operands`): `ArWide` keeps the host op's `IXC` (`MXCSR.PE`) while dropping
//!     `OFC`/`UFC` (`MXCSR.OE`/`UE`); `Kind::Sqrt` screens `< 2^-900` before `FSQRT`, and
//!     `ColdKind::Zdiv` constructs `±inf` in integer registers without `FDIV` so `DZC` -> `ZE`
//!     never leaks.
//!   - Group 5 (`fstpl_ext80_outside_f64_range`, `fbstp_out_of_range_and_inexact`): 80-bit
//!     exponent screen / interpreter helper.
//!   - `sticky_mxcsr_survives_exact_x87`, `sticky_mxcsr_survives_fstps_underflow`: pre-existing
//!     sticky `MXCSR.IE` (`0x1f81`) survives exact `fstps`/`faddl` and inexact underflowing
//!     `fstps` (`F32Wide` preserves `IE` and drops `UFC` -> `UE` while keeping `IXC` -> `PE`).

use vmmate_x86::jit::{self, Config};
use vmmate_x86::testkit::{self, Case, Snap};
use vmmate_x86::{Fault, Mode};

const MXCSR_DEFAULT: u64 = 0x1f80;
const MXCSR_STICKY_IE: u64 = 0x1f81;
const MXCSR_STICKY_OE_UE_PE: u64 = 0x1fb8;
const CWS_BOTH: &[u16] = &[0x027f, 0x037f];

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

fn window(bits32: bool) -> testkit::Window {
    if bits32 {
        testkit::window32()
    } else {
        testkit::window()
    }
}

struct Out {
    r: Result<(Snap, Vec<u8>), Fault>,
    x87: String,
    cw_sw: u32,
    rip: u64,
    mxcsr: u64,
}

fn run(bits32: bool, code: &[u8], data: &[u8], mxcsr: u64, mode: Mode, cfg: Config) -> Out {
    let w = window(bits32);
    let mut s = Snap {
        rflags: 0x202,
        mxcsr,
        ..Snap::default()
    };
    s.gpr[3] = w.data;
    s.gpr[4] = w.data + 0x8000;
    let case = Case {
        name: "x87_mxcsr_leak",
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
    let mut c = testkit::last_state();
    for k in 0..8 {
        if c.x87.exact_mask & (0x101 << k) == 0 {
            c.x87.exact_m[k] = 0;
            c.x87.exact_se[k] = 0;
        }
    }
    Out {
        r,
        x87: format!("{:?}", c.x87),
        cw_sw: c.x87_cw_sw,
        rip: c.rip,
        mxcsr: c.mxcsr as u64,
    }
}

fn fmt_mxcsr_flags(bits: u64) -> String {
    const NAMES: &[(u64, &str)] = &[
        (0x01, "IE"),
        (0x02, "DE"),
        (0x04, "ZE"),
        (0x08, "OE"),
        (0x10, "UE"),
        (0x20, "PE"),
    ];
    let mut out = Vec::new();
    for &(m, name) in NAMES {
        if bits & m != 0 {
            out.push(name);
        }
    }
    if out.is_empty() {
        "none".to_string()
    } else {
        out.join("|")
    }
}

/// Compare `a` (interpreter) against `b` (JIT): stored memory, GPR/XMM, x87 state, MXCSR control
/// bits, no lost sticky MXCSR flags, and MXCSR flags (`0x3f`) either exactly (`exact_pe = true`,
/// for paths that save/restore FPSR) or accepting only an extra `PE` (`0x20`) bit (`exact_pe =
/// false`, matching `x87_window.rs::agree` for `PE` while still rejecting any `IE`/`DE`/`ZE`/`OE`/
/// `UE` leak). Returns a diagnostic line on any mismatch.
fn agree(what: &str, a: &Out, b: &Out, exact_pe: bool) -> Option<String> {
    match (&a.r, &b.r) {
        (Ok(x), Ok(y)) => {
            // Equalize Snap.mxcsr (which carries `testkit::NO_DE` on JIT snapshots) only while
            // checking GPR/XMM/memory via `testkit::diff`; MXCSR itself is checked below from
            // `testkit::last_state().mxcsr`.
            let mut y_nomx = y.clone();
            y_nomx.0.mxcsr = x.0.mxcsr;
            let d = testkit::diff(x, &y_nomx, 0);
            if !d.is_empty() {
                return Some(format!("{what}: state/memory mismatch:\n{d}"));
            }
        }
        (Err(f), Err(g)) => {
            if f != g {
                return Some(format!("{what}: fault mismatch: interp {f:?} vs jit {g:?}"));
            }
            if a.rip != b.rip {
                return Some(format!(
                    "{what}: fault RIP mismatch: interp {:#x} vs jit {:#x}",
                    a.rip, b.rip
                ));
            }
        }
        (x, y) => {
            return Some(format!(
                "{what}: outcome mismatch: interp {:?} vs jit {:?}",
                x.as_ref().err(),
                y.as_ref().err()
            ));
        }
    }
    if a.x87 != b.x87 || a.cw_sw != b.cw_sw {
        return Some(format!(
            "{what}: x87 state mismatch:\n  interp: {} cw_sw={:#010x}\n  jit:    {} cw_sw={:#010x}",
            a.x87, a.cw_sw, b.x87, b.cw_sw
        ));
    }
    let extra = (b.mxcsr & !a.mxcsr) & 0x3f;
    let lost = (a.mxcsr & !b.mxcsr) & 0x3f;
    let bad_extra = if exact_pe { extra } else { extra & !0x20 };
    if lost != 0 || bad_extra != 0 {
        let diff = (a.mxcsr ^ b.mxcsr) & 0x3f;
        let tag = if diff == 0x20 && lost == 0 {
            " [PE-only]"
        } else {
            ""
        };
        return Some(format!(
            "{what}: MXCSR flags mismatch{tag}: interp {:#06x} ({}) vs jit {:#06x} ({}) \
             [extra: {}, lost: {}]",
            a.mxcsr,
            fmt_mxcsr_flags(a.mxcsr & 0x3f),
            b.mxcsr,
            fmt_mxcsr_flags(b.mxcsr & 0x3f),
            fmt_mxcsr_flags(extra),
            fmt_mxcsr_flags(lost),
        ));
    }
    if (a.mxcsr & !0x3f) != (b.mxcsr & !0x3f) {
        return Some(format!(
            "{what}: MXCSR control mismatch: interp {:#06x} vs jit {:#06x}",
            a.mxcsr, b.mxcsr
        ));
    }
    None
}

/// Tier-1 JIT configurations matching `x87_window.rs` and `x87_st64_ue.rs`, plus bare `default`.
fn configs(bits32: bool) -> Vec<(&'static str, Config)> {
    let base = Config {
        bits32,
        ..Config::default()
    };
    let t1 = Config::default().with_levers("x87_t1").unwrap();
    let all_on = Config {
        native_fpcr: true,
        fault_flags: true,
        fp_exceptions: vmmate_x86::fpx::Switch::On,
        x87_f64: true,
        x87_range: true,
        x87_static: true,
        x87_static_arith: true,
        x87_short: true,
        x87_g1: true,
        x87_neon: true,
        x87_neon_zone: true,
        x87_neon_fcomi: true,
        x87_fpcr_free: true,
        x87_window: true,
        bits32,
        ..t1.with_levers("every").unwrap()
    };
    let per_op = Config {
        x87_f64: false,
        x87_static: false,
        x87_static_arith: false,
        x87_short: false,
        x87_g1: false,
        x87_neon_zone: false,
        x87_screen_run: false,
        ..all_on
    };
    vec![("default", base), ("per-op", per_op), ("all-on", all_on)]
}

/// Data layout: 80-bit value at 0x40..0x4a, doubles at 0x80 and 0x88, stores at 0x200..0x220
/// (pre-filled with 0xa5 so missing stores are caught), control word at 0x3f0.
fn data_dbls(d0: u64, d1: u64) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[0x80..0x88].copy_from_slice(&d0.to_le_bytes());
    d[0x88..0x90].copy_from_slice(&d1.to_le_bytes());
    d[0x200..0x220].fill(0xa5);
    d
}

fn data_dbl_i32(d0: u64, n: i32) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[0x80..0x88].copy_from_slice(&d0.to_le_bytes());
    d[0x90..0x94].copy_from_slice(&n.to_le_bytes());
    d[0x200..0x220].fill(0xa5);
    d
}

fn data_ext80(m: u64, se: u16) -> Vec<u8> {
    let mut d = vec![0u8; 0x400];
    d[0x40..0x48].copy_from_slice(&m.to_le_bytes());
    d[0x48..0x4a].copy_from_slice(&se.to_le_bytes());
    d[0x200..0x220].fill(0xa5);
    d
}

struct Spec<'a> {
    label: &'a str,
    body: &'a str,
    data: Vec<u8>,
    cws: &'a [u16],
    mxcsrs: &'a [u64],
}

fn check_cases_mode(cases: &[Spec<'_>], exact_pe: bool) {
    jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let modes = testkit::guest_widths();
    let mut failures = Vec::new();
    for spec in cases {
        for &bits32 in modes {
            let arch = if bits32 { "i386" } else { "x64" };
            for &cw in spec.cws {
                let mut d = spec.data.clone();
                d[0x3f0..0x3f2].copy_from_slice(&cw.to_le_bytes());
                let code = if cw == 0x037f {
                    asm(spec.body, bits32)
                } else {
                    asm(&format!("fldcw 0x3f0(B); {}", spec.body), bits32)
                };
                for &mx in spec.mxcsrs {
                    let interp = run(bits32, &code, &d, mx, Mode::Interp, Config::default());
                    for (name, cfg) in configs(bits32) {
                        let got = run(bits32, &code, &d, mx, Mode::Jit, cfg);
                        let what = format!(
                            "{} [{arch} {name} cw={cw:#06x} mxcsr={mx:#06x}]",
                            spec.label
                        );
                        if let Some(msg) = agree(&what, &interp, &got, exact_pe) {
                            failures.push(msg);
                        }
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n"));
}

fn spec<'a>(
    label: &'a str,
    body: &'a str,
    data: Vec<u8>,
    cws: &'a [u16],
    mxcsrs: &'a [u64],
) -> Spec<'a> {
    Spec {
        label,
        body,
        data,
        cws,
        mxcsrs,
    }
}

/// Assert exact MXCSR flags (including `PE`) for exact / no-`IXC` cases (or when `PE` is already set).
fn check_cases_exact(cases: &[Spec<'_>]) {
    check_cases_mode(cases, true);
}

fn check_one_exact(label: &str, body: &str, data: Vec<u8>, cws: &[u16], mxcsrs: &[u64]) {
    check_cases_exact(&[spec(label, body, data, cws, mxcsrs)]);
}

/// Assert exact non-`PE` MXCSR flags (`IE`/`DE`/`ZE`/`OE`/`UE`) and no lost sticky flags,
/// accepting an extra `PE` bit (matching `x87_window.rs::agree`).
fn check_cases_pe_ok(cases: &[Spec<'_>]) {
    check_cases_mode(cases, false);
}

fn check_one_pe_ok(label: &str, body: &str, data: Vec<u8>, cws: &[u16], mxcsrs: &[u64]) {
    check_cases_pe_ok(&[spec(label, body, data, cws, mxcsrs)]);
}

// ============================================================================
// Group 1: fstps / fsts of underflowing and float-denormal doubles (IE..UE exact via
// ColdKind::F32Wide; exact MXCSR for exact 2^-149, PE superset for inexact conversions)
// ============================================================================

/// Exact repro: qword 1 (`2^-1074`) stored via `fstps` goes through `ColdKind::F32Wide`
/// (keeps only convert `IXC` -> `PE`, drops `UFC` -> `UE`) and must not leak `UE` or any other
/// non-`PE` flag.
#[test]
fn fstps_min_subnormal_f64() {
    check_one_pe_ok(
        "fstps 2^-1074",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(1, 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fstps_rounds_to_f32_denormal() {
    check_one_pe_ok(
        "fstps 1e-40 (rounds to f32 denormal)",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(1e-40_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fstps_rounds_to_f32_zero() {
    check_one_pe_ok(
        "fstps 1e-50 (rounds to f32 zero)",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(1e-50_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// Exact float denormal (`2^-149`): goes through `ColdKind::F32Wide`, conversion is exact so
/// MXCSR is exact.
#[test]
fn fstps_exact_f32_denormal() {
    let min_sub_f32 = f32::from_bits(1) as f64;
    check_one_exact(
        "fstps 2^-149 (exact f32 denormal)",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(min_sub_f32.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fsts_min_subnormal_f64() {
    check_one_pe_ok(
        "fsts 2^-1074",
        "fldl 0x80(B); fsts 0x200(B)",
        data_dbls(1, 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fsts_rounds_to_f32_denormal() {
    check_one_pe_ok(
        "fsts 1e-40 (rounds to f32 denormal)",
        "fldl 0x80(B); fsts 0x200(B)",
        data_dbls(1e-40_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fsts_rounds_to_f32_zero() {
    check_one_pe_ok(
        "fsts 1e-50 (rounds to f32 zero)",
        "fldl 0x80(B); fsts 0x200(B)",
        data_dbls(1e-50_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// Exact float denormal (`2^-149`) via non-popping `fsts`: goes through `ColdKind::F32Wide`,
/// conversion is exact so MXCSR is exact.
#[test]
fn fsts_exact_f32_denormal() {
    let min_sub_f32 = f32::from_bits(1) as f64;
    check_one_exact(
        "fsts 2^-149 (exact f32 denormal)",
        "fldl 0x80(B); fsts 0x200(B)",
        data_dbls(min_sub_f32.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

// ============================================================================
// Group 2: fstps of values at / above float overflow (PE superset accepted, IE..UE exact)
// ============================================================================

#[test]
fn fstps_overflow_1e39() {
    check_one_pe_ok(
        "fstps 1e39",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(1e39_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// `f32::MAX as f64 * (1 + 2^-25)` has biased exponent `1150` (above the `897..=1149` fast path),
/// so `ColdKind::F32Wide` runs the inexact convert keeping only `IXC` (`PE`) and dropping `OFC`/`UFC`.
#[test]
fn fstps_above_f32_max_rounds_to_max() {
    let v = f32::MAX as f64 * (1.0 + 2.0_f64.powi(-25));
    check_one_pe_ok(
        "fstps f32::MAX*(1+2^-25)",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(v.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// Values just above `f32::MAX` that round to `+inf`: the exact half-ULP tie `f32::MAX + 2^103`
/// and `f32::MAX * (1 + 2^-24)`. `ColdKind::F32Wide` keeps only `IXC` (`PE`) and drops `OFC` (`OE`).
#[test]
fn fstps_overflow_f32_max_rounds_to_inf() {
    let tie_to_inf = f32::MAX as f64 + 2.0_f64.powi(103);
    let above_tie = f32::MAX as f64 * (1.0 + 2.0_f64.powi(-24));
    check_cases_pe_ok(&[
        spec(
            "fstps f32::MAX+2^103 (half-ULP tie -> inf)",
            "fldl 0x80(B); fstps 0x200(B)",
            data_dbls(tie_to_inf.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fstps f32::MAX*(1+2^-24) (-> inf)",
            "fldl 0x80(B); fstps 0x200(B)",
            data_dbls(above_tie.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn fstps_overflow_f64_max() {
    check_one_pe_ok(
        "fstps f64::MAX",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(f64::MAX.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

// ============================================================================
// Group 3: fistps / fistpl / fistpll / fisttp (PE superset accepted, IE..UE exact)
// ============================================================================

/// `FISTP m16` runs in the interpreter helper.
#[test]
fn fistps_out_of_range_and_inexact() {
    check_cases_pe_ok(&[
        spec(
            "fistps 1e20",
            "fldl 0x80(B); fistps 0x200(B)",
            data_dbls(1e20_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fistps 2.5",
            "fldl 0x80(B); fistps 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fistps -0.5",
            "fldl 0x80(B); fistps 0x200(B)",
            data_dbls((-0.5_f64).to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

/// `Kind::StI(4, true)` screens `FE`'s exponent (`>= 1023 + 31`) before `FCVTZS`, preventing `IE`.
#[test]
fn fistpl_out_of_range() {
    check_one_pe_ok(
        "fistpl 1e20",
        "fldl 0x80(B); fistpl 0x200(B)",
        data_dbls(1e20_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fistpl_inexact() {
    check_cases_pe_ok(&[
        spec(
            "fistpl 2.5",
            "fldl 0x80(B); fistpl 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fistpl -0.5",
            "fldl 0x80(B); fistpl 0x200(B)",
            data_dbls((-0.5_f64).to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

/// `Kind::StI(8, true)` screens `FE`'s exponent (`>= 1023 + 63`) before `FCVTZS`, preventing `IE`.
#[test]
fn fistpll_out_of_range() {
    check_one_pe_ok(
        "fistpll 1e20",
        "fldl 0x80(B); fistpll 0x200(B)",
        data_dbls(1e20_f64.to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fistpll_inexact() {
    check_cases_pe_ok(&[
        spec(
            "fistpll 2.5",
            "fldl 0x80(B); fistpll 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fistpll -0.5",
            "fldl 0x80(B); fistpll 0x200(B)",
            data_dbls((-0.5_f64).to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

/// `FISTTP m16/m32/m64` (decoded in `decode.rs`): runs in the interpreter helper.
#[test]
fn fisttp_out_of_range_and_inexact() {
    check_cases_pe_ok(&[
        spec(
            "fisttps 1e20",
            "fldl 0x80(B); fisttps 0x200(B)",
            data_dbls(1e20_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fisttps 2.5",
            "fldl 0x80(B); fisttps 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fisttpl 1e20",
            "fldl 0x80(B); fisttpl 0x200(B)",
            data_dbls(1e20_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fisttpl -0.5",
            "fldl 0x80(B); fisttpl 0x200(B)",
            data_dbls((-0.5_f64).to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fisttpll 1e20",
            "fldl 0x80(B); fisttpll 0x200(B)",
            data_dbls(1e20_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fisttpll 2.5",
            "fldl 0x80(B); fisttpll 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

// ============================================================================
// Group 4: x87 arithmetic followed by fstpl to memory (IE..UE exact via ColdKind::ArWide;
// exact MXCSR where the result is exact or the path cannot raise IXC, PE superset where inexact)
// ============================================================================

#[test]
fn fmul_overflow() {
    check_one_pe_ok(
        "fmul 1e300 * 1e300; fstpl",
        "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
        data_dbls(1e300_f64.to_bits(), 1e300_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fdiv_underflow() {
    check_one_pe_ok(
        "fdiv 1e-300 / 1e300; fstpl",
        "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
        data_dbls(1e-300_f64.to_bits(), 1e300_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fadd_overflow() {
    check_one_pe_ok(
        "fadd 1e308 + 1e308; fstpl",
        "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
        data_dbls(1e308_f64.to_bits(), 1e308_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// `Kind::Sqrt` screens `< 2^-900` before `FSQRT` (and `x87_f64` screens `< 0`).
#[test]
fn fsqrt_negative() {
    check_one_pe_ok(
        "fsqrt(-1.0); fstpl",
        "fldl 0x80(B); fsqrt; fstpl 0x200(B)",
        data_dbls((-1.0_f64).to_bits(), 0),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

/// `ColdKind::Zdiv` constructs `±inf` in integer registers without running `FDIV`, preventing `ZE`.
#[test]
fn fdiv_by_zero() {
    check_one_pe_ok(
        "fdiv 1.0 / 0.0; fstpl",
        "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
        data_dbls(1.0_f64.to_bits(), 0.0_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fmul_underflow() {
    check_one_pe_ok(
        "fmul 1e-200 * 1e-200; fstpl",
        "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
        data_dbls(1e-200_f64.to_bits(), 1e-200_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn fsub_and_rev_overflow() {
    // Out-of-range add/sub (`max >= 2^1023`) takes the slow path directly without running a host
    // op, so it cannot raise IXC.
    check_cases_exact(&[
        spec(
            "fsub DBL_MAX - (-DBL_MAX); fstpl",
            "fldl 0x80(B); fsubl 0x88(B); fstpl 0x200(B)",
            data_dbls(f64::MAX.to_bits(), (-f64::MAX).to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fsubr DBL_MAX - (-DBL_MAX); fstpl",
            "fldl 0x80(B); fsubrl 0x88(B); fstpl 0x200(B)",
            data_dbls((-f64::MAX).to_bits(), f64::MAX.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
    // Wide inexact `fdivr` keeps the op's IXC (PE) while dropping OFC/UFC (OE/UE).
    check_cases_pe_ok(&[
        spec(
            "fdivr 1e300 / 1e-300; fstpl",
            "fldl 0x80(B); fdivrl 0x88(B); fstpl 0x200(B)",
            data_dbls(1e-300_f64.to_bits(), 1e300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdivr 1e-300 / 1e300; fstpl",
            "fldl 0x80(B); fdivrl 0x88(B); fstpl 0x200(B)",
            data_dbls(1e300_f64.to_bits(), 1e-300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

/// Finite add/sub operands with `max(|a|, |b|) >= 2^1023` whose result is finite (would overflow
/// TwoSum's `bb = r - x` into MXCSR `OE|PE` if `ColdKind::ArWide` rejoined after the host op):
/// must take the slow path directly and leave MXCSR exact.
#[test]
fn fadd_fsub_wide_finite() {
    let p2_1023 = (1023u64 + 1023) << 52;
    let neg_p2_1022 = (1u64 << 63) | ((1023u64 + 1022) << 52);
    check_cases_exact(&[
        spec(
            "fadd 2^1023 + (-DBL_MAX); fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(p2_1023, (-f64::MAX).to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fsub 2^1023 - DBL_MAX; fstpl",
            "fldl 0x80(B); fsubl 0x88(B); fstpl 0x200(B)",
            data_dbls(p2_1023, f64::MAX.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "faddp DBL_MAX + (-2^1022); fstpl",
            "fldl 0x80(B); fldl 0x88(B); faddp; fstpl 0x200(B)",
            data_dbls(f64::MAX.to_bits(), neg_p2_1022),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fadd DBL_MAX + (-DBL_MAX) (exact zero); fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(f64::MAX.to_bits(), (-f64::MAX).to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn fdivp_and_fmulp_reg() {
    check_cases_pe_ok(&[
        spec(
            "fdivp (1e300, 1e-300); fstpl",
            "fldl 0x80(B); fldl 0x88(B); fdivp; fstpl 0x200(B)",
            data_dbls(1e300_f64.to_bits(), 1e-300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdivp (1e-300, 1e300); fstpl",
            "fldl 0x80(B); fldl 0x88(B); fdivp; fstpl 0x200(B)",
            data_dbls(1e-300_f64.to_bits(), 1e300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fmulp 1e300 * 1e300; fstpl",
            "fldl 0x80(B); fldl 0x88(B); fmulp; fstpl 0x200(B)",
            data_dbls(1e300_f64.to_bits(), 1e300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fmulp 1e-200 * 1e-200; fstpl",
            "fldl 0x80(B); fldl 0x88(B); fmulp; fstpl 0x200(B)",
            data_dbls(1e-200_f64.to_bits(), 1e-200_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn fdiv_overflow_and_wide_exact_mul() {
    let p2_600 = (1023u64 + 600) << 52;
    let p2_m300 = (1023u64 - 300) << 52;
    check_one_pe_ok(
        "fdiv 1e300 / 1e-300; fstpl",
        "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
        data_dbls(1e300_f64.to_bits(), 1e-300_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
    check_one_exact(
        "fmul 2^600 * 2^-300 (out of fast range, exact-range result); fstpl",
        "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
        data_dbls(p2_600, p2_m300),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
}

#[test]
fn arith_zero_operands() {
    check_cases_exact(&[
        spec(
            "fmul 0 * 1e300; fstpl",
            "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
            data_dbls(0.0_f64.to_bits(), 1e300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fmul 0 * 2^-1074; fstpl",
            "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
            data_dbls(0.0_f64.to_bits(), 1),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdiv 0 / 1e-310; fstpl",
            "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
            data_dbls(0.0_f64.to_bits(), 1e-310_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdiv 1e300 / 0 (ZE masked); fstpl",
            "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
            data_dbls(1e300_f64.to_bits(), 0.0_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn arith_denormal_operands() {
    let p2_m1060 = 1u64 << 14;
    let p2_m20 = (1023u64 - 20) << 52;
    check_one_exact(
        "fmul 2^-1074 * 2 (exact tiny); fstpl",
        "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
        data_dbls(1, 2.0_f64.to_bits()),
        CWS_BOTH,
        &[MXCSR_DEFAULT],
    );
    check_cases_pe_ok(&[
        spec(
            "fmul 2^-1060 * 2^-20 (inexact tiny); fstpl",
            "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
            data_dbls(p2_m1060, p2_m20),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdiv 1e-310 / 3; fstpl",
            "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
            data_dbls(1e-310_f64.to_bits(), 3.0_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn fimull_and_fidivl_out_of_range() {
    check_cases_pe_ok(&[
        spec(
            "fimull 1e300 * 1_000_000_000; fstpl",
            "fldl 0x80(B); fimull 0x90(B); fstpl 0x200(B)",
            data_dbl_i32(1e300_f64.to_bits(), 1_000_000_000),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fidivl 1e-305 / 1_000_000_000; fstpl",
            "fldl 0x80(B); fidivl 0x90(B); fstpl 0x200(B)",
            data_dbl_i32(1e-305_f64.to_bits(), 1_000_000_000),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

#[test]
fn arith_in_range_controls() {
    check_cases_exact(&[
        spec(
            "fadd 1.5 + 2.25; fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(1.5_f64.to_bits(), 2.25_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fsub 3.5 - 1.25; fstpl",
            "fldl 0x80(B); fsubl 0x88(B); fstpl 0x200(B)",
            data_dbls(3.5_f64.to_bits(), 1.25_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fmul 1.5 * 2.25; fstpl",
            "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
            data_dbls(1.5_f64.to_bits(), 2.25_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fdiv 4.5 / 2.0; fstpl",
            "fldl 0x80(B); fdivl 0x88(B); fstpl 0x200(B)",
            data_dbls(4.5_f64.to_bits(), 2.0_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

// ============================================================================
// Group 5: fstpl (m64) of 80-bit values outside double range, and fbstp (PE superset accepted)
// ============================================================================

/// `fldt` and `fstpl` screen the 80-bit exponent in integer registers.
#[test]
fn fstpl_ext80_outside_f64_range() {
    check_cases_pe_ok(&[
        spec(
            "fldt 2^1025; fstpl (above f64 range)",
            "fldt 0x40(B); fstpl 0x200(B)",
            data_ext80(1 << 63, 0x4400),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fldt 2^-4095; fstpl (below f64 range)",
            "fldt 0x40(B); fstpl 0x200(B)",
            data_ext80(1 << 63, 0x3000),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

/// `FBSTP m80bcd` (decoded in `decode.rs`): runs in the interpreter helper.
#[test]
fn fbstp_out_of_range_and_inexact() {
    check_cases_pe_ok(&[
        spec(
            "fbstp 1e20 (out of 18-digit BCD range)",
            "fldl 0x80(B); fbstp 0x200(B)",
            data_dbls(1e20_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fbstp 2.5 (inexact)",
            "fldl 0x80(B); fbstp 0x200(B)",
            data_dbls(2.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
        spec(
            "fbstp -0.5 (inexact)",
            "fldl 0x80(B); fbstp 0x200(B)",
            data_dbls((-0.5_f64).to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_DEFAULT],
        ),
    ]);
}

// ============================================================================
// Sticky MXCSR flags preservation (MXCSR = 0x1f81, IE already set)
// ============================================================================

/// Pre-existing sticky `MXCSR.IE` (`0x1f81`) survives exact x87 ops without losing `IE` or leaking
/// non-`PE` flags.
#[test]
fn sticky_mxcsr_survives_exact_x87() {
    let min_sub_f32 = f32::from_bits(1) as f64;
    check_cases_pe_ok(&[
        spec(
            "sticky IE + fstps 1.5",
            "fldl 0x80(B); fstps 0x200(B)",
            data_dbls(1.5_f64.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_STICKY_IE],
        ),
        spec(
            "sticky IE + fstps 2^-149",
            "fldl 0x80(B); fstps 0x200(B)",
            data_dbls(min_sub_f32.to_bits(), 0),
            CWS_BOTH,
            &[MXCSR_STICKY_IE],
        ),
        spec(
            "sticky IE + fadd 1.5 + 2.5; fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(1.5_f64.to_bits(), 2.5_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_IE],
        ),
    ]);
}

/// Ensures `ColdKind::F32Wide` stops the `UE` leak (keeping only `IXC` -> `PE`) and preserves
/// pre-existing sticky `MXCSR.IE` (`0x1f81`) rather than zeroing FPSR.
#[test]
fn sticky_mxcsr_survives_fstps_underflow() {
    check_one_pe_ok(
        "sticky IE + fstps 2^-1074",
        "fldl 0x80(B); fstps 0x200(B)",
        data_dbls(1, 0),
        CWS_BOTH,
        &[MXCSR_STICKY_IE],
    );
}

/// Ensures `ColdKind::ArWide` preserves pre-existing sticky `OE|UE|PE` (`0x1fb8`) exactly across
/// overflowing and finite out-of-range arithmetic ops rather than clearing or losing flags.
#[test]
fn sticky_mxcsr_oe_ue_pe_survives_arith_overflow() {
    let p2_1023 = (1023u64 + 1023) << 52;
    let neg_p2_1022 = (1u64 << 63) | ((1023u64 + 1022) << 52);
    check_cases_exact(&[
        spec(
            "sticky OE|UE|PE + fmul 1e300 * 1e300; fstpl",
            "fldl 0x80(B); fmull 0x88(B); fstpl 0x200(B)",
            data_dbls(1e300_f64.to_bits(), 1e300_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
        spec(
            "sticky OE|UE|PE + fadd 1e308 + 1e308; fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(1e308_f64.to_bits(), 1e308_f64.to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
        spec(
            "sticky OE|UE|PE + fadd 2^1023 + (-DBL_MAX); fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(p2_1023, (-f64::MAX).to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
        spec(
            "sticky OE|UE|PE + fsub 2^1023 - DBL_MAX; fstpl",
            "fldl 0x80(B); fsubl 0x88(B); fstpl 0x200(B)",
            data_dbls(p2_1023, f64::MAX.to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
        spec(
            "sticky OE|UE|PE + faddp DBL_MAX + (-2^1022); fstpl",
            "fldl 0x80(B); fldl 0x88(B); faddp; fstpl 0x200(B)",
            data_dbls(f64::MAX.to_bits(), neg_p2_1022),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
        spec(
            "sticky OE|UE|PE + fadd DBL_MAX + (-DBL_MAX) (exact zero); fstpl",
            "fldl 0x80(B); faddl 0x88(B); fstpl 0x200(B)",
            data_dbls(f64::MAX.to_bits(), (-f64::MAX).to_bits()),
            CWS_BOTH,
            &[MXCSR_STICKY_OE_UE_PE],
        ),
    ]);
}
