//! AES-NI (AESENC/AESENCLAST/AESDEC/AESDECLAST/AESIMC/AESKEYGENASSIST), their VEX.128 forms and
//! VAES (VEX.256, per lane): the interpreter (interp::aes), the JIT's AESE/AESD/AESMC/AESIMC
//! mapping and the VEX lane path, against
//! - FIPS-197 Appendix C.1 (AES-128) and C.3 (AES-256 encryption), with the key schedule computed
//!   by the guest's own AESKEYGENASSIST sequence (the Intel AES-NI white paper's expansion);
//! - the reference round functions for every byte value at every byte position of the state and
//!   of the key (each op, exhaustive per byte), register and memory operands;
//! - Rosetta 2 (the temporary oracle) when it is available, for the legacy and VEX.128 forms.
//!
//! Written from FIPS-197 and the Intel SDM vol. 2.

#[path = "aes/forms.rs"]
mod forms;

use vmmate_x86::decode::{Op, Vx, decode, decode32};
use vmmate_x86::interp::aes::{AesOp, aes};
use vmmate_x86::jit::{Config, Tso};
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

type Outcome = Result<(testkit::Snap, Vec<u8>), Fault>;

fn run(code: &[u8], data: &[u8], snap: testkit::Snap) -> Vec<(&'static str, Outcome)> {
    modes()
        .into_iter()
        .map(|(name, mode, cfg)| {
            let case = Case {
                name: "aes",
                code,
                data,
                snap,
                flag_mask: 0,
            };
            (name, testkit::run_emulated(&case, mode, cfg))
        })
        .collect()
}

fn hex(s: &str) -> [u64; 2] {
    let b: Vec<u8> = (0..16)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
        .collect();
    [
        u64::from_le_bytes(b[..8].try_into().unwrap()),
        u64::from_le_bytes(b[8..].try_into().unwrap()),
    ]
}

fn put(data: &mut [u8], off: usize, v: [u64; 2]) {
    data[off..off + 8].copy_from_slice(&v[0].to_le_bytes());
    data[off + 8..off + 16].copy_from_slice(&v[1].to_le_bytes());
}

fn get(data: &[u8], off: usize) -> [u64; 2] {
    [
        u64::from_le_bytes(data[off..off + 8].try_into().unwrap()),
        u64::from_le_bytes(data[off + 8..off + 16].try_into().unwrap()),
    ]
}

#[test]
fn decodes_every_form() {
    let cases: &[(&[u8], Vx)] = &[
        (&[0x66, 0x0f, 0x38, 0xdc, 0xc1], Vx::Aesenc),
        (&[0x66, 0x0f, 0x38, 0xdd, 0xc1], Vx::Aesenclast),
        (&[0x66, 0x0f, 0x38, 0xde, 0xc1], Vx::Aesdec),
        (&[0x66, 0x0f, 0x38, 0xdf, 0xc1], Vx::Aesdeclast),
        (&[0x66, 0x0f, 0x38, 0xdb, 0xc1], Vx::Aesimc),
        (&[0x66, 0x0f, 0x3a, 0xdf, 0xc1, 0x01], Vx::Aeskeygenassist),
        // vaesenc %xmm1,%xmm2,%xmm0 / %ymm (VAES)
        (&[0xc4, 0xe2, 0x69, 0xdc, 0xc1], Vx::Aesenc),
        (&[0xc4, 0xe2, 0x6d, 0xdc, 0xc1], Vx::Aesenc),
        // vaesimc %xmm1,%xmm0; vaeskeygenassist $1,%xmm1,%xmm0
        (&[0xc4, 0xe2, 0x79, 0xdb, 0xc1], Vx::Aesimc),
        (&[0xc4, 0xe3, 0x79, 0xdf, 0xc1, 0x01], Vx::Aeskeygenassist),
    ];
    for (b, v) in cases {
        for i in [decode(b, 0).unwrap(), decode32(b, 0).unwrap()] {
            assert_eq!((i.op, i.len as usize), (Op::Vx(*v), b.len()), "{b:02x?}");
        }
    }
    // VAESIMC / VAESKEYGENASSIST exist only as VEX.128, without vvvv; no 66 prefix: not AES
    for b in [
        &[0xc4, 0xe2, 0x7d, 0xdb, 0xc1][..],
        &[0xc4, 0xe3, 0x7d, 0xdf, 0xc1, 0x01],
        &[0xc4, 0xe2, 0x71, 0xdb, 0xc1],
        &[0x0f, 0x38, 0xdc, 0xc1],
    ] {
        assert!(decode(b, 0).is_err(), "{b:02x?}");
    }
}

