//! PCMPISTRI / VPCMPISTRI in generated code (x86-emulator.md 10.27): every imm8 on
//! string-like operands (small
//! alphabets, zero terminators anywhere, signed and unsigned extremes), from memory and
//! registers, against Rosetta (golden data `tests/golden/pcmpistri.txt`) in the interpreter
//! and the JIT, the JIT against the interpreter on many more operands, and the translated
//! forms without a helper call.

use std::sync::atomic::Ordering;
use vmmate_x86::Mode;
use vmmate_x86::jit::{Config, HELPER_PROFILE, helper_profile};
use vmmate_x86::state::{fl, reg};
use vmmate_x86::testkit::{self, Case, GoldenOracle, Rng, Snap};

/// RSI: operands (b at +0x00 and +0x40, a's at +0x10/+0x20/+0x30), RDI: ECX and EFLAGS after
/// each form (memory source, register source, VEX).
fn snippet(imm: u8) -> String {
    format!(
        "movdqu 0x10(%rsi),%xmm1; movdqu 0x20(%rsi),%xmm2; movdqu 0x30(%rsi),%xmm3; \
         movdqu 0x40(%rsi),%xmm4; \
         pcmpistri ${imm},(%rsi),%xmm1; mov %ecx,(%rdi); pushf; pop %rax; mov %eax,4(%rdi); \
         pcmpistri ${imm},%xmm4,%xmm2; mov %ecx,8(%rdi); pushf; pop %rax; mov %eax,12(%rdi); \
         vpcmpistri ${imm},%xmm3,%xmm4; mov %ecx,16(%rdi); pushf; pop %rax; mov %eax,20(%rdi); \
         xor %eax,%eax"
    )
}

/// imm8 values: every one with bit 7 clear (bit 7 is ignored).
fn imms() -> impl Iterator<Item = u8> {
    0..0x80u8
}

/// A string-like 16-byte operand: a small alphabet, signed/unsigned extremes, a zero element
/// somewhere (often) or none.
fn operand(rng: &mut Rng, words: bool) -> [u8; 16] {
    let mut v = [0u8; 16];
    let n = if words { 8 } else { 16 };
    let alpha: &[u16] = &[
        0x61, 0x62, 0x63, 0x41, 0x7a, 0x30, 0x39, 0x80, 0xff, 0x7f, 0x8000, 0xffff, 0x7fff, 0x0100,
    ];
    let small = rng.below(3) != 0;
    for k in 0..n {
        let e: u16 = if small {
            *rng.pick(alpha)
        } else {
            rng.u64() as u16
        };
        if words {
            v[2 * k..2 * k + 2].copy_from_slice(&e.to_le_bytes());
        } else {
            v[k] = e as u8 | (e >> 8) as u8;
        }
    }
    match rng.below(4) {
        0 => {}
        _ => {
            let k = rng.below(n as u64 + 1) as usize;
            if k < n {
                let w = if words { 2 } else { 1 };
                v[k * w..k * w + w].fill(0);
            }
        }
    }
    v
}

fn input(rng: &mut Rng, words: bool) -> Vec<u8> {
    let mut data = vec![0u8; 0x1000];
    // (each a-operand after its form's b: the memory form's a = 0x110, b = 0x100; the register
    // form's a = 0x120, b = 0x140; the VEX form's a = 0x140, b = 0x130)
    for (o, bo) in [
        (0x100usize, 0x100usize),
        (0x130, 0x130),
        (0x140, 0x130),
        (0x110, 0x100),
        (0x120, 0x140),
    ] {
        let mut v = operand(rng, words);
        // a sharing b's elements now and then (equal each, equal any hits)
        if o != bo && rng.below(3) == 0 {
            v = data[bo..bo + 16].try_into().unwrap();
            let k = rng.below(16) as usize;
            v[k] = rng.u64() as u8;
        } else if o != bo && rng.below(2) == 0 {
            // a piece of b from an even byte offset, cut short by a terminator: equal-ordered
            // (substring) hits at every position
            let b: [u8; 16] = data[bo..bo + 16].try_into().unwrap();
            let k = 2 * rng.below(8) as usize;
            let len = rng.below(17 - k as u64) as usize;
            v = [0; 16];
            v[..len].copy_from_slice(&b[k..k + len]);
        }
        data[o..o + 16].copy_from_slice(&v);
    }
    data
}

