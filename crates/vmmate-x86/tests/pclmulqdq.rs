//! PCLMULQDQ (66 0F 3A 44 /r ib) and VPCLMULQDQ (VEX.128 and VEX.256): a 32-bit CEF render
//! process executing `vpclmulqdq $0,%xmm2,%xmm5,%xmm5` (`c4 e3 51 44 ea 00`, CRC folding) raised
//! #UD and exited, leaving the window white (store-tier, 2026-11-03).
//! The interpreter computes the carry-less product, the JIT lowers it to PMULL/PMULL2 .1Q when
//! the host has FEAT_PMULL (every M-series chip; detected, not assumed: else the helper), and
//! CPUID leaf 1 reports ECX bit 1. Checked against a bit-by-bit reference and the product's
//! algebra, in the interpreter and the JIT, register and memory sources, every qword selector,
//! both VEX lengths, and the 32-bit decoder (the CRC-folding VEX form); the JIT differentially against
//! the interpreter over random inputs, with no helper call; a CRC-fold / GHASH loop timed in both.

use std::sync::atomic::Ordering;
use std::time::Instant;
use vmmate_x86::decode::{Op, Vx, decode, decode32};
use vmmate_x86::jit::{Config, HELPER_PROFILE, Tso, has_pmull, helper_profile};
use vmmate_x86::testkit::{self, Case, Rng};
use vmmate_x86::{Fault, Mode};

fn modes() -> Vec<(&'static str, Mode, Config)> {
    vec![
        ("interp", Mode::Interp, Config::default()),
        ("jit", Mode::Jit, Config::default()),
        (
            "jit-rcpc",
            Mode::Jit,
            Config {
                tso: Tso::Rcpc,
                ..Config::default()
            },
        ),
    ]
}

/// The textbook definition, one bit at a time.
fn reference(a: u64, b: u64) -> [u64; 2] {
    let mut r: u128 = 0;
    for i in 0..64 {
        if (b >> i) & 1 == 1 {
            r ^= (a as u128) << i;
        }
    }
    [r as u64, (r >> 64) as u64]
}

#[test]
fn reference_algebra() {
    // (x+1)(x+1) = x^2+1 over GF(2); x^63 * x^63 = x^126; a * 1 = a; a * 0 = 0
    assert_eq!(reference(3, 3), [5, 0]);
    assert_eq!(reference(1 << 63, 1 << 63), [0, 1 << 62]);
    assert_eq!(
        reference(0xdead_beef_0123_4567, 1),
        [0xdead_beef_0123_4567, 0]
    );
    assert_eq!(reference(u64::MAX, 0), [0, 0]);
    // all-ones squared: the even powers x^0..x^126
    assert_eq!(
        reference(u64::MAX, u64::MAX),
        [0x5555_5555_5555_5555, 0x5555_5555_5555_5555]
    );
}

#[test]
fn decodes_in_both_modes() {
    // 32-bit VEX form: vpclmulqdq $0,%xmm2,%xmm5,%xmm5
    let i = decode32(&[0xc4, 0xe3, 0x51, 0x44, 0xea, 0x00], 0).unwrap();
    assert_eq!((i.op, i.len), (Op::Vx(Vx::Pclmulqdq), 6));
    // pclmulqdq $0x11,%xmm1,%xmm0 (66 0F 3A 44 C1 11), 64- and 32-bit
    for i in [
        decode(&[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x11], 0).unwrap(),
        decode32(&[0x66, 0x0f, 0x3a, 0x44, 0xc1, 0x11], 0).unwrap(),
    ] {
        assert_eq!((i.op, i.len), (Op::Vx(Vx::Pclmulqdq), 6));
    }
    // without the 66 prefix it is not PCLMULQDQ
    assert!(decode(&[0x0f, 0x3a, 0x44, 0xc1, 0x11], 0).is_err());
}

type Outcome = Result<(testkit::Snap, Vec<u8>), Fault>;

fn run(code: &[u8], data: &[u8], snap: testkit::Snap) -> Vec<(&'static str, Outcome)> {
    modes()
        .into_iter()
        .map(|(name, mode, cfg)| {
            (
                name,
                testkit::run_emulated(
                    &Case {
                        name: "pclmulqdq",
                        code,
                        data,
                        snap,
                        flag_mask: 0,
                    },
                    mode,
                    cfg,
                ),
            )
        })
        .collect()
}