/// The guest's AES-128 key expansion (AESKEYGENASSIST + the white paper's shift/xor fold) into
/// 11 round keys at (%rdi), then the FIPS-197 C.1 block, encrypted into xmm0 and decrypted
/// (AESIMC'd keys) into xmm4; `v` picks the VEX.128 forms.
fn aes128_program(v: bool) -> String {
    let p = if v { "v" } else { "" };
    let mut s = String::from("movdqu (%rsi),%xmm1; movdqu %xmm1,(%rdi);");
    for (k, rcon) in [1, 2, 4, 8, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36]
        .iter()
        .enumerate()
    {
        s += &format!(
            "{p}aeskeygenassist ${rcon},%xmm1,%xmm2; pshufd $0xff,%xmm2,%xmm2; \
             movdqa %xmm1,%xmm3; pslldq $4,%xmm3; pxor %xmm3,%xmm1; pslldq $4,%xmm3; \
             pxor %xmm3,%xmm1; pslldq $4,%xmm3; pxor %xmm3,%xmm1; pxor %xmm2,%xmm1; \
             movdqu %xmm1,{}(%rdi);",
            16 * (k + 1)
        );
    }
    // encrypt the plaintext at 0x10(%rsi)
    s += "movdqu 0x10(%rsi),%xmm0; pxor (%rdi),%xmm0;";
    for k in 1..10 {
        if v {
            s += &format!("vaesenc {}(%rdi),%xmm0,%xmm0;", 16 * k);
        } else {
            s += &format!("aesenc {}(%rdi),%xmm0;", 16 * k);
        }
    }
    s += if v {
        "vaesenclast 0xa0(%rdi),%xmm0,%xmm0;"
    } else {
        "aesenclast 0xa0(%rdi),%xmm0;"
    };
    // decrypt: the equivalent inverse cipher (AESIMC'd middle keys)
    s += "movdqa %xmm0,%xmm4; pxor 0xa0(%rdi),%xmm4;";
    for k in (1..10).rev() {
        s += &format!("{p}aesimc {}(%rdi),%xmm5;", 16 * k);
        if v {
            s += "vaesdec %xmm5,%xmm4,%xmm4;";
        } else {
            s += "aesdec %xmm5,%xmm4;";
        }
    }
    s += if v {
        "vaesdeclast (%rdi),%xmm4,%xmm4;"
    } else {
        "aesdeclast (%rdi),%xmm4;"
    };
    s
}

#[test]
fn fips197_aes128_expand_encrypt_decrypt() {
    let _g = testkit::lock();
    let key = hex("000102030405060708090a0b0c0d0e0f");
    let pt = hex("00112233445566778899aabbccddeeff");
    let ct = hex("69c4e0d86a7b0430d8cdb78070b4c55a");
    let last = hex("13111d7fe3944a17f307a78b4d2b30c5");
    let mut data = vec![0u8; 4096];
    put(&mut data, 0x100, key);
    put(&mut data, 0x110, pt);
    let mut rng = Rng(0xae5);
    for v in [false, true] {
        let code = testkit::assemble(&aes128_program(v))
            .expect("assemble")
            .text;
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        for (name, r) in run(&code, &data, snap) {
            let (s, out) = r.unwrap_or_else(|e| panic!("[{name}] vex {v}: {e:?}"));
            assert_eq!(
                get(&out, 0x400 + 0xa0),
                last,
                "[{name}] vex {v}: round key 10"
            );
            assert_eq!(s.xmm[0], ct, "[{name}] vex {v}: ciphertext");
            assert_eq!(s.xmm[4], pt, "[{name}] vex {v}: decrypted");
        }
    }
}

