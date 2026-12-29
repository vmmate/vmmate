//! Every AES-NI, VEX.128 and VAES form against the reference rounds (interp::aes) in the given
//! modes: legacy register and memory operands; VEX.256 VAESENC, VAESENCLAST, VAESDEC and
//! VAESDECLAST per 128-bit lane; VEX.128 VAESENC, VAESIMC and VAESKEYGENASSIST into a register
//! whose upper half was set, which they zero; a VEX.256 destination that is also the key and one
//! that is also the state. Shared by tests/aes.rs and tests/aes_no_feat.rs (the JIT without
//! FEAT_AES).

use vmmate_x86::Mode;
use vmmate_x86::interp::aes::{AesOp, aes};
use vmmate_x86::jit::Config;
use vmmate_x86::testkit::{self, Case, Rng};

const PROGRAM: &str = "vmovdqu (%rsi),%ymm2; vmovdqu 0x20(%rsi),%ymm1; \
    movdqa %xmm2,%xmm0; aesenc %xmm1,%xmm0; movdqu %xmm0,0x00(%rdi); \
    movdqa %xmm2,%xmm0; aesenclast 0x20(%rsi),%xmm0; movdqu %xmm0,0x10(%rdi); \
    movdqa %xmm2,%xmm0; aesdec %xmm1,%xmm0; movdqu %xmm0,0x20(%rdi); \
    movdqa %xmm2,%xmm0; aesdeclast 0x20(%rsi),%xmm0; movdqu %xmm0,0x30(%rdi); \
    aesimc %xmm2,%xmm0; movdqu %xmm0,0x40(%rdi); \
    aeskeygenassist $0x1b,%xmm2,%xmm0; movdqu %xmm0,0x50(%rdi); \
    vaesenc %ymm1,%ymm2,%ymm3; vmovdqu %ymm3,0x60(%rdi); \
    vaesenclast %ymm1,%ymm2,%ymm3; vmovdqu %ymm3,0x80(%rdi); \
    vaesdec %ymm1,%ymm2,%ymm3; vmovdqu %ymm3,0xa0(%rdi); \
    vaesdeclast 0x20(%rsi),%ymm2,%ymm3; vmovdqu %ymm3,0xc0(%rdi); \
    vmovdqu %ymm1,%ymm4; vaesenc %xmm1,%xmm2,%xmm4; vmovdqu %ymm4,0xe0(%rdi); \
    vmovdqu %ymm1,%ymm4; vaesimc %xmm2,%xmm4; vmovdqu %ymm4,0x100(%rdi); \
    vmovdqu %ymm1,%ymm4; vaeskeygenassist $0x36,%xmm2,%xmm4; vmovdqu %ymm4,0x120(%rdi); \
    vmovdqu %ymm1,%ymm5; vaesenclast %ymm5,%ymm2,%ymm5; vmovdqu %ymm5,0x140(%rdi); \
    vmovdqu %ymm2,%ymm6; vaesdec %ymm1,%ymm6,%ymm6; vmovdqu %ymm6,0x160(%rdi); \
    vzeroupper";

fn get(data: &[u8], off: usize) -> [u64; 2] {
    [
        u64::from_le_bytes(data[off..off + 8].try_into().unwrap()),
        u64::from_le_bytes(data[off + 8..off + 16].try_into().unwrap()),
    ]
}

/// Run [`PROGRAM`] on 16 random states and keys in each mode and check every stored result.
pub fn every_form(modes: &[(&str, Mode, Config)], seed: u64) {
    let code = testkit::assemble(PROGRAM).expect("assemble").text;
    let mut rng = Rng(seed);
    for _ in 0..16 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let st = [get(&data, 0x100), get(&data, 0x110)];
        let ky = [get(&data, 0x120), get(&data, 0x130)];
        // AESIMC and AESKEYGENASSIST read their one source (xmm2: the state's low lane)
        let one = |op, imm| aes(op, st[0], st[0], imm);
        for (name, mode, cfg) in modes {
            let case = Case {
                name: "aes-forms",
                code: &code,
                data: &data,
                snap,
                flag_mask: 0,
            };
            let (_, out) = testkit::run_emulated(&case, *mode, *cfg)
                .unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            let at = |off: usize| get(&out, 0x400 + off);
            let legacy = [
                (0x00, AesOp::Enc, "aesenc"),
                (0x10, AesOp::EncLast, "aesenclast m128"),
                (0x20, AesOp::Dec, "aesdec"),
                (0x30, AesOp::DecLast, "aesdeclast m128"),
            ];
            for (off, op, what) in legacy {
                assert_eq!(at(off), aes(op, st[0], ky[0], 0), "[{name}] {what}");
            }
            assert_eq!(at(0x40), one(AesOp::Imc, 0), "[{name}] aesimc");
            assert_eq!(
                at(0x50),
                one(AesOp::KeygenAssist, 0x1b),
                "[{name}] aeskeygenassist"
            );
            let lanes = [
                (0x60, AesOp::Enc, "vaesenc ymm"),
                (0x80, AesOp::EncLast, "vaesenclast ymm"),
                (0xa0, AesOp::Dec, "vaesdec ymm"),
                (0xc0, AesOp::DecLast, "vaesdeclast ymm, m256"),
                (0x140, AesOp::EncLast, "vaesenclast ymm, destination = key"),
                (0x160, AesOp::Dec, "vaesdec ymm, destination = state"),
            ];
            for (off, op, what) in lanes {
                for l in 0..2 {
                    assert_eq!(
                        at(off + 16 * l),
                        aes(op, st[l], ky[l], 0),
                        "[{name}] {what}: lane {l}"
                    );
                }
            }
            let vex128 = [
                (0xe0, aes(AesOp::Enc, st[0], ky[0], 0), "vaesenc xmm"),
                (0x100, one(AesOp::Imc, 0), "vaesimc"),
                (0x120, one(AesOp::KeygenAssist, 0x36), "vaeskeygenassist"),
            ];
            for (off, want, what) in vex128 {
                assert_eq!(at(off), want, "[{name}] {what}");
                assert_eq!(
                    at(off + 16),
                    [0, 0],
                    "[{name}] {what} zeroes the upper half"
                );
            }
        }
    }
}