#[test]
fn legacy_and_vex128_match_the_reference() {
    let _g = testkit::lock();
    let mut rng = Rng(0x5c1);
    for imm in [0x00u8, 0x01, 0x10, 0x11, 0xff, 0xee] {
        let src = format!(
            "pclmulqdq ${imm},%xmm1,%xmm0; pclmulqdq ${imm},0x10(%rsi),%xmm2; \
             vpclmulqdq ${imm},%xmm5,%xmm6,%xmm7; vpclmulqdq ${imm},0x20(%rsi),%xmm8,%xmm9"
        );
        let code = testkit::assemble(&src).expect("assemble").text;
        for _ in 0..8 {
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let m = |off: usize| {
                let q = |o: usize| {
                    u64::from_le_bytes(data[0x100 + o..0x100 + o + 8].try_into().unwrap())
                };
                [q(off), q(off + 8)]
            };
            let pick = |d: [u64; 2], s: [u64; 2]| {
                reference(d[(imm & 1) as usize], s[((imm >> 4) & 1) as usize])
            };
            let x = snap.xmm;
            let want = [
                (0, pick(x[0], x[1])),
                (2, pick(x[2], m(0x10))),
                (7, pick(x[6], x[5])),
                (9, pick(x[8], m(0x20))),
            ];
            for (name, r) in run(&code, &data, snap) {
                let (s, _) = r.unwrap_or_else(|e| panic!("[{name}] imm {imm:#x}: {e:?}"));
                for (reg, v) in want {
                    assert_eq!(s.xmm[reg], v, "[{name}] imm {imm:#x} xmm{reg}");
                }
            }
        }
    }
}

#[test]
fn vex256_multiplies_each_lane() {
    let _g = testkit::lock();
    let mut rng = Rng(0x5c2);
    // YMM1/YMM2 from memory, the product of each 128-bit lane to (%rdi)
    let code = testkit::assemble(
        "vmovdqu (%rsi),%ymm1; vmovdqu 0x20(%rsi),%ymm2; vpclmulqdq $0x10,%ymm2,%ymm1,%ymm3; \
         vmovdqu %ymm3,(%rdi); vzeroupper",
    )
    .expect("assemble")
    .text;
    for _ in 0..8 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let q = |o: usize| u64::from_le_bytes(data[0x100 + o..0x100 + o + 8].try_into().unwrap());
        // lane L: qword 0 of YMM1's lane (imm bit 0 = 0) times qword 1 of YMM2's lane (bit 4 = 1)
        let want: Vec<u64> = (0..2)
            .flat_map(|l| reference(q(16 * l), q(0x20 + 16 * l + 8)))
            .collect();
        for (name, r) in run(&code, &data, snap) {
            let (_, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            let got: Vec<u64> = (0..4)
                .map(|k| {
                    u64::from_le_bytes(out[0x400 + 8 * k..0x400 + 8 * k + 8].try_into().unwrap())
                })
                .collect();
            assert_eq!(got, want, "[{name}]");
        }
    }
}

#[test]
fn legacy_m128_must_be_aligned() {
    let _g = testkit::lock();
    let code = testkit::assemble("pclmulqdq $0,0x11(%rsi),%xmm0")
        .expect("assemble")
        .text;
    let mut rng = Rng(0x5c3);
    let data = vec![0u8; 4096];
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    for (name, r) in run(&code, &data, snap) {
        assert!(
            matches!(r, Err(Fault::GeneralProtection)),
            "[{name}]: {:?}",
            r.map(|_| ())
        );
    }
}

fn pclmul_helper_calls() -> u64 {
    helper_profile()
        .iter()
        .filter(|(k, _)| k.contains("Pclmulqdq"))
        .map(|e| e.1)
        .sum()
}

/// Every form (legacy register and memory sources, the destination as its own source, VEX.128
/// three-operand, VEX.256 per lane) and every imm8 (the selector bits 0 and 4, the other bits
/// ignored): the JIT's result equals the interpreter's over random inputs, and the JIT makes no
/// helper call when the host has PMULL.
#[test]
fn jit_matches_the_interpreter_without_the_helper() {
    let _g = testkit::lock();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let mut rng = Rng(0x5c4);
    let mut imms: Vec<u8> = vec![0x00, 0x01, 0x10, 0x11];
    imms.extend((0..12).map(|_| rng.u64() as u8));
    let before = pclmul_helper_calls();
    for imm in imms {
        let src = format!(
            "mov $3,%ecx; 1: pclmulqdq ${imm},%xmm1,%xmm0; pclmulqdq ${imm},0x30(%rsi),%xmm2; \
             pclmulqdq ${imm},%xmm3,%xmm3; movdqa %xmm0,%xmm1; \
             vpclmulqdq ${imm},%xmm5,%xmm6,%xmm7; vpclmulqdq ${imm},0x41(%rsi),%xmm8,%xmm9; \
             vpclmulqdq ${imm},%xmm10,%xmm10,%xmm10; \
             vmovdqu 0x80(%rsi),%ymm11; vpclmulqdq ${imm},%ymm11,%ymm12,%ymm13; \
             vpclmulqdq ${imm},0xa0(%rsi),%ymm14,%ymm15; vmovdqu %ymm13,(%rdi); \
             vmovdqu %ymm15,0x20(%rdi); vzeroupper; dec %ecx; jnz 1b"
        );
        let code = testkit::assemble(&src).expect("assemble").text;
        for _ in 0..6 {
            let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
            let snap = testkit::random_snap(&mut rng, data.len() as u64);
            let case = Case {
                name: "pclmulqdq-diff",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default())
                .unwrap_or_else(|e| panic!("[interp] imm {imm:#x}: {e:?}"));
            for (name, mode, cfg) in modes().into_iter().skip(1) {
                let got = testkit::run_emulated(&case, mode, cfg)
                    .unwrap_or_else(|e| panic!("[{name}] imm {imm:#x}: {e:?}"));
                let d = testkit::diff(&want, &got, 0);
                assert!(d.is_empty(), "[{name}] imm {imm:#x}: {d}");
            }
        }
    }
    if has_pmull() {
        assert_eq!(
            pclmul_helper_calls(),
            before,
            "PCLMULQDQ took the helper: {:?}",
            helper_profile()
        );
    } else {
        eprintln!("no FEAT_PMULL on this host: PCLMULQDQ runs in the helper");
    }
}