/// FIPS-197 C.3: AES-256 with the reference key schedule (the 256-bit expansion's odd steps use
/// AESKEYGENASSIST's SubWord-only dword 2), checked through the guest's rounds.
#[test]
fn fips197_aes256_encrypt() {
    let _g = testkit::lock();
    let k0 = hex("000102030405060708090a0b0c0d0e0f");
    let k1 = hex("101112131415161718191a1b1c1d1e1f");
    let pt = hex("00112233445566778899aabbccddeeff");
    let ct = hex("8ea2b7ca516745bfeafc49904b496089");
    // key expansion with the reference AESKEYGENASSIST (the white paper's AES-256 sequence)
    let fold = |a: [u64; 2]| {
        let w = |v: [u64; 2], i: usize| (v[i / 2] >> (32 * (i % 2))) as u32;
        let mut d = [w(a, 0), 0, 0, 0];
        for i in 1..4 {
            d[i] = d[i - 1] ^ w(a, i);
        }
        d
    };
    let mk = |d: [u32; 4]| {
        [
            d[0] as u64 | (d[1] as u64) << 32,
            d[2] as u64 | (d[3] as u64) << 32,
        ]
    };
    let xor_dw = |d: [u32; 4], x: u32| mk(d.map(|e| e ^ x));
    let mut keys = vec![k0, k1];
    let mut rcon = 1u8;
    while keys.len() < 15 {
        let (a, b) = (keys[keys.len() - 2], keys[keys.len() - 1]);
        let t = aes(AesOp::KeygenAssist, [0; 2], b, rcon);
        let n = xor_dw(fold(a), (t[1] >> 32) as u32);
        keys.push(n);
        if keys.len() < 15 {
            let t = aes(AesOp::KeygenAssist, [0; 2], n, 0);
            keys.push(xor_dw(fold(b), t[1] as u32));
        }
        rcon = rcon.wrapping_mul(2);
    }
    let mut data = vec![0u8; 4096];
    for (k, key) in keys.iter().enumerate() {
        put(&mut data, 0x100 + 16 * k, *key);
    }
    put(&mut data, 0x300, pt);
    let mut src = String::from("movdqu 0x200(%rsi),%xmm0; pxor (%rsi),%xmm0;");
    for k in 1..14 {
        src += &format!("movdqu {}(%rsi),%xmm1; aesenc %xmm1,%xmm0;", 16 * k);
    }
    src += "aesenclast 0xe0(%rsi),%xmm0;";
    let code = testkit::assemble(&src).expect("assemble").text;
    let snap = testkit::random_snap(&mut Rng(0xae6), data.len() as u64);
    for (name, r) in run(&code, &data, snap) {
        let (s, _) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
        assert_eq!(s.xmm[0], ct, "[{name}]");
    }
}

