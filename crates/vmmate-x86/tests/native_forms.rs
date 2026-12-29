//! XC1 lever (c), \`Config::native_forms\` (x86-emulator.md 10.47): forms that took the
//! interpreter helper, translated natively, must end where the interpreter does:
//! - VCVTPS2DQ x/ymm (register and memory sources) under every MXCSR rounding control (a
//!   directed one re-runs it in the interpreter), FTZ with DAZ;
//! - DPPS/DPPD and VDPPS x/ymm, VDPPD under many imm8 masks (unselected lanes holding NaNs,
//!   infinities and huge values that must raise nothing), with NaN, infinite, denormal,
//!   overflowing and cancelling operands, under every RC, FTZ with DAZ, with and without exact DE;
//! - the SSSE3 PHADDW/D/SW, PHSUBW/D/SW, PABSB/W/D and PMULHRSW and their VEX xmm/ymm forms,
//!   on the 16-bit edges (-32768, 32767) that saturate or wrap.
//!
//! Upper YMM halves are stored to memory (the snapshots hold the XMM halves only). Under the
//! lever a loop of the forms makes no helper call.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::testkit::{self, Case, Rng, Snap};

fn lever(exact_de: bool) -> Config {
    Config {
        exact_de,
        ..Config::default()
    }
    .with_levers("native_forms")
    .expect("lever")
}

fn f32_edge(rng: &mut Rng) -> u32 {
    let e = [
        0x7fc0_0001u32,
        0xffc0_0000,
        0x7fa0_0001,
        0x7f80_0000,
        0xff80_0000,
        0,
        0x8000_0000,
        1,
        0x807f_ffff,
        0x0080_0000,
        0x4f00_0000,
        0xcf00_0000,
        0x4eff_ffff,
        0x3f80_0000,
        0x3fc0_0000,
        0xbfc0_0000,
        0x4040_0000,
        0x7f7f_ffff,
        0xff7f_ffff,
        0x1f80_0000,
        0x5f80_0000,
    ];
    match rng.below(4) {
        0 | 1 => *rng.pick(&e),
        2 => {
            (rng.below(1 << 24) as f32 + 0.5 * rng.below(3) as f32).to_bits()
                ^ (rng.u64() as u32 & 0x8000_0000)
        }
        _ => rng.u64() as u32,
    }
}

fn f64_edge(rng: &mut Rng) -> u64 {
    let e = [
        0x7ff8_0000_0000_0001u64,
        0xfff8_0000_0000_0000,
        0x7ff4_0000_0000_0001,
        0x7ff0_0000_0000_0000,
        0xfff0_0000_0000_0000,
        0,
        0x8000_0000_0000_0000,
        1,
        0x800f_ffff_ffff_ffff,
        0x0010_0000_0000_0000,
        0x3ff0_0000_0000_0000,
        0xbff8_0000_0000_0000,
        0x7fef_ffff_ffff_ffff,
        0x1ff0_0000_0000_0000,
        0x5ff0_0000_0000_0000,
    ];
    match rng.below(4) {
        0 | 1 => *rng.pick(&e),
        2 => (rng.below(1 << 53) as f64 * 0.75).to_bits() ^ (rng.u64() & 1 << 63),
        _ => rng.u64(),
    }
}

fn i16_edge(rng: &mut Rng) -> u64 {
    let mut v = 0u64;
    for k in 0..4 {
        let w: u16 = match rng.below(4) {
            0 => *rng.pick(&[0x8000u16, 0x7fff, 0xffff, 0, 1, 0x4000, 0xc000, 0x8001]),
            _ => rng.u64() as u16,
        };
        v |= (w as u64) << (16 * k);
    }
    v
}

fn xmm(rng: &mut Rng) -> [u64; 2] {
    match rng.below(3) {
        0 => [f64_edge(rng), f64_edge(rng)],
        1 => {
            let l = [f32_edge(rng), f32_edge(rng), f32_edge(rng), f32_edge(rng)];
            [
                l[0] as u64 | (l[1] as u64) << 32,
                l[2] as u64 | (l[3] as u64) << 32,
            ]
        }
        _ => [i16_edge(rng), i16_edge(rng)],
    }
}