/// A CRC32 folding loop (two products of the running value with the fold constants, xor the
/// next 16 bytes) and a GHASH-style 128x128 product (four products, Karatsuba-free), timed in
/// the interpreter and the JIT; the two agree. `cargo test --test pclmulqdq -- --nocapture`
/// prints the times.
#[test]
fn crc_fold_and_ghash_interp_vs_jit() {
    let _g = testkit::lock();
    const ITERS: u32 = 20_000;
    let code = testkit::assemble(&format!(
        "movdqu (%rsi),%xmm0; movdqu 0x10(%rsi),%xmm7; movdqu 0x20(%rsi),%xmm8; mov ${ITERS},%ecx; \
         1: movdqa %xmm0,%xmm1; pclmulqdq $0x00,%xmm7,%xmm0; pclmulqdq $0x11,%xmm7,%xmm1; \
         pxor %xmm1,%xmm0; mov %ecx,%eax; and $0xff0,%eax; movdqu 0x100(%rsi,%rax),%xmm2; \
         pxor %xmm2,%xmm0; \
         movdqa %xmm0,%xmm3; movdqa %xmm0,%xmm4; movdqa %xmm0,%xmm5; movdqa %xmm0,%xmm6; \
         pclmulqdq $0x00,%xmm8,%xmm3; pclmulqdq $0x01,%xmm8,%xmm4; pclmulqdq $0x10,%xmm8,%xmm5; \
         pclmulqdq $0x11,%xmm8,%xmm6; pxor %xmm5,%xmm4; pxor %xmm4,%xmm3; pxor %xmm6,%xmm3; \
         pxor %xmm3,%xmm0; dec %ecx; jnz 1b; movdqu %xmm0,(%rdi)"
    ))
    .expect("assemble")
    .text;
    let mut rng = Rng(0x5c5);
    let data: Vec<u8> = (0..8192).map(|_| rng.u64() as u8).collect();
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    let case = Case {
        name: "crc-fold",
        code: &code,
        data: &data,
        snap,
        flag_mask: 0,
    };
    let mut outs = Vec::new();
    for (name, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
        let t = Instant::now();
        let r = testkit::run_emulated(&case, mode, Config::default())
            .unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
        let ns = t.elapsed().as_nanos() as f64 / ITERS as f64;
        eprintln!("pclmulqdq crc-fold+ghash [{name}]: {ns:.1} ns/iteration (6 products)");
        outs.push(r);
    }
    let d = testkit::diff(&outs[0], &outs[1], 0);
    assert!(d.is_empty(), "interp vs jit: {d}");
}

/// VEX.128 VPCLMULQDQ zeroes the destination's bits 255:128 (VEX.128 rule), in the interpreter
/// and the JIT: YMM7 starts all ones and is stored whole, without VZEROUPPER.
#[test]
fn vex128_zeroes_the_upper_half() {
    let _g = testkit::lock();
    let code = testkit::assemble(
        "vpcmpeqd %ymm7,%ymm7,%ymm7; vpclmulqdq $0x11,%xmm5,%xmm6,%xmm7; vmovdqu %ymm7,(%rdi)",
    )
    .expect("assemble")
    .text;
    let mut rng = Rng(0x5c6);
    for _ in 0..4 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let want = reference(snap.xmm[6][1], snap.xmm[5][1]);
        for (name, r) in run(&code, &data, snap) {
            let (_, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            let q = |k: usize| {
                u64::from_le_bytes(out[0x400 + 8 * k..0x400 + 8 * k + 8].try_into().unwrap())
            };
            assert_eq!([q(0), q(1)], want, "[{name}] low half");
            assert_eq!([q(2), q(3)], [0, 0], "[{name}] bits 255:128");
        }
    }
}