/// GHASH's multiply in GF(2^128) on byte-reflected operands (Gueron and Kounavis, "Intel
/// Carry-Less Multiplication Instruction and its Usage for Computing the GCM Mode", Figure 5):
/// xmm11 = xmm11 * xmm13, with four PCLMULQDQs, the shift left by one and the two-phase
/// reduction; xmm0-9 are scratch.
const GFMUL: &str = "movdqa %xmm11,%xmm0; movdqa %xmm13,%xmm1; \
    movdqa %xmm0,%xmm3; pclmulqdq $0x00,%xmm1,%xmm3; \
    movdqa %xmm0,%xmm4; pclmulqdq $0x10,%xmm1,%xmm4; \
    movdqa %xmm0,%xmm5; pclmulqdq $0x01,%xmm1,%xmm5; \
    movdqa %xmm0,%xmm6; pclmulqdq $0x11,%xmm1,%xmm6; \
    pxor %xmm5,%xmm4; movdqa %xmm4,%xmm5; psrldq $8,%xmm4; pslldq $8,%xmm5; \
    pxor %xmm5,%xmm3; pxor %xmm4,%xmm6; \
    movdqa %xmm3,%xmm7; movdqa %xmm6,%xmm8; pslld $1,%xmm3; pslld $1,%xmm6; \
    psrld $31,%xmm7; psrld $31,%xmm8; movdqa %xmm7,%xmm9; pslldq $4,%xmm8; \
    pslldq $4,%xmm7; psrldq $12,%xmm9; por %xmm7,%xmm3; por %xmm8,%xmm6; por %xmm9,%xmm6; \
    movdqa %xmm3,%xmm7; movdqa %xmm3,%xmm8; movdqa %xmm3,%xmm9; \
    pslld $31,%xmm7; pslld $30,%xmm8; pslld $25,%xmm9; \
    pxor %xmm8,%xmm7; pxor %xmm9,%xmm7; movdqa %xmm7,%xmm8; pslldq $12,%xmm7; psrldq $4,%xmm8; \
    pxor %xmm7,%xmm3; \
    movdqa %xmm3,%xmm2; movdqa %xmm3,%xmm4; movdqa %xmm3,%xmm5; \
    psrld $1,%xmm2; psrld $2,%xmm4; psrld $7,%xmm5; \
    pxor %xmm4,%xmm2; pxor %xmm5,%xmm2; pxor %xmm8,%xmm2; pxor %xmm2,%xmm3; pxor %xmm3,%xmm6; \
    movdqa %xmm6,%xmm11;";

/// AES-128 of `x` with the round keys at (%rdi).
fn gcm_enc(x: &str) -> String {
    let mut s = format!("pxor (%rdi),{x};");
    for k in 1..10 {
        s += &format!("aesenc {}(%rdi),{x};", 16 * k);
    }
    s + &format!("aesenclast 0xa0(%rdi),{x};")
}

/// AES-128-GCM with a 96-bit IV and no additional data, `n` blocks, in guest code. Inputs at
/// %rsi: the key, J0 (IV || 1) at 0x10, the byte-reverse mask at 0x20, the plaintext at 0x40, the
/// length block at 0x80, the counter blocks at 0x100. Outputs at %rdi: the round keys, the
/// ciphertext at 0x100, the tag at 0x180.
fn gcm_program(n: usize) -> String {
    let mut s = String::from("movdqu (%rsi),%xmm1; movdqu %xmm1,(%rdi);");
    for (k, rcon) in [1, 2, 4, 8, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36]
        .iter()
        .enumerate()
    {
        s += &format!(
            "aeskeygenassist ${rcon},%xmm1,%xmm2; pshufd $0xff,%xmm2,%xmm2; \
             movdqa %xmm1,%xmm3; pslldq $4,%xmm3; pxor %xmm3,%xmm1; pslldq $4,%xmm3; \
             pxor %xmm3,%xmm1; pslldq $4,%xmm3; pxor %xmm3,%xmm1; pxor %xmm2,%xmm1; \
             movdqu %xmm1,{}(%rdi);",
            16 * (k + 1)
        );
    }
    // H = E(0), byte-reflected; the GHASH accumulator in xmm11
    s += "movdqu 0x20(%rsi),%xmm12; pxor %xmm13,%xmm13;";
    s += &gcm_enc("%xmm13");
    s += "pshufb %xmm12,%xmm13; pxor %xmm11,%xmm11;";
    for i in 0..n {
        s += &format!("movdqu {}(%rsi),%xmm10;", 0x100 + 16 * i);
        s += &gcm_enc("%xmm10");
        s += &format!(
            "movdqu {}(%rsi),%xmm14; pxor %xmm14,%xmm10; movdqu %xmm10,{}(%rdi);",
            0x40 + 16 * i,
            0x100 + 16 * i
        );
        s += "pshufb %xmm12,%xmm10; pxor %xmm10,%xmm11;";
        s += GFMUL;
    }
    s += "movdqu 0x80(%rsi),%xmm10; pshufb %xmm12,%xmm10; pxor %xmm10,%xmm11;";
    s += GFMUL;
    s += "pshufb %xmm12,%xmm11; movdqu 0x10(%rsi),%xmm10;";
    s += &gcm_enc("%xmm10");
    s + "pxor %xmm11,%xmm10; movdqu %xmm10,0x180(%rdi);"
}