/// The forms: each ends with its YMM upper halves stored at RDI + 0x20.. where it has any.
fn forms() -> Vec<String> {
    let mut v: Vec<String> = [
        "vcvtps2dq %xmm1,%xmm2; vcvtps2dq 0x40(%rsi),%xmm3",
        "vcvtps2dq %xmm4,%xmm4",
        "cvtps2dq %xmm4,%xmm4",
        "vmovups 0x40(%rsi),%ymm4; vcvtps2dq %ymm4,%ymm5; vcvtps2dq 0x60(%rsi),%ymm6; \
         vextractf128 $1,%ymm5,0x20(%rdi); vextractf128 $1,%ymm6,0x30(%rdi)",
        "vmovups 0x40(%rsi),%ymm4; vcvtps2dq %ymm4,%ymm4; vextractf128 $1,%ymm4,0x20(%rdi)",
        "vmovups 0x40(%rsi),%ymm7; vcvtps2dq %xmm1,%xmm7; vextractf128 $1,%ymm7,0x20(%rdi)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for imm in [
        0xffu32, 0x7f, 0x71, 0xf1, 0x55, 0xa3, 0x0f, 0xf0, 0x31, 0x18, 0xe2, 0x00,
    ] {
        v.push(format!(
            "dpps ${imm:#x},%xmm1,%xmm2; dpps ${imm:#x},0x40(%rsi),%xmm3; dpps ${imm:#x},%xmm4,%xmm4"
        ));
        v.push(format!(
            "vmovups 0x40(%rsi),%ymm4; vmovups 0x60(%rsi),%ymm5; vdpps ${imm:#x},%ymm4,%ymm5,%ymm6; \
             vdpps ${imm:#x},0x40(%rsi),%ymm5,%ymm7; vdpps ${imm:#x},%xmm1,%xmm2,%xmm8; \
             vextractf128 $1,%ymm6,0x20(%rdi); vextractf128 $1,%ymm7,0x30(%rdi)"
        ));
    }
    for imm in [0x33u32, 0x31, 0x13, 0x21, 0x03, 0x30, 0x12] {
        v.push(format!(
            "dppd ${imm:#x},%xmm1,%xmm2; dppd ${imm:#x},0x40(%rsi),%xmm3; \
             vmovups 0x40(%rsi),%ymm9; vdppd ${imm:#x},%xmm1,%xmm4,%xmm9; \
             vextractf128 $1,%ymm9,0x20(%rdi)"
        ));
    }
    for m in [
        "phaddw", "phaddd", "phaddsw", "phsubw", "phsubd", "phsubsw", "pabsb", "pabsw", "pabsd",
        "pmulhrsw",
    ] {
        v.push(format!(
            "{m} %xmm1,%xmm2; {m} 0x40(%rsi),%xmm3; {m} %xmm4,%xmm4"
        ));
        let vm = format!("v{m}");
        let (x, y) = if m.starts_with("pabs") {
            (
                format!("{vm} %xmm1,%xmm5"),
                format!("{vm} 0x40(%rsi),%ymm7; {vm} %ymm4,%ymm6"),
            )
        } else {
            (
                format!("{vm} %xmm1,%xmm2,%xmm5"),
                format!("{vm} 0x40(%rsi),%ymm5,%ymm7; {vm} %ymm4,%ymm5,%ymm6"),
            )
        };
        v.push(format!(
            "vmovups 0x40(%rsi),%ymm4; vmovups 0x60(%rsi),%ymm5; {x}; {y}; \
             vextractf128 $1,%ymm5,0x20(%rdi); vextractf128 $1,%ymm6,0x30(%rdi); \
             vextractf128 $1,%ymm7,0x40(%rdi)"
        ));
    }
    v
}

fn assemble(body: &str) -> Vec<u8> {
    let src = format!(
        "_p:\nldmxcsr 0xf0(%rsi)\n{}\n_e:\n",
        body.replace("; ", "\n")
    );
    testkit::assemble(&src)
        .unwrap_or_else(|e| panic!("{body}: {e}"))
        .func("p")
        .to_vec()
}

fn input(rng: &mut Rng) -> (Vec<u8>, Snap) {
    let mut data = vec![0u8; 0x1000];
    let mut snap = testkit::random_snap(rng, data.len() as u64);
    for k in 0..16 {
        snap.xmm[k] = xmm(rng);
    }
    for k in 0..4 {
        let v = xmm(rng);
        let o = 0x140 + 16 * k;
        data[o..o + 8].copy_from_slice(&v[0].to_le_bytes());
        data[o + 8..o + 16].copy_from_slice(&v[1].to_le_bytes());
    }
    let rc = rng.below(4) as u32;
    // FTZ with DAZ (as games set them; FTZ alone traps denormal inputs through FPCR.IDE on
    // the Mac, which qemu does not model: x86-emulator.md 10.15)
    let fz = rng.below(3) == 0;
    let mxcsr = 0x1f80 | rc << 13 | if fz { 0x8040 } else { 0 };
    data[0x1f0..0x1f4].copy_from_slice(&mxcsr.to_le_bytes());
    (data, snap)
}