fn snap() -> Snap {
    let w = testkit::window();
    let mut s = Snap::default();
    s.gpr[reg::RSI] = w.data + 0x100;
    s.gpr[reg::RDI] = w.data + 0x400;
    s.gpr[reg::RSP] = w.data + 0xe00;
    s.gpr[reg::RCX] = 0x1234_5678_9abc_def0;
    s.rflags = 0x202;
    s.mxcsr = 0x1f80;
    s
}

fn codes() -> Vec<Vec<u8>> {
    let src: String = imms()
        .map(|imm| {
            format!(
                ".globl _f{imm}\n_f{imm}:\n{}\n",
                snippet(imm).replace("; ", "\n")
            )
        })
        .chain(std::iter::once(".globl _zz_end\n_zz_end:\n".to_string()))
        .collect();
    let obj = testkit::assemble(&src).expect("assemble");
    imms()
        .map(|imm| obj.func(&format!("f{imm}")).to_vec())
        .collect()
}

#[test]
fn pcmpistri_matches_rosetta() {
    let _g = testkit::lock();
    let Some(mut oracle) = GoldenOracle::start("pcmpistri") else {
        eprintln!("SKIP: x86 oracle not available");
        return;
    };
    let codes = codes();
    let snap = snap();
    let mut failures = Vec::new();
    for (k, imm) in imms().enumerate() {
        for seed in 1..=6u64 {
            let mut rng = Rng((seed * 131 + imm as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let data = input(&mut rng, imm & 1 != 0);
            let case = Case {
                name: "pcmpistri",
                code: &codes[k],
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = oracle.run(&codes[k], &data, &snap).expect("oracle");
            for (mname, mode) in [("interp", Mode::Interp), ("jit", Mode::Jit)] {
                let got = testkit::run_emulated(&case, mode, Config::default()).expect("run");
                let d = testkit::diff(&want, &got, fl::ARITH);
                if !d.is_empty() {
                    failures.push(format!("imm {imm:#x} seed {seed} [{mname}]:\n{d}"));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(6)].join("")
    );
}

#[test]
fn pcmpistri_jit_matches_interpreter() {
    let _g = testkit::lock();
    let codes = codes();
    let snap = snap();
    let mut failures = Vec::new();
    for (k, imm) in imms().enumerate() {
        for seed in 1..=60u64 {
            let mut rng = Rng((seed * 977 + imm as u64).wrapping_mul(0x2545_f491_4f6c_dd1d));
            let data = input(&mut rng, imm & 1 != 0);
            let case = Case {
                name: "pcmpistri",
                code: &codes[k],
                data: &data,
                snap,
                flag_mask: fl::ARITH,
            };
            let want = testkit::run_emulated(&case, Mode::Interp, Config::default()).expect("i");
            let got = testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
            let d = testkit::diff(&want, &got, fl::ARITH);
            if !d.is_empty() {
                failures.push(format!("imm {imm:#x} seed {seed}:\n{d}"));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures[..failures.len().min(6)].join("")
    );
}

#[test]
fn pcmpistri_skips_the_helper() {
    let _g = testkit::lock();
    let codes = codes();
    let snap = snap();
    HELPER_PROFILE.store(true, Ordering::SeqCst);
    let helpers = || -> u64 {
        helper_profile()
            .iter()
            .filter(|e| e.0.contains("Pcmpstr"))
            .map(|e| e.1)
            .sum()
    };
    for (k, imm) in imms().enumerate() {
        let before = helpers();
        let mut rng = Rng(imm as u64 + 1);
        let data = input(&mut rng, imm & 1 != 0);
        let case = Case {
            name: "pcmpistri",
            code: &codes[k],
            data: &data,
            snap,
            flag_mask: fl::ARITH,
        };
        testkit::run_emulated(&case, Mode::Jit, Config::default()).expect("jit");
        let calls = helpers() - before;
        assert_eq!(calls, 0, "imm {imm:#x}: {:?}", helper_profile());
    }
}