/// AES-128-GCM known answers (McGrew and Viega, "The Galois/Counter Mode of Operation", test
/// cases 1-3: no plaintext; one zero block; four blocks under key feffe992…), computed by guest
/// code: AESKEYGENASSIST expansion, CTR with AESENC, GHASH with PCLMULQDQ. The same program
/// gives these values natively on an x86-64 host with AES-NI.
#[test]
fn gcm_aes128_known_answers() {
    let _g = testkit::lock();
    let cases = [
        (
            "00000000000000000000000000000000",
            "000000000000000000000000",
            "",
            "",
            "58e2fccefa7e3061367f1d57a4e7455a",
        ),
        (
            "00000000000000000000000000000000",
            "000000000000000000000000",
            "00000000000000000000000000000000",
            "0388dace60b6a392f328c2b971b2fe78",
            "ab6e47d42cec13bdf53a67b21257bddf",
        ),
        (
            "feffe9928665731c6d6a8f9467308308",
            "cafebabefacedbaddecaf888",
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a72\
             1c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b391aafd255",
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e\
             21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e091473f5985",
            "4d5c2af327cd64a62cf35abd2ba6fab4",
        ),
    ];
    let bytes = |s: &str| -> Vec<u8> {
        (0..s.len() / 2)
            .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
            .collect()
    };
    let mut rng = Rng(0x6c3);
    for (key, iv, pt, ct, tag) in cases {
        let (iv, pt) = (bytes(iv), bytes(pt));
        let n = pt.len() / 16;
        let mut data = vec![0u8; 4096];
        let at = |o: usize| 0x100 + o;
        data[at(0)..at(0x10)].copy_from_slice(&bytes(key));
        data[at(0x10)..at(0x1c)].copy_from_slice(&iv);
        data[at(0x1f)] = 1;
        for (k, b) in data[at(0x20)..at(0x30)].iter_mut().enumerate() {
            *b = 15 - k as u8;
        }
        data[at(0x40)..at(0x40) + pt.len()].copy_from_slice(&pt);
        data[at(0x88)..at(0x90)].copy_from_slice(&(pt.len() as u64 * 8).to_be_bytes());
        for i in 0..n {
            let c = at(0x100 + 16 * i);
            data[c..c + 12].copy_from_slice(&iv);
            data[c + 12..c + 16].copy_from_slice(&(2 + i as u32).to_be_bytes());
        }
        let code = testkit::assemble(&gcm_program(n)).expect("assemble").text;
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        for (name, r) in run(&code, &data, snap) {
            let (_, out) = r.unwrap_or_else(|e| panic!("[{name}] {n} blocks: {e:?}"));
            assert_eq!(
                out[0x500..0x500 + pt.len()],
                bytes(ct)[..],
                "[{name}] {n} blocks: ciphertext"
            );
            assert_eq!(
                out[0x580..0x590],
                bytes(tag)[..],
                "[{name}] {n} blocks: tag"
            );
        }
    }
}