#[test]
fn native_forms_match_the_interpreter() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    let n: u64 = std::env::var("NATIVE_FORMS_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(150);
    let mut failures = Vec::new();
    let only = std::env::var("NATIVE_FORMS_ONLY").ok();
    for (fi, f) in forms().iter().enumerate() {
        if only.as_ref().is_some_and(|o| !f.contains(o.as_str())) {
            continue;
        }
        let code = assemble(f);
        let mut rng = Rng(0x9e37_79b9 + fi as u64);
        for c in 0..n {
            let (data, snap) = input(&mut rng);
            let case = Case {
                name: f,
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default())
                .unwrap_or_else(|e| panic!("{f}: interp {e:?}"));
            for exact_de in [false, true] {
                let got = testkit::run_emulated(&case, Mode::Jit, lever(exact_de))
                    .unwrap_or_else(|e| panic!("{f}: jit {e:?}"));
                let d = testkit::diff(&want, &got, 0);
                if !d.is_empty() {
                    failures.push(format!(
                        "{f} case {c} exact_de {exact_de} mxcsr {:#x}:\n{d}",
                        u32::from_le_bytes(data[0x1f0..0x1f4].try_into().unwrap())
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures:\n{}",
        failures.len(),
        failures[..failures.len().min(8)].join("\n")
    );
}

/// Under the lever a loop of the forms (ordinary operands, nearest rounding) makes no helper
/// call; without it each form takes the helper (what the lever removes).
#[test]
fn native_forms_skip_the_helper() {
    vmmate_x86::jit::fault::install_guest_faults();
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let body = "mov $50,%r13d; 1: vcvtps2dq %xmm1,%xmm2; vcvtps2dq 0x40(%rsi),%ymm3; \
                dpps $0x7f,%xmm1,%xmm4; dppd $0x31,0x40(%rsi),%xmm5; vdpps $0xff,%ymm1,%ymm6,%ymm7; \
                phaddw %xmm1,%xmm8; phsubd 0x40(%rsi),%xmm8; phaddsw %xmm1,%xmm8; pabsw %xmm8,%xmm9; \
                pmulhrsw %xmm1,%xmm9; vphaddd %ymm9,%ymm8,%ymm10; vpabsb %ymm10,%ymm11; \
                vpmulhrsw 0x40(%rsi),%xmm11,%xmm12; dec %r13d; jnz 1b";
    let code = assemble(body);
    let w = testkit::window();
    let mut data = vec![0u8; 0x1000];
    data[0x1f0..0x1f4].copy_from_slice(&0x1f80u32.to_le_bytes());
    for k in 0..8 {
        let o = 0x140 + 4 * k;
        data[o..o + 4].copy_from_slice(&(0.25f32 + k as f32).to_bits().to_le_bytes());
    }
    let mut snap = Snap {
        rflags: 0x202,
        mxcsr: 0x1f80,
        ..Snap::default()
    };
    snap.gpr[6] = w.data + 0x100;
    snap.gpr[7] = w.data + 0x400;
    snap.gpr[4] = w.data + 0xe00;
    for k in 0..16 {
        snap.xmm[k] = [
            (1.5f32 + k as f32).to_bits() as u64 | (0.5f32.to_bits() as u64) << 32,
            (0.75f32).to_bits() as u64 | (2.0f32.to_bits() as u64) << 32,
        ];
    }
    let case = Case {
        name: "loop",
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let names = ["V.Cvtps2dq", "Dp(", "V.Dp(", "Vx(", "V.Vx("];
    let count = || -> u64 {
        helper_profile()
            .iter()
            .filter(|(k, _)| names.iter().any(|n| k.starts_with(n)))
            .map(|e| e.1)
            .sum()
    };
    let before = count();
    testkit::run_emulated(&case, Mode::Jit, lever(false)).expect("run");
    let on = count() - before;
    testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("run");
    let off = count() - before - on;
    assert_eq!(
        on,
        0,
        "helper calls under native_forms: {:?}",
        helper_profile()
    );
    // (the gate's levers pass may force the lever on in every Jit)
    if std::env::var_os("VMMATE_X86_LEVERS_FORCE").is_none() {
        assert!(off >= 50 * 13, "without the lever: {off} helper calls");
    }
}
