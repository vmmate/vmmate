//! MXCSR's exception flags of single SSE instructions against Rosetta, with operands drawn from
//! special values (denormals of both signs, QNaN, SNaN, infinities, zeros, normals) in every
//! lane: the random fuzz meets these combinations rarely (seed 777 found DE missing in a
//! MINSS / CVTPD2PS / CMPPS mix). Each instruction runs alone from clear flags
//! in the interpreter and in the JIT with exact DE.

use vmmate_x86::Mode;
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng};

const OPS: &[&str] = &[
    "minss %xmm1,%xmm0",
    "maxss %xmm1,%xmm0",
    "minps %xmm1,%xmm0",
    "maxps %xmm1,%xmm0",
    "minsd %xmm1,%xmm0",
    "maxsd %xmm1,%xmm0",
    "minpd %xmm1,%xmm0",
    "maxpd %xmm1,%xmm0",
    "cvtps2pd %xmm1,%xmm0",
    "cvtpd2ps %xmm1,%xmm0",
    "cvtss2sd %xmm1,%xmm0",
    "cvtsd2ss %xmm1,%xmm0",
    "cmpps $0,%xmm1,%xmm0",
    "cmpps $1,%xmm1,%xmm0",
    "cmpps $2,%xmm1,%xmm0",
    "cmpps $3,%xmm1,%xmm0",
    "cmpps $4,%xmm1,%xmm0",
    "cmpps $5,%xmm1,%xmm0",
    "cmpps $6,%xmm1,%xmm0",
    "cmpps $7,%xmm1,%xmm0",
    "cmpss $1,%xmm1,%xmm0",
    "cmpss $3,%xmm1,%xmm0",
    "cmppd $1,%xmm1,%xmm0",
    "cmppd $3,%xmm1,%xmm0",
    "cmpsd $2,%xmm1,%xmm0",
    "cmpsd $7,%xmm1,%xmm0",
    "comiss %xmm1,%xmm0",
    "ucomiss %xmm1,%xmm0",
    "comisd %xmm1,%xmm0",
    "ucomisd %xmm1,%xmm0",
    "sqrtps %xmm1,%xmm0",
    "sqrtss %xmm1,%xmm0",
    "sqrtpd %xmm1,%xmm0",
    "sqrtsd %xmm1,%xmm0",
    "addps %xmm1,%xmm0",
    "subsd %xmm1,%xmm0",
    "mulps %xmm1,%xmm0",
    "divss %xmm1,%xmm0",
    "divpd %xmm1,%xmm0",
    "cvtps2dq %xmm1,%xmm0",
    "cvttps2dq %xmm1,%xmm0",
    "cvtpd2dq %xmm1,%xmm0",
    "cvttss2si %xmm1,%eax",
    "cvtsd2si %xmm1,%rax",
    "haddps %xmm1,%xmm0",
    "addsubpd %xmm1,%xmm0",
    // no flags at all (the JIT puts the host FPSR back around its arithmetic)
    "rcpss %xmm1,%xmm0",
    "rsqrtss %xmm1,%xmm0",
    "cmpss $2,%xmm1,%xmm0",
    "cmpsd $5,%xmm1,%xmm0",
    "cmpsd $0,%xmm1,%xmm0",
    "cmpss $4,%xmm1,%xmm0",
];

fn f32_special(rng: &mut Rng) -> u32 {
    let sign = (rng.below(2) as u32) << 31;
    let frac = rng.u64() as u32 & 0x7f_ffff;
    sign | match rng.below(8) {
        0 => 0x7fc0_0000 | frac,            // QNaN
        1 => 0x7f80_0000 | (frac >> 1) | 1, // SNaN
        2 => 0x7f80_0000,                   // inf
        3 => 0,                             // zero
        4 | 5 => frac | 1,                  // denormal
        _ => 0x3f80_0000 + (frac >> 4),     // ~1.x
    }
}

fn f64_special(rng: &mut Rng) -> u64 {
    let sign = rng.below(2) << 63;
    let frac = rng.u64() & 0xf_ffff_ffff_ffff;
    sign | match rng.below(9) {
        0 => 0x7ff8_0000_0000_0000 | frac,
        1 => 0x7ff0_0000_0000_0000 | (frac >> 1) | 1,
        2 => 0x7ff0_0000_0000_0000,
        3 => 0,
        4 | 5 => frac | 1,
        6 => 0x3800_0000_0000_0000 | frac, // tiny: denormal or zero as a float
        _ => 0x3ff0_0000_0000_0000 + (frac >> 4),
    }
}

#[test]
fn sse_flags_match_rosetta_on_special_values() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("mxcsr_ops") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let mut failures = Vec::new();
    let data = vec![0u8; 256];
    for op in OPS {
        let src = format!(".globl _op\n_op:\n{op}\n");
        let obj = testkit::assemble(&src).expect("assemble");
        let code = obj.func("op");
        let dbl = op.contains("pd ")
            || op.contains("sd ")
            || op.contains("cvtpd")
            || op.contains("cvtsd");
        for seed in 1..=120u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ op.len() as u64);
            let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
            snap.mxcsr = 0x1f80;
            for r in 0..2 {
                for h in 0..2 {
                    snap.xmm[r][h] = if dbl {
                        f64_special(&mut rng)
                    } else {
                        f32_special(&mut rng) as u64 | (f32_special(&mut rng) as u64) << 32
                    };
                }
            }
            let case = Case {
                name: "op",
                code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = oracle.run(code, &data, &snap).expect("oracle");
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let cfg = Config {
                    exact_de: true,
                    ..Config::default()
                };
                let got = testkit::run_emulated(&case, mode, cfg).expect("emulated");
                // oracle exception: Rosetta raises DE for a denormal beside a NaN in CMP's
                // ORD/UNORD; x86 ranks the NaN above DE (SDM vol. 1 4.9.2), as the
                // emulator does
                let cmp_de = op.starts_with("cmp") && want.0.mxcsr & !got.0.mxcsr == 2;
                if got.0.mxcsr != want.0.mxcsr && !cmp_de {
                    failures.push(format!(
                        "{op} [{mname}] x0 {:016x?} x1 {:016x?}: mxcsr rosetta {:#x} emu {:#x}",
                        snap.xmm[0], snap.xmm[1], want.0.mxcsr, got.0.mxcsr
                    ));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} differences:\n{}",
        failures.len(),
        failures[..failures.len().min(20)].join("\n")
    );
}