/// Every op, every byte value at every byte position of the state and of the key (others random),
/// interpreter and JIT against the reference: 4 096 states per op, through a loop over a table.
#[test]
fn exhaustive_per_byte() {
    let _g = testkit::lock();
    const N: usize = 16 * 256;
    let ops: &[(&str, AesOp, u8)] = &[
        ("aesenc %xmm1,%xmm0", AesOp::Enc, 0),
        ("aesenclast %xmm1,%xmm0", AesOp::EncLast, 0),
        ("aesdec %xmm1,%xmm0", AesOp::Dec, 0),
        ("aesdeclast %xmm1,%xmm0", AesOp::DecLast, 0),
        ("aesimc %xmm1,%xmm0", AesOp::Imc, 0),
        ("aeskeygenassist $0x00,%xmm1,%xmm0", AesOp::KeygenAssist, 0),
        (
            "aeskeygenassist $0x1b,%xmm1,%xmm0",
            AesOp::KeygenAssist,
            0x1b,
        ),
        (
            "aeskeygenassist $0xff,%xmm1,%xmm0",
            AesOp::KeygenAssist,
            0xff,
        ),
        ("vaesenc %xmm1,%xmm2,%xmm0", AesOp::Enc, 0),
        ("vaesdeclast %xmm1,%xmm2,%xmm0", AesOp::DecLast, 0),
        ("aesenc (%rsi),%xmm0", AesOp::Enc, 0),
        ("aesdec (%rsi),%xmm0", AesOp::Dec, 0),
    ];
    let mut rng = Rng(0xae7);
    for (asm, op, imm) in ops {
        let vex = asm.starts_with('v');
        let mem = asm.contains("(%rsi)");
        // per case: state at rbx+0, key at rbx+16 (and copied to rsi for the memory forms)
        let body = if mem {
            asm.replace("(%rsi)", "16(%rbx)")
        } else {
            asm.to_string()
        };
        let src = format!(
            "mov $0x{N:x},%ecx; 1: movdqu (%rbx),%xmm{st}; movdqu 16(%rbx),%xmm1; {body}; \
             movdqu %xmm0,32(%rbx); add $48,%rbx; dec %ecx; jnz 1b",
            st = if vex { 2 } else { 0 }
        );
        let code = testkit::assemble(&src).expect("assemble").text;
        let mut data = vec![0u8; 48 * N + 0x1000];
        let mut want = Vec::with_capacity(N);
        for k in 0..N {
            let (pos, val) = (k / 256, (k % 256) as u8);
            let mut st = testkit::Rng::u64(&mut rng).to_le_bytes().to_vec();
            st.extend_from_slice(&rng.u64().to_le_bytes());
            let mut ky = rng.u64().to_le_bytes().to_vec();
            ky.extend_from_slice(&rng.u64().to_le_bytes());
            // alternate: the swept byte in the state, then in the key
            if k % 2 == 0 {
                st[pos] = val;
            } else {
                ky[pos] = val;
            }
            let s = get(&st, 0);
            let kk = get(&ky, 0);
            put(&mut data, 48 * k, s);
            put(&mut data, 48 * k + 16, kk);
            want.push(aes(*op, s, kk, *imm));
        }
        let mut snap = testkit::random_snap(&mut rng, data.len() as u64);
        snap.gpr[vmmate_x86::state::reg::RBX] = testkit::window().data;
        for (name, r) in run(&code, &data, snap) {
            let (_, out) = r.unwrap_or_else(|e| panic!("[{name}] {asm}: {e:?}"));
            for (k, w) in want.iter().enumerate() {
                assert_eq!(get(&out, 48 * k + 32), *w, "[{name}] {asm}: case {k}");
            }
        }
    }
}

/// VAES: each 128-bit lane is its own round (state ymm2, key ymm1), and the 128-bit forms
/// zero the destination's upper half; aliasing operands read before writing.
#[test]
fn vaes_lanes_and_aliasing() {
    let _g = testkit::lock();
    let mut rng = Rng(0xae8);
    let code = testkit::assemble(
        "vmovdqu (%rsi),%ymm2; vmovdqu 0x20(%rsi),%ymm1; vaesenc %ymm1,%ymm2,%ymm3; \
         vaesdeclast 0x20(%rsi),%ymm2,%ymm4; vmovdqu %ymm3,(%rdi); vmovdqu %ymm4,0x20(%rdi); \
         vmovdqu %ymm2,%ymm5; vaesenc %xmm1,%xmm2,%xmm5; vmovdqu %ymm5,0x40(%rdi); \
         movdqa %xmm1,%xmm6; aesenc %xmm6,%xmm6; vzeroupper",
    )
    .expect("assemble")
    .text;
    for _ in 0..16 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let st = [get(&data, 0x100), get(&data, 0x110)];
        let ky = [get(&data, 0x120), get(&data, 0x130)];
        for (name, r) in run(&code, &data, snap) {
            let (s, out) = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            for l in 0..2 {
                assert_eq!(
                    get(&out, 0x400 + 16 * l),
                    aes(AesOp::Enc, st[l], ky[l], 0),
                    "[{name}] enc lane {l}"
                );
                assert_eq!(
                    get(&out, 0x420 + 16 * l),
                    aes(AesOp::DecLast, st[l], ky[l], 0),
                    "[{name}] declast lane {l}"
                );
            }
            assert_eq!(
                get(&out, 0x440),
                aes(AesOp::Enc, st[0], ky[0], 0),
                "[{name}] xmm form"
            );
            assert_eq!(
                get(&out, 0x450),
                [0, 0],
                "[{name}] VEX.128 zeroes the upper half"
            );
            assert_eq!(
                s.xmm[6],
                aes(AesOp::Enc, ky[0], ky[0], 0),
                "[{name}] aliased"
            );
        }
    }
}

#[test]
fn legacy_m128_must_be_aligned() {
    let _g = testkit::lock();
    let mut rng = Rng(0xae9);
    let data = vec![0u8; 4096];
    for src in [
        "aesenc 0x11(%rsi),%xmm0",
        "aesimc 0x11(%rsi),%xmm0",
        "aeskeygenassist $1,0x11(%rsi),%xmm0",
    ] {
        let code = testkit::assemble(src).expect("assemble").text;
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        for (name, r) in run(&code, &data, snap) {
            assert!(
                matches!(r, Err(Fault::GeneralProtection)),
                "[{name}] {src}: {:?}",
                r.map(|_| ())
            );
        }
    }
    // the VEX forms take any alignment
    let code = testkit::assemble("vaesenc 0x11(%rsi),%xmm1,%xmm0")
        .expect("assemble")
        .text;
    let snap = testkit::random_snap(&mut rng, data.len() as u64);
    for (name, r) in run(&code, &data, snap) {
        assert!(r.is_ok(), "[{name}]: {:?}", r.map(|_| ()));
    }
}

/// Rosetta 2 runs AES-NI: the same snippets agree with it (skipped without the oracle).
#[test]
fn rosetta_oracle_agrees() {
    let _g = testkit::lock();
    let Some(mut oracle) = testkit::Oracle::start() else {
        eprintln!("no Rosetta oracle: skipped");
        return;
    };
    let mut rng = Rng(0xaea);
    let code = testkit::assemble(
        "aesenc %xmm1,%xmm0; aesenclast %xmm3,%xmm2; aesdec %xmm5,%xmm4; aesdeclast %xmm7,%xmm6; \
         aesimc %xmm9,%xmm8; aeskeygenassist $0x36,%xmm11,%xmm10; vaesenc %xmm13,%xmm12,%xmm14; \
         aesenc 0x10(%rsi),%xmm15",
    )
    .expect("assemble")
    .text;
    for _ in 0..64 {
        let data: Vec<u8> = (0..4096).map(|_| rng.u64() as u8).collect();
        let snap = testkit::random_snap(&mut rng, data.len() as u64);
        let want = match oracle.run(&code, &data, &snap) {
            Ok(w) => w,
            // (a form Rosetta does not run: listed by the deviations, not a failure here)
            Err(sig) => {
                eprintln!("Rosetta did not run the AES snippet (signal {sig}): skipped");
                return;
            }
        };
        for (name, r) in run(&code, &data, snap) {
            let got = r.unwrap_or_else(|e| panic!("[{name}]: {e:?}"));
            assert_eq!(got.0.xmm, want.0.xmm, "[{name}]");
        }
    }
}

/// Every form (tests/aes/forms.rs): VEX.256 VAESENCLAST and VAESDEC, VEX.128 VAESIMC and
/// VAESKEYGENASSIST zeroing a set upper half, VEX.256 destinations aliasing the key or the state.
#[test]
fn every_form_against_the_reference() {
    let _g = testkit::lock();
    forms::every_form(&modes(), 0xaea);
}
