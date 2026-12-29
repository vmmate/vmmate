// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! ARMv8 kernels (FEAT_AES, FEAT_PMULL, FEAT_SHA1, FEAT_SHA256, FEAT_SHA512, FEAT_DIT: all present on
//! every Apple Silicon core), as inline asm for both the aarch64 and the ARM64EC face. Kernels that
//! build for ARM64EC name only v0-v15 (ARM64EC reserves v16-v31); aes_ctr32_8, which also uses
//! v16-v30, builds for the aarch64 face only. Written from the Arm ARM's instruction descriptions and
//! FIPS 180-4 / FIPS 197 / SP 800-38D.

use core::arch::asm;

/// PSTATE.DIT (bit 24 of the DIT register), as 0 or 1.
#[inline]
pub fn dit_get() -> u64 {
    let v: u64;
    // SAFETY: reading DIT (S3_3_C4_C2_5) is allowed at EL0 with FEAT_DIT.
    unsafe { asm!("mrs {}, s3_3_c4_c2_5", out(reg) v, options(nomem, nostack, preserves_flags)) };
    (v >> 24) & 1
}

#[inline]
pub fn dit_set(on: u64) {
    let v = (on & 1) << 24;
    // SAFETY: writing DIT is allowed at EL0 with FEAT_DIT; it changes timing only.
    unsafe { asm!("msr s3_3_c4_c2_5, {}", in(reg) v, options(nomem, nostack, preserves_flags)) };
}

/// SHA-1 on `blocks` (a multiple of 64 bytes).
pub fn sha1(s: &mut [u32; 5], blocks: &[u8]) {
    let n = blocks.len() / 64;
    if n == 0 {
        return;
    }
    // SAFETY: reads n*64 bytes of `blocks`, reads/writes the 5 state words; v0-v15 only.
    unsafe { sha1_k(s.as_mut_ptr(), blocks.as_ptr(), n) }
}

#[target_feature(enable = "sha2")]
unsafe fn sha1_k(s: *mut u32, mut p: *const u8, mut n: usize) {
    let k: [u32; 4] = [0x5a82_7999, 0x6ed9_eba1, 0x8f1b_bcdc, 0xca62_c1d6];
    // SAFETY: as the caller.
    unsafe {
        asm!(
            "ld1 {{v0.4s}}, [{s}]",
            "ldr s1, [{s}, #16]",
            "ld4r {{v12.4s, v13.4s, v14.4s, v15.4s}}, [{k}]",
            "2:",
            "ld1 {{v4.16b, v5.16b, v6.16b, v7.16b}}, [{p}], #64",
            "rev32 v4.16b, v4.16b",
            "rev32 v5.16b, v5.16b",
            "rev32 v6.16b, v6.16b",
            "rev32 v7.16b, v7.16b",
            "mov v8.16b, v0.16b",
            "mov v9.16b, v1.16b",
            // 20 groups of 4 rounds. e alternates between s1 and s3.
            // g0..g4: c / K0
            "add v10.4s, v4.4s, v12.4s", "sha1su0 v4.4s, v5.4s, v6.4s", "sha1h s3, s0", "sha1c q0, s1, v10.4s", "sha1su1 v4.4s, v7.4s",
            "add v10.4s, v5.4s, v12.4s", "sha1su0 v5.4s, v6.4s, v7.4s", "sha1h s1, s0", "sha1c q0, s3, v10.4s", "sha1su1 v5.4s, v4.4s",
            "add v10.4s, v6.4s, v12.4s", "sha1su0 v6.4s, v7.4s, v4.4s", "sha1h s3, s0", "sha1c q0, s1, v10.4s", "sha1su1 v6.4s, v5.4s",
            "add v10.4s, v7.4s, v12.4s", "sha1su0 v7.4s, v4.4s, v5.4s", "sha1h s1, s0", "sha1c q0, s3, v10.4s", "sha1su1 v7.4s, v6.4s",
            "add v10.4s, v4.4s, v12.4s", "sha1su0 v4.4s, v5.4s, v6.4s", "sha1h s3, s0", "sha1c q0, s1, v10.4s", "sha1su1 v4.4s, v7.4s",
            // g5..g9: p / K1
            "add v10.4s, v5.4s, v13.4s", "sha1su0 v5.4s, v6.4s, v7.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s", "sha1su1 v5.4s, v4.4s",
            "add v10.4s, v6.4s, v13.4s", "sha1su0 v6.4s, v7.4s, v4.4s", "sha1h s3, s0", "sha1p q0, s1, v10.4s", "sha1su1 v6.4s, v5.4s",
            "add v10.4s, v7.4s, v13.4s", "sha1su0 v7.4s, v4.4s, v5.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s", "sha1su1 v7.4s, v6.4s",
            "add v10.4s, v4.4s, v13.4s", "sha1su0 v4.4s, v5.4s, v6.4s", "sha1h s3, s0", "sha1p q0, s1, v10.4s", "sha1su1 v4.4s, v7.4s",
            "add v10.4s, v5.4s, v13.4s", "sha1su0 v5.4s, v6.4s, v7.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s", "sha1su1 v5.4s, v4.4s",
            // g10..g14: m / K2
            "add v10.4s, v6.4s, v14.4s", "sha1su0 v6.4s, v7.4s, v4.4s", "sha1h s3, s0", "sha1m q0, s1, v10.4s", "sha1su1 v6.4s, v5.4s",
            "add v10.4s, v7.4s, v14.4s", "sha1su0 v7.4s, v4.4s, v5.4s", "sha1h s1, s0", "sha1m q0, s3, v10.4s", "sha1su1 v7.4s, v6.4s",
            "add v10.4s, v4.4s, v14.4s", "sha1su0 v4.4s, v5.4s, v6.4s", "sha1h s3, s0", "sha1m q0, s1, v10.4s", "sha1su1 v4.4s, v7.4s",
            "add v10.4s, v5.4s, v14.4s", "sha1su0 v5.4s, v6.4s, v7.4s", "sha1h s1, s0", "sha1m q0, s3, v10.4s", "sha1su1 v5.4s, v4.4s",
            "add v10.4s, v6.4s, v14.4s", "sha1su0 v6.4s, v7.4s, v4.4s", "sha1h s3, s0", "sha1m q0, s1, v10.4s", "sha1su1 v6.4s, v5.4s",
            // g15: p / K3, last schedule update
            "add v10.4s, v7.4s, v15.4s", "sha1su0 v7.4s, v4.4s, v5.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s", "sha1su1 v7.4s, v6.4s",
            // g16..g19: p / K3, no schedule
            "add v10.4s, v4.4s, v15.4s", "sha1h s3, s0", "sha1p q0, s1, v10.4s",
            "add v10.4s, v5.4s, v15.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s",
            "add v10.4s, v6.4s, v15.4s", "sha1h s3, s0", "sha1p q0, s1, v10.4s",
            "add v10.4s, v7.4s, v15.4s", "sha1h s1, s0", "sha1p q0, s3, v10.4s",
            "add v0.4s, v0.4s, v8.4s",
            "add v1.4s, v1.4s, v9.4s",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.4s}}, [{s}]",
            "str s1, [{s}, #16]",
            // no state, schedule or message words left in vector registers
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v3.16b, #0", "movi v4.16b, #0", "movi v5.16b, #0", "movi v6.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0",
            s = in(reg) s,
            k = in(reg) k.as_ptr(),
            p = inout(reg) p,
            n = inout(reg) n,
            out("v0") _, out("v1") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
            out("v8") _, out("v9") _, out("v10") _, out("v12") _, out("v13") _, out("v14") _, out("v15") _,
            options(nostack),
        );
    }
    let _ = (p, n);
}

/// SHA-256 on `blocks` (a multiple of 64 bytes).
pub fn sha256(s: &mut [u32; 8], blocks: &[u8]) {
    let n = blocks.len() / 64;
    if n == 0 {
        return;
    }
    // SAFETY: reads n*64 bytes and the K table, reads/writes the 8 state words; v0-v15 only.
    unsafe { sha256_k(s.as_mut_ptr(), blocks.as_ptr(), n) }
}

macro_rules! sha256_group {
    // one group of 4 rounds on message register $w; with schedule update ($a $b $c = next regs)
    (upd $w:literal, $a:literal, $b:literal, $c:literal) => {
        concat!(
            "ld1 {{v10.4s}}, [x9], #16\n",
            "add v11.4s, v",
            $w,
            ".4s, v10.4s\n",
            "sha256su0 v",
            $w,
            ".4s, v",
            $a,
            ".4s\n",
            "mov v2.16b, v0.16b\n",
            "sha256h q0, q1, v11.4s\n",
            "sha256h2 q1, q2, v11.4s\n",
            "sha256su1 v",
            $w,
            ".4s, v",
            $b,
            ".4s, v",
            $c,
            ".4s\n",
        )
    };
    (last $w:literal) => {
        concat!(
            "ld1 {{v10.4s}}, [x9], #16\n",
            "add v11.4s, v",
            $w,
            ".4s, v10.4s\n",
            "mov v2.16b, v0.16b\n",
            "sha256h q0, q1, v11.4s\n",
            "sha256h2 q1, q2, v11.4s\n",
        )
    };
}

#[target_feature(enable = "sha2")]
unsafe fn sha256_k(s: *mut u32, mut p: *const u8, mut n: usize) {
    // SAFETY: as the caller.
    unsafe {
        asm!(
            "ld1 {{v0.4s, v1.4s}}, [{s}]",
            "2:",
            "ld1 {{v4.16b, v5.16b, v6.16b, v7.16b}}, [{p}], #64",
            "rev32 v4.16b, v4.16b",
            "rev32 v5.16b, v5.16b",
            "rev32 v6.16b, v6.16b",
            "rev32 v7.16b, v7.16b",
            "mov v8.16b, v0.16b",
            "mov v9.16b, v1.16b",
            "mov x9, {k}",
            sha256_group!(upd "4", "5", "6", "7"),
            sha256_group!(upd "5", "6", "7", "4"),
            sha256_group!(upd "6", "7", "4", "5"),
            sha256_group!(upd "7", "4", "5", "6"),
            sha256_group!(upd "4", "5", "6", "7"),
            sha256_group!(upd "5", "6", "7", "4"),
            sha256_group!(upd "6", "7", "4", "5"),
            sha256_group!(upd "7", "4", "5", "6"),
            sha256_group!(upd "4", "5", "6", "7"),
            sha256_group!(upd "5", "6", "7", "4"),
            sha256_group!(upd "6", "7", "4", "5"),
            sha256_group!(upd "7", "4", "5", "6"),
            sha256_group!(last "4"),
            sha256_group!(last "5"),
            sha256_group!(last "6"),
            sha256_group!(last "7"),
            "add v0.4s, v0.4s, v8.4s",
            "add v1.4s, v1.4s, v9.4s",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.4s, v1.4s}}, [{s}]",
            // no state, schedule or message words left in vector registers
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v2.16b, #0", "movi v4.16b, #0", "movi v5.16b, #0", "movi v6.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0", "movi v11.16b, #0",
            s = in(reg) s,
            k = in(reg) crate::hash::K256.as_ptr(),
            p = inout(reg) p,
            n = inout(reg) n,
            out("x9") _,
            out("v0") _, out("v1") _, out("v2") _, out("v4") _, out("v5") _, out("v6") _, out("v7") _,
            out("v8") _, out("v9") _, out("v10") _, out("v11") _,
            options(nostack),
        );
    }
    let _ = (p, n);
}

/// SHA-512 (and SHA-384) on `blocks` (a multiple of 128 bytes).
pub fn sha512(s: &mut [u64; 8], blocks: &[u8]) {
    let n = blocks.len() / 128;
    if n == 0 {
        return;
    }
    // SAFETY: reads n*128 bytes and the K table, reads/writes the 8 state words; v0-v15 only.
    unsafe { sha512_k(s.as_mut_ptr(), blocks.as_ptr(), n) }
}

// Two rounds. State registers i0..i4 rotate through v0..v4 (see the order below); message
// registers in0..in4 are v8..v15. v5-v7 are temporaries; the round-constant pair goes to v5 first.
macro_rules! sha512_dround {
    ($i0:literal, $i1:literal, $i2:literal, $i3:literal, $i4:literal; upd $in0:literal, $in1:literal, $in2:literal, $in3:literal, $in4:literal) => {
        concat!(
            "ld1 {{v5.2d}}, [x9], #16\n",
            "add v5.2d, v5.2d, v",
            $in0,
            ".2d\n",
            "ext v6.16b, v",
            $i2,
            ".16b, v",
            $i3,
            ".16b, #8\n",
            "ext v5.16b, v5.16b, v5.16b, #8\n",
            "ext v7.16b, v",
            $i1,
            ".16b, v",
            $i2,
            ".16b, #8\n",
            "add v",
            $i3,
            ".2d, v",
            $i3,
            ".2d, v5.2d\n",
            "ext v5.16b, v",
            $in3,
            ".16b, v",
            $in4,
            ".16b, #8\n",
            "sha512su0 v",
            $in0,
            ".2d, v",
            $in1,
            ".2d\n",
            "sha512h q",
            $i3,
            ", q6, v7.2d\n",
            "sha512su1 v",
            $in0,
            ".2d, v",
            $in2,
            ".2d, v5.2d\n",
            "add v",
            $i4,
            ".2d, v",
            $i1,
            ".2d, v",
            $i3,
            ".2d\n",
            "sha512h2 q",
            $i3,
            ", q",
            $i1,
            ", v",
            $i0,
            ".2d\n",
        )
    };
    ($i0:literal, $i1:literal, $i2:literal, $i3:literal, $i4:literal; last $in0:literal) => {
        concat!(
            "ld1 {{v5.2d}}, [x9], #16\n",
            "add v5.2d, v5.2d, v",
            $in0,
            ".2d\n",
            "ext v6.16b, v",
            $i2,
            ".16b, v",
            $i3,
            ".16b, #8\n",
            "ext v5.16b, v5.16b, v5.16b, #8\n",
            "ext v7.16b, v",
            $i1,
            ".16b, v",
            $i2,
            ".16b, #8\n",
            "add v",
            $i3,
            ".2d, v",
            $i3,
            ".2d, v5.2d\n",
            "sha512h q",
            $i3,
            ", q6, v7.2d\n",
            "add v",
            $i4,
            ".2d, v",
            $i1,
            ".2d, v",
            $i3,
            ".2d\n",
            "sha512h2 q",
            $i3,
            ", q",
            $i1,
            ", v",
            $i0,
            ".2d\n",
        )
    };
}

// The five state-register orders, repeating every 5 double rounds.
macro_rules! sha512_r0 { ($($t:tt)*) => { sha512_dround!("0", "1", "2", "3", "4"; $($t)*) }; }
macro_rules! sha512_r1 { ($($t:tt)*) => { sha512_dround!("3", "0", "4", "2", "1"; $($t)*) }; }
macro_rules! sha512_r2 { ($($t:tt)*) => { sha512_dround!("2", "3", "1", "4", "0"; $($t)*) }; }
macro_rules! sha512_r3 { ($($t:tt)*) => { sha512_dround!("4", "2", "0", "1", "3"; $($t)*) }; }
macro_rules! sha512_r4 { ($($t:tt)*) => { sha512_dround!("1", "4", "3", "0", "2"; $($t)*) }; }

#[target_feature(enable = "sha3")]
unsafe fn sha512_k(s: *mut u64, mut p: *const u8, mut n: usize) {
    // Message register for double round k: in0 = M[k], in1 = M[k+1], in2 = M[k+7], in3 = M[k+4],
    // in4 = M[k+5] (indices mod 8, M[i] = v(8+i)).
    // SAFETY: as the caller.
    unsafe {
        asm!(
            "ld1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{s}]",
            "2:",
            "ld1 {{v8.16b, v9.16b, v10.16b, v11.16b}}, [{p}], #64",
            "ld1 {{v12.16b, v13.16b, v14.16b, v15.16b}}, [{p}], #64",
            "rev64 v8.16b, v8.16b",
            "rev64 v9.16b, v9.16b",
            "rev64 v10.16b, v10.16b",
            "rev64 v11.16b, v11.16b",
            "rev64 v12.16b, v12.16b",
            "rev64 v13.16b, v13.16b",
            "rev64 v14.16b, v14.16b",
            "rev64 v15.16b, v15.16b",
            "mov x9, {k}",
            // double rounds 0..31 with schedule updates
            sha512_r0!(upd "8", "9", "15", "12", "13"),
            sha512_r1!(upd "9", "10", "8", "13", "14"),
            sha512_r2!(upd "10", "11", "9", "14", "15"),
            sha512_r3!(upd "11", "12", "10", "15", "8"),
            sha512_r4!(upd "12", "13", "11", "8", "9"),
            sha512_r0!(upd "13", "14", "12", "9", "10"),
            sha512_r1!(upd "14", "15", "13", "10", "11"),
            sha512_r2!(upd "15", "8", "14", "11", "12"),
            sha512_r3!(upd "8", "9", "15", "12", "13"),
            sha512_r4!(upd "9", "10", "8", "13", "14"),
            sha512_r0!(upd "10", "11", "9", "14", "15"),
            sha512_r1!(upd "11", "12", "10", "15", "8"),
            sha512_r2!(upd "12", "13", "11", "8", "9"),
            sha512_r3!(upd "13", "14", "12", "9", "10"),
            sha512_r4!(upd "14", "15", "13", "10", "11"),
            sha512_r0!(upd "15", "8", "14", "11", "12"),
            sha512_r1!(upd "8", "9", "15", "12", "13"),
            sha512_r2!(upd "9", "10", "8", "13", "14"),
            sha512_r3!(upd "10", "11", "9", "14", "15"),
            sha512_r4!(upd "11", "12", "10", "15", "8"),
            sha512_r0!(upd "12", "13", "11", "8", "9"),
            sha512_r1!(upd "13", "14", "12", "9", "10"),
            sha512_r2!(upd "14", "15", "13", "10", "11"),
            sha512_r3!(upd "15", "8", "14", "11", "12"),
            sha512_r4!(upd "8", "9", "15", "12", "13"),
            sha512_r0!(upd "9", "10", "8", "13", "14"),
            sha512_r1!(upd "10", "11", "9", "14", "15"),
            sha512_r2!(upd "11", "12", "10", "15", "8"),
            sha512_r3!(upd "12", "13", "11", "8", "9"),
            sha512_r4!(upd "13", "14", "12", "9", "10"),
            sha512_r0!(upd "14", "15", "13", "10", "11"),
            sha512_r1!(upd "15", "8", "14", "11", "12"),
            // double rounds 32..39
            sha512_r2!(last "8"),
            sha512_r3!(last "9"),
            sha512_r4!(last "10"),
            sha512_r0!(last "11"),
            sha512_r1!(last "12"),
            sha512_r2!(last "13"),
            sha512_r3!(last "14"),
            sha512_r4!(last "15"),
            // 40 double rounds = 8 full rotations: the state is back in v0..v3
            "ld1 {{v5.2d, v6.2d}}, [{s}]",
            "add v0.2d, v0.2d, v5.2d",
            "add v1.2d, v1.2d, v6.2d",
            "ldr q5, [{s}, #32]",
            "ldr q6, [{s}, #48]",
            "add v2.2d, v2.2d, v5.2d",
            "add v3.2d, v3.2d, v6.2d",
            "st1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{s}]",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            // no state, schedule or message words left in vector registers
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0", "movi v4.16b, #0", "movi v5.16b, #0", "movi v6.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0", "movi v11.16b, #0", "movi v12.16b, #0", "movi v13.16b, #0", "movi v14.16b, #0", "movi v15.16b, #0",
            s = in(reg) s,
            k = in(reg) crate::hash::K512.as_ptr(),
            p = inout(reg) p,
            n = inout(reg) n,
            out("x9") _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _,
            out("v14") _, out("v15") _,
            options(nostack),
        );
    }
    let _ = (p, n);
}

/// AES forward cipher on 4 blocks in place. `rk` holds rounds+1 round keys.
#[target_feature(enable = "aes")]
pub unsafe fn aes_enc4(rk: *const u8, rounds: usize, b: *mut u8) {
    // SAFETY: the caller passes (rounds+1)*16 key bytes and 64 block bytes.
    unsafe {
        asm!(
            "ld1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{b}]",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "sub {r}, {r}, #1",
            "2:",
            "aese v0.16b, v4.16b", "aesmc v0.16b, v0.16b",
            "aese v1.16b, v4.16b", "aesmc v1.16b, v1.16b",
            "aese v2.16b, v4.16b", "aesmc v2.16b, v2.16b",
            "aese v3.16b, v4.16b", "aesmc v3.16b, v3.16b",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "subs {r}, {r}, #1",
            "b.ne 2b",
            "ld1 {{v5.16b}}, [{rk}]",
            "aese v0.16b, v4.16b", "eor v0.16b, v0.16b, v5.16b",
            "aese v1.16b, v4.16b", "eor v1.16b, v1.16b, v5.16b",
            "aese v2.16b, v4.16b", "eor v2.16b, v2.16b, v5.16b",
            "aese v3.16b, v4.16b", "eor v3.16b, v3.16b, v5.16b",
            "st1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{b}]",
            "movi v4.16b, #0", "movi v5.16b, #0",
            b = in(reg) b,
            rk = inout(reg) rk => _,
            r = inout(reg) rounds => _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
            options(nostack),
        );
    }
}

/// AES forward cipher on 1 block in place.
#[target_feature(enable = "aes")]
pub unsafe fn aes_enc1(rk: *const u8, rounds: usize, b: *mut u8) {
    // SAFETY: the caller passes (rounds+1)*16 key bytes and 16 block bytes.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{b}]",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "sub {r}, {r}, #1",
            "2:",
            "aese v0.16b, v4.16b", "aesmc v0.16b, v0.16b",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "subs {r}, {r}, #1",
            "b.ne 2b",
            "ld1 {{v5.16b}}, [{rk}]",
            "aese v0.16b, v4.16b", "eor v0.16b, v0.16b, v5.16b",
            "st1 {{v0.16b}}, [{b}]",
            "movi v4.16b, #0", "movi v5.16b, #0",
            b = in(reg) b,
            rk = inout(reg) rk => _,
            r = inout(reg) rounds => _,
            out("v0") _, out("v4") _, out("v5") _,
            options(nostack),
        );
    }
}

/// AES equivalent inverse cipher on 4 blocks in place; `dk` = decryption round keys.
#[target_feature(enable = "aes")]
pub unsafe fn aes_dec4(dk: *const u8, rounds: usize, b: *mut u8) {
    // SAFETY: as aes_enc4.
    unsafe {
        asm!(
            "ld1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{b}]",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "sub {r}, {r}, #1",
            "2:",
            "aesd v0.16b, v4.16b", "aesimc v0.16b, v0.16b",
            "aesd v1.16b, v4.16b", "aesimc v1.16b, v1.16b",
            "aesd v2.16b, v4.16b", "aesimc v2.16b, v2.16b",
            "aesd v3.16b, v4.16b", "aesimc v3.16b, v3.16b",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "subs {r}, {r}, #1",
            "b.ne 2b",
            "ld1 {{v5.16b}}, [{rk}]",
            "aesd v0.16b, v4.16b", "eor v0.16b, v0.16b, v5.16b",
            "aesd v1.16b, v4.16b", "eor v1.16b, v1.16b, v5.16b",
            "aesd v2.16b, v4.16b", "eor v2.16b, v2.16b, v5.16b",
            "aesd v3.16b, v4.16b", "eor v3.16b, v3.16b, v5.16b",
            "st1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{b}]",
            "movi v4.16b, #0", "movi v5.16b, #0",
            b = in(reg) b,
            rk = inout(reg) dk => _,
            r = inout(reg) rounds => _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _,
            options(nostack),
        );
    }
}

/// AES equivalent inverse cipher on 1 block in place.
#[target_feature(enable = "aes")]
pub unsafe fn aes_dec1(dk: *const u8, rounds: usize, b: *mut u8) {
    // SAFETY: as aes_enc1.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{b}]",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "sub {r}, {r}, #1",
            "2:",
            "aesd v0.16b, v4.16b", "aesimc v0.16b, v0.16b",
            "ld1 {{v4.16b}}, [{rk}], #16",
            "subs {r}, {r}, #1",
            "b.ne 2b",
            "ld1 {{v5.16b}}, [{rk}]",
            "aesd v0.16b, v4.16b", "eor v0.16b, v0.16b, v5.16b",
            "st1 {{v0.16b}}, [{b}]",
            "movi v4.16b, #0", "movi v5.16b, #0",
            b = in(reg) b,
            rk = inout(reg) dk => _,
            r = inout(reg) rounds => _,
            out("v0") _, out("v4") _, out("v5") _,
            options(nostack),
        );
    }
}

/// SubWord(w) (the S-box on each byte) through AESE with a zero round key: on a state whose four
/// columns are equal, ShiftRows is the identity, so lane 0 is SubBytes of the word. Constant time
/// (no table).
#[target_feature(enable = "aes")]
pub unsafe fn sub_word(w: u32) -> u32 {
    let r: u32;
    // SAFETY: register-only computation.
    unsafe {
        asm!(
            "dup v0.4s, {w:w}",
            "movi v1.16b, #0",
            "aese v0.16b, v1.16b",
            "umov {r:w}, v0.s[0]",
            "movi v0.16b, #0",
            w = in(reg) w,
            r = out(reg) r,
            out("v0") _, out("v1") _,
            options(nomem, nostack),
        );
    }
    r
}

/// InvMixColumns of one round key in place (decryption key schedule).
#[target_feature(enable = "aes")]
pub unsafe fn inv_mix(k: *mut u8) {
    // SAFETY: 16 bytes at k.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{k}]",
            "aesimc v0.16b, v0.16b",
            "st1 {{v0.16b}}, [{k}]",
            "movi v0.16b, #0",
            k = in(reg) k,
            out("v0") _,
            options(nostack),
        );
    }
}

/// GHASH (SP 800-38D): `x = (x ^ block) * H` for every 16-byte block of `data`. `x` and `h` are
/// kept bit-reflected per byte (RBIT), so PMULL multiplies polynomials in natural order and the
/// reduction is by x^128 = x^7 + x^2 + x + 1 (0x87), in two steps.
#[target_feature(enable = "aes")]
pub unsafe fn ghash(x: *mut u8, h: *const u8, data: *const u8, nblocks: usize) {
    if nblocks == 0 {
        return;
    }
    // SAFETY: 16 bytes at x and h, nblocks*16 at data.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{x}]",
            "ld1 {{v1.16b}}, [{h}]",
            "movi v2.16b, #0",
            "mov {t}, #0x87",
            "dup v3.2d, {t}",
            "2:",
            "ld1 {{v4.16b}}, [{d}], #16",
            "rbit v4.16b, v4.16b",
            "eor v0.16b, v0.16b, v4.16b",
            "pmull v5.1q, v0.1d, v1.1d",
            "pmull2 v6.1q, v0.2d, v1.2d",
            "ext v7.16b, v0.16b, v0.16b, #8",
            "pmull v8.1q, v7.1d, v1.1d",
            "pmull2 v9.1q, v7.2d, v1.2d",
            "eor v8.16b, v8.16b, v9.16b",
            "ext v9.16b, v2.16b, v8.16b, #8",
            "eor v5.16b, v5.16b, v9.16b",
            "ext v9.16b, v8.16b, v2.16b, #8",
            "eor v6.16b, v6.16b, v9.16b",
            "pmull2 v9.1q, v6.2d, v3.2d",
            "ext v10.16b, v9.16b, v2.16b, #8",
            "eor v6.16b, v6.16b, v10.16b",
            "ext v10.16b, v2.16b, v9.16b, #8",
            "eor v5.16b, v5.16b, v10.16b",
            "pmull v9.1q, v6.1d, v3.1d",
            "eor v0.16b, v5.16b, v9.16b",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.16b}}, [{x}]",
            "movi v1.16b, #0", "movi v4.16b, #0", "movi v5.16b, #0", "movi v6.16b, #0",
            // the state and H-derived products too
            "movi v0.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0",
            x = in(reg) x,
            h = in(reg) h,
            d = inout(reg) data => _,
            n = inout(reg) nblocks => _,
            t = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _,
            options(nostack),
        );
    }
}

/// RBIT on each byte of a 16-byte value (into/out of the GHASH domain).
#[target_feature(enable = "aes")]
pub unsafe fn rbit16(p: *mut u8) {
    // SAFETY: 16 bytes at p.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{p}]",
            "rbit v0.16b, v0.16b",
            "st1 {{v0.16b}}, [{p}]",
            "movi v0.16b, #0",
            p = in(reg) p,
            out("v0") _,
            options(nostack),
        );
    }
}

/// One block's unreduced product with H^k into lo (v7) / hi (v8) / mid (v9); data in `$d`, H^k in `$h`.
macro_rules! ghash_mul_acc {
    ($d:literal, $h:literal) => {
        concat!(
            "pmull v14.1q, v",
            $d,
            ".1d, v",
            $h,
            ".1d\n",
            "eor v7.16b, v7.16b, v14.16b\n",
            "pmull2 v14.1q, v",
            $d,
            ".2d, v",
            $h,
            ".2d\n",
            "eor v8.16b, v8.16b, v14.16b\n",
            "ext v15.16b, v",
            $d,
            ".16b, v",
            $d,
            ".16b, #8\n",
            "pmull v14.1q, v15.1d, v",
            $h,
            ".1d\n",
            "eor v9.16b, v9.16b, v14.16b\n",
            "pmull2 v14.1q, v15.2d, v",
            $h,
            ".2d\n",
            "eor v9.16b, v9.16b, v14.16b\n",
        )
    };
}

/// GHASH over groups of four blocks with one reduction per group (aggregated reduction:
/// X' = (X ^ b0) H^4 ^ b1 H^3 ^ b2 H^2 ^ b3 H). `htab` holds H, H^2, H^3, H^4 (bit-reflected per
/// byte, as [`ghash`]'s x and h); `ngroups` groups of 64 bytes.
#[target_feature(enable = "aes")]
pub unsafe fn ghash4(x: *mut u8, htab: *const u8, data: *const u8, ngroups: usize) {
    if ngroups == 0 {
        return;
    }
    // SAFETY: 16 bytes at x, 64 at htab, ngroups*64 at data; v0-v15 only.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{x}]",
            "ld1 {{v1.16b, v2.16b, v3.16b, v4.16b}}, [{h}]",
            "mov {t}, #0x87",
            "dup v5.2d, {t}",
            "movi v6.16b, #0",
            "2:",
            "ld1 {{v10.16b, v11.16b, v12.16b, v13.16b}}, [{d}], #64",
            "rbit v10.16b, v10.16b",
            "rbit v11.16b, v11.16b",
            "rbit v12.16b, v12.16b",
            "rbit v13.16b, v13.16b",
            "movi v7.16b, #0",
            "movi v8.16b, #0",
            "movi v9.16b, #0",
            // the blocks that do not depend on X first, so only the last product waits for the
            // previous group's reduction
            ghash_mul_acc!("11", "3"),
            ghash_mul_acc!("12", "2"),
            ghash_mul_acc!("13", "1"),
            "eor v10.16b, v10.16b, v0.16b",
            ghash_mul_acc!("10", "4"),
            // fold the middle term, then reduce hi:lo by x^128 = 0x87 in two steps
            "ext v14.16b, v6.16b, v9.16b, #8",
            "eor v7.16b, v7.16b, v14.16b",
            "ext v14.16b, v9.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v14.16b",
            "pmull2 v14.1q, v8.2d, v5.2d",
            "ext v15.16b, v14.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v15.16b",
            "ext v15.16b, v6.16b, v14.16b, #8",
            "eor v7.16b, v7.16b, v15.16b",
            "pmull v14.1q, v8.1d, v5.1d",
            "eor v0.16b, v7.16b, v14.16b",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.16b}}, [{x}]",
            "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0", "movi v4.16b, #0",
            "movi v10.16b, #0", "movi v11.16b, #0", "movi v12.16b, #0", "movi v13.16b, #0",
            // the state and H-derived products too
            "movi v0.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v14.16b, #0", "movi v15.16b, #0",
            x = in(reg) x,
            h = in(reg) htab,
            d = inout(reg) data => _,
            n = inout(reg) ngroups => _,
            t = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _,
            out("v14") _, out("v15") _,
            options(nostack),
        );
    }
}

/// GHASH as [`ghash8`] (eight blocks per reduction) in v0-v15 only, for the ARM64EC face: the eight H
/// powers are reloaded from `htab` in two sets of four per group (eight L1 loads per 128 bytes) and the
/// data comes four blocks at a time; the seven X-independent products go first (BC3 r8: ARM64EC's
/// AES-GCM 1 MB was 0.79x Wine with [`ghash4`]). `ngroups` groups of 128 bytes.
#[target_feature(enable = "aes")]
pub unsafe fn ghash8_lean(x: *mut u8, htab: &[u8; 128], data: *const u8, ngroups: usize) {
    if ngroups == 0 {
        return;
    }
    // SAFETY: 16 bytes at x, htab is 128 bytes, ngroups*128 at data; v0-v15 only.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{x}]",
            "mov {t}, #0x87",
            "dup v5.2d, {t}",
            "movi v6.16b, #0",
            "2:",
            // blocks 4-7 with H^4, H^3, H^2, H (v1 = H .. v4 = H^4)
            "ld1 {{v1.16b, v2.16b, v3.16b, v4.16b}}, [{h}]",
            "ldp q10, q11, [{d}, #64]",
            "ldp q12, q13, [{d}, #96]",
            "rbit v10.16b, v10.16b", "rbit v11.16b, v11.16b", "rbit v12.16b, v12.16b", "rbit v13.16b, v13.16b",
            "movi v7.16b, #0",
            "movi v8.16b, #0",
            "movi v9.16b, #0",
            ghash_mul_acc!("10", "4"),
            ghash_mul_acc!("11", "3"),
            ghash_mul_acc!("12", "2"),
            ghash_mul_acc!("13", "1"),
            // blocks 1-3 with H^7, H^6, H^5, then block 0 (with X) with H^8 (v1 = H^5 .. v4 = H^8)
            "ldp q1, q2, [{h}, #64]",
            "ldp q3, q4, [{h}, #96]",
            "ldp q10, q11, [{d}]",
            "ldp q12, q13, [{d}, #32]",
            "add {d}, {d}, #128",
            "rbit v10.16b, v10.16b", "rbit v11.16b, v11.16b", "rbit v12.16b, v12.16b", "rbit v13.16b, v13.16b",
            ghash_mul_acc!("11", "3"),
            ghash_mul_acc!("12", "2"),
            ghash_mul_acc!("13", "1"),
            "eor v10.16b, v10.16b, v0.16b",
            ghash_mul_acc!("10", "4"),
            // fold the middle term, then reduce hi:lo by x^128 = 0x87 in two steps (as ghash4)
            "ext v14.16b, v6.16b, v9.16b, #8",
            "eor v7.16b, v7.16b, v14.16b",
            "ext v14.16b, v9.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v14.16b",
            "pmull2 v14.1q, v8.2d, v5.2d",
            "ext v15.16b, v14.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v15.16b",
            "ext v15.16b, v6.16b, v14.16b, #8",
            "eor v7.16b, v7.16b, v15.16b",
            "pmull v14.1q, v8.1d, v5.1d",
            "eor v0.16b, v7.16b, v14.16b",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.16b}}, [{x}]",
            // the state, H powers, data and products
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0", "movi v4.16b, #0",
            "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0", "movi v11.16b, #0",
            "movi v12.16b, #0", "movi v13.16b, #0", "movi v14.16b, #0", "movi v15.16b, #0",
            x = in(reg) x,
            h = in(reg) htab.as_ptr(),
            d = inout(reg) data => _,
            n = inout(reg) ngroups => _,
            t = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _,
            out("v14") _, out("v15") _,
            options(nostack),
        );
    }
}

/// GHASH over groups of eight blocks with one reduction per group (aggregated reduction:
/// X' = (X ^ b0) H^8 ^ b1 H^7 ^ ... ^ b7 H), with H..H^8 held in v16-v23 for the call. `htab` holds
/// H, H^2, ..., H^8 (128 bytes, bit-reflected per byte, as [`ghash4`]'s); `ngroups` groups of 128 bytes.
/// The aarch64 face only: ARM64EC code may not use v16-v31, so the ARM64EC face runs [`ghash8_lean`]
/// (BC3 r7: AES-GCM 1 MB was 0.89x Wine on aarch64, GHASH the slower of its two passes).
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "aes")]
pub unsafe fn ghash8(x: *mut u8, htab: &[u8; 128], data: *const u8, ngroups: usize) {
    if ngroups == 0 {
        return;
    }
    // SAFETY: 16 bytes at x, htab is 128 bytes, ngroups*128 at data.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{x}]",
            "ld1 {{v16.16b, v17.16b, v18.16b, v19.16b}}, [{h}], #64",
            "ld1 {{v20.16b, v21.16b, v22.16b, v23.16b}}, [{h}]",
            "mov {t}, #0x87",
            "dup v5.2d, {t}",
            "movi v6.16b, #0",
            "2:",
            "ld1 {{v24.16b, v25.16b, v26.16b, v27.16b}}, [{d}], #64",
            "ld1 {{v28.16b, v29.16b, v30.16b, v31.16b}}, [{d}], #64",
            "rbit v24.16b, v24.16b", "rbit v25.16b, v25.16b", "rbit v26.16b, v26.16b", "rbit v27.16b, v27.16b",
            "rbit v28.16b, v28.16b", "rbit v29.16b, v29.16b", "rbit v30.16b, v30.16b", "rbit v31.16b, v31.16b",
            "movi v7.16b, #0",
            "movi v8.16b, #0",
            "movi v9.16b, #0",
            // X-independent products first (as ghash4)
            ghash_mul_acc!("25", "22"),
            ghash_mul_acc!("26", "21"),
            ghash_mul_acc!("27", "20"),
            ghash_mul_acc!("28", "19"),
            ghash_mul_acc!("29", "18"),
            ghash_mul_acc!("30", "17"),
            ghash_mul_acc!("31", "16"),
            "eor v24.16b, v24.16b, v0.16b",
            ghash_mul_acc!("24", "23"),
            // fold the middle term, then reduce hi:lo by x^128 = 0x87 in two steps (as ghash4)
            "ext v14.16b, v6.16b, v9.16b, #8",
            "eor v7.16b, v7.16b, v14.16b",
            "ext v14.16b, v9.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v14.16b",
            "pmull2 v14.1q, v8.2d, v5.2d",
            "ext v15.16b, v14.16b, v6.16b, #8",
            "eor v8.16b, v8.16b, v15.16b",
            "ext v15.16b, v6.16b, v14.16b, #8",
            "eor v7.16b, v7.16b, v15.16b",
            "pmull v14.1q, v8.1d, v5.1d",
            "eor v0.16b, v7.16b, v14.16b",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.16b}}, [{x}]",
            // the state, H powers, data and products
            "movi v0.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0",
            "movi v14.16b, #0", "movi v15.16b, #0",
            "movi v16.16b, #0", "movi v17.16b, #0", "movi v18.16b, #0", "movi v19.16b, #0",
            "movi v20.16b, #0", "movi v21.16b, #0", "movi v22.16b, #0", "movi v23.16b, #0",
            "movi v24.16b, #0", "movi v25.16b, #0", "movi v26.16b, #0", "movi v27.16b, #0",
            "movi v28.16b, #0", "movi v29.16b, #0", "movi v30.16b, #0", "movi v31.16b, #0",
            x = in(reg) x,
            h = inout(reg) htab.as_ptr() => _,
            d = inout(reg) data => _,
            n = inout(reg) ngroups => _,
            t = out(reg) _,
            out("v0") _, out("v5") _, out("v6") _, out("v7") _, out("v8") _, out("v9") _,
            out("v14") _, out("v15") _,
            out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _,
            out("v22") _, out("v23") _, out("v24") _, out("v25") _, out("v26") _, out("v27") _,
            out("v28") _, out("v29") _, out("v30") _, out("v31") _,
            options(nostack),
        );
    }
}

/// CBC encryption of `nblocks` blocks in place, the chaining value in and out of `iv`; one asm
/// loop (the chain is serial: no call or copy per block).
#[target_feature(enable = "aes")]
pub unsafe fn aes_cbc_enc(
    rk: *const u8,
    rounds: usize,
    iv: *mut u8,
    data: *mut u8,
    nblocks: usize,
) {
    if nblocks == 0 {
        return;
    }
    // SAFETY: (rounds+1)*16 key bytes, 16 at iv, nblocks*16 at data.
    unsafe {
        asm!(
            "ld1 {{v0.16b}}, [{iv}]",
            "2:",
            "ld1 {{v1.16b}}, [{d}]",
            "eor v0.16b, v0.16b, v1.16b",
            "mov {k}, {rk}",
            "sub {r}, {rounds}, #1",
            "ld1 {{v2.16b}}, [{k}], #16",
            "3:",
            "aese v0.16b, v2.16b", "aesmc v0.16b, v0.16b",
            "ld1 {{v2.16b}}, [{k}], #16",
            "subs {r}, {r}, #1",
            "b.ne 3b",
            "ld1 {{v3.16b}}, [{k}]",
            "aese v0.16b, v2.16b",
            "eor v0.16b, v0.16b, v3.16b",
            "st1 {{v0.16b}}, [{d}], #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "st1 {{v0.16b}}, [{iv}]",
            "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0",
            iv = in(reg) iv,
            rk = in(reg) rk,
            rounds = in(reg) rounds,
            d = inout(reg) data => _,
            n = inout(reg) nblocks => _,
            k = out(reg) _,
            r = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            options(nostack),
        );
    }
}

/// Eight blocks of one AES round (aese+aesmc per block, paired for fusion) with round key `$k`.
#[cfg(target_arch = "aarch64")]
macro_rules! aes8_round {
    ($k:literal) => {
        concat!(
            "aese v0.16b, ",
            $k,
            ".16b\n",
            "aesmc v0.16b, v0.16b\n",
            "aese v1.16b, ",
            $k,
            ".16b\n",
            "aesmc v1.16b, v1.16b\n",
            "aese v2.16b, ",
            $k,
            ".16b\n",
            "aesmc v2.16b, v2.16b\n",
            "aese v3.16b, ",
            $k,
            ".16b\n",
            "aesmc v3.16b, v3.16b\n",
            "aese v4.16b, ",
            $k,
            ".16b\n",
            "aesmc v4.16b, v4.16b\n",
            "aese v5.16b, ",
            $k,
            ".16b\n",
            "aesmc v5.16b, v5.16b\n",
            "aese v6.16b, ",
            $k,
            ".16b\n",
            "aesmc v6.16b, v6.16b\n",
            "aese v7.16b, ",
            $k,
            ".16b\n",
            "aesmc v7.16b, v7.16b\n",
        )
    };
}

/// The last round of eight blocks: aese with `$k`, then the final key `$l` added.
#[cfg(target_arch = "aarch64")]
macro_rules! aes8_last {
    ($k:literal, $l:literal) => {
        concat!(
            "aese v0.16b, ",
            $k,
            ".16b\n",
            "eor v0.16b, v0.16b, ",
            $l,
            ".16b\n",
            "aese v1.16b, ",
            $k,
            ".16b\n",
            "eor v1.16b, v1.16b, ",
            $l,
            ".16b\n",
            "aese v2.16b, ",
            $k,
            ".16b\n",
            "eor v2.16b, v2.16b, ",
            $l,
            ".16b\n",
            "aese v3.16b, ",
            $k,
            ".16b\n",
            "eor v3.16b, v3.16b, ",
            $l,
            ".16b\n",
            "aese v4.16b, ",
            $k,
            ".16b\n",
            "eor v4.16b, v4.16b, ",
            $l,
            ".16b\n",
            "aese v5.16b, ",
            $k,
            ".16b\n",
            "eor v5.16b, v5.16b, ",
            $l,
            ".16b\n",
            "aese v6.16b, ",
            $k,
            ".16b\n",
            "eor v6.16b, v6.16b, ",
            $l,
            ".16b\n",
            "aese v7.16b, ",
            $k,
            ".16b\n",
            "eor v7.16b, v7.16b, ",
            $l,
            ".16b\n",
        )
    };
}

/// One counter block: block `$v` = the counter template with the current 32-bit counter, then +1.
#[cfg(target_arch = "aarch64")]
macro_rules! ctr_block {
    ($v:literal) => {
        concat!(
            "mov v",
            $v,
            ".16b, v8.16b\n",
            "rev {t:w}, {c:w}\n",
            "mov v",
            $v,
            ".s[3], {t:w}\n",
            "add {c:w}, {c:w}, #1\n",
        )
    };
}

/// CTR as [`aes_ctr32_4`] over `ngroups` groups of eight blocks in place, with every round key held
/// in v16-v30 for the whole call and the rounds unrolled. The aarch64 face only: ARM64EC code may not
/// use v16-v31, so the ARM64EC face keeps [`aes_ctr32_4`] (BC3 r4: AES-GCM 1 MB was 0.88x Wine's
/// gnutls, whose CRYPTOGAMS aes_v8_ctr32_encrypt_blocks also keeps its keys in registers).
///
/// `rk` is the whole 240-byte schedule array: all 15 keys are loaded whatever `rounds` is.
#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "aes")]
pub unsafe fn aes_ctr32_8(
    rk: &[u8; 240],
    rounds: usize,
    ctr: *mut u8,
    data: *mut u8,
    ngroups: usize,
) {
    if ngroups == 0 {
        return;
    }
    // SAFETY: rk is 240 bytes (15 keys), 16 at ctr, ngroups*128 at data.
    unsafe {
        asm!(
            "ld1 {{v16.16b, v17.16b, v18.16b, v19.16b}}, [{k}], #64",
            "ld1 {{v20.16b, v21.16b, v22.16b, v23.16b}}, [{k}], #64",
            "ld1 {{v24.16b, v25.16b, v26.16b, v27.16b}}, [{k}], #64",
            "ld1 {{v28.16b, v29.16b, v30.16b}}, [{k}]",
            "ld1 {{v8.16b}}, [{ctr}]",
            "ldr {c:w}, [{ctr}, #12]",
            "rev {c:w}, {c:w}",
            "2:",
            ctr_block!("0"), ctr_block!("1"), ctr_block!("2"), ctr_block!("3"),
            ctr_block!("4"), ctr_block!("5"), ctr_block!("6"), ctr_block!("7"),
            aes8_round!("v16"), aes8_round!("v17"), aes8_round!("v18"), aes8_round!("v19"),
            aes8_round!("v20"), aes8_round!("v21"), aes8_round!("v22"), aes8_round!("v23"),
            aes8_round!("v24"),
            "cmp {rounds}, #12",
            "b.lt 3f",
            "b.eq 4f",
            aes8_round!("v25"), aes8_round!("v26"), aes8_round!("v27"), aes8_round!("v28"),
            aes8_last!("v29", "v30"),
            "b 5f",
            "4:",
            aes8_round!("v25"), aes8_round!("v26"),
            aes8_last!("v27", "v28"),
            "b 5f",
            "3:",
            aes8_last!("v25", "v26"),
            "5:",
            "ld1 {{v9.16b, v10.16b, v11.16b, v12.16b}}, [{d}]",
            "eor v0.16b, v0.16b, v9.16b", "eor v1.16b, v1.16b, v10.16b",
            "eor v2.16b, v2.16b, v11.16b", "eor v3.16b, v3.16b, v12.16b",
            "st1 {{v0.16b, v1.16b, v2.16b, v3.16b}}, [{d}], #64",
            "ld1 {{v9.16b, v10.16b, v11.16b, v12.16b}}, [{d}]",
            "eor v4.16b, v4.16b, v9.16b", "eor v5.16b, v5.16b, v10.16b",
            "eor v6.16b, v6.16b, v11.16b", "eor v7.16b, v7.16b, v12.16b",
            "st1 {{v4.16b, v5.16b, v6.16b, v7.16b}}, [{d}], #64",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "rev {t:w}, {c:w}",
            "str {t:w}, [{ctr}, #12]",
            // keystream, counter block, the last input bytes and round keys
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0",
            "movi v4.16b, #0", "movi v5.16b, #0", "movi v6.16b, #0", "movi v7.16b, #0",
            "movi v8.16b, #0", "movi v9.16b, #0", "movi v10.16b, #0", "movi v11.16b, #0",
            "movi v12.16b, #0",
            "movi v16.16b, #0", "movi v17.16b, #0", "movi v18.16b, #0", "movi v19.16b, #0",
            "movi v20.16b, #0", "movi v21.16b, #0", "movi v22.16b, #0", "movi v23.16b, #0",
            "movi v24.16b, #0", "movi v25.16b, #0", "movi v26.16b, #0", "movi v27.16b, #0",
            "movi v28.16b, #0", "movi v29.16b, #0", "movi v30.16b, #0",
            ctr = in(reg) ctr,
            rounds = in(reg) rounds,
            k = inout(reg) rk.as_ptr() => _,
            d = inout(reg) data => _,
            n = inout(reg) ngroups => _,
            c = out(reg) _,
            t = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _,
            out("v16") _, out("v17") _, out("v18") _, out("v19") _, out("v20") _, out("v21") _,
            out("v22") _, out("v23") _, out("v24") _, out("v25") _, out("v26") _, out("v27") _,
            out("v28") _, out("v29") _, out("v30") _,
            options(nostack),
        );
    }
}

/// CTR with a 32-bit big-endian counter in bytes 12..16 of `ctr` (GCM's inc32) over `ngroups`
/// groups of four blocks in place; `ctr` advanced by 4 per group. v0-v15 only (the ARM64EC face's
/// whole budget): round keys 0-10 stay in v5-v15 for the call, keys 11-14 (AES-192/256) are loaded per
/// group, the rounds are unrolled, and the data passes through v4 one block at a time (BC3 r4).
#[target_feature(enable = "aes")]
pub unsafe fn aes_ctr32_4(
    rk: *const u8,
    rounds: usize,
    ctr: *mut u8,
    data: *mut u8,
    ngroups: usize,
) {
    if ngroups == 0 {
        return;
    }
    // SAFETY: (rounds+1)*16 key bytes (at least 11 keys), 16 at ctr, ngroups*64 at data; v0-v15 only.
    unsafe {
        asm!(
            "ld1 {{v5.16b, v6.16b, v7.16b, v8.16b}}, [{k}], #64",
            "ld1 {{v9.16b, v10.16b, v11.16b, v12.16b}}, [{k}], #64",
            "ld1 {{v13.16b, v14.16b, v15.16b}}, [{k}], #48",
            "ldr {c:w}, [{ctr}, #12]",
            "rev {c:w}, {c:w}",
            "2:",
            "ld1 {{v0.16b}}, [{ctr}]", "rev {t:w}, {c:w}", "mov v0.s[3], {t:w}", "add {c:w}, {c:w}, #1",
            "ld1 {{v1.16b}}, [{ctr}]", "rev {t:w}, {c:w}", "mov v1.s[3], {t:w}", "add {c:w}, {c:w}, #1",
            "ld1 {{v2.16b}}, [{ctr}]", "rev {t:w}, {c:w}", "mov v2.s[3], {t:w}", "add {c:w}, {c:w}, #1",
            "ld1 {{v3.16b}}, [{ctr}]", "rev {t:w}, {c:w}", "mov v3.s[3], {t:w}", "add {c:w}, {c:w}, #1",
            "aese v0.16b, v5.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v5.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v5.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v5.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v6.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v6.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v6.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v6.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v7.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v7.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v7.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v7.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v8.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v8.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v8.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v8.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v9.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v9.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v9.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v9.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v10.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v10.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v10.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v10.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v11.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v11.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v11.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v11.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v12.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v12.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v12.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v12.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v13.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v13.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v13.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v13.16b", "aesmc v3.16b, v3.16b",
            "cmp {rounds}, #12",
            "b.lt 3f",
            "b.eq 4f",
            "aese v0.16b, v14.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v14.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v14.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v14.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v15.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v15.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v15.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v15.16b", "aesmc v3.16b, v3.16b",
            "ldr q4, [{k}]",
            "aese v0.16b, v4.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v4.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v4.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v4.16b", "aesmc v3.16b, v3.16b",
            "ldr q4, [{k}, #16]",
            "aese v0.16b, v4.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v4.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v4.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v4.16b", "aesmc v3.16b, v3.16b",
            "ldr q4, [{k}, #32]",
            "aese v0.16b, v4.16b", "aese v1.16b, v4.16b", "aese v2.16b, v4.16b", "aese v3.16b, v4.16b",
            "ldr q4, [{k}, #48]",
            "eor v0.16b, v0.16b, v4.16b", "eor v1.16b, v1.16b, v4.16b", "eor v2.16b, v2.16b, v4.16b", "eor v3.16b, v3.16b, v4.16b",
            "b 5f",
            "4:",
            "aese v0.16b, v14.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v14.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v14.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v14.16b", "aesmc v3.16b, v3.16b",
            "aese v0.16b, v15.16b", "aesmc v0.16b, v0.16b", "aese v1.16b, v15.16b", "aesmc v1.16b, v1.16b", "aese v2.16b, v15.16b", "aesmc v2.16b, v2.16b", "aese v3.16b, v15.16b", "aesmc v3.16b, v3.16b",
            "ldr q4, [{k}]",
            "aese v0.16b, v4.16b", "aese v1.16b, v4.16b", "aese v2.16b, v4.16b", "aese v3.16b, v4.16b",
            "ldr q4, [{k}, #16]",
            "eor v0.16b, v0.16b, v4.16b", "eor v1.16b, v1.16b, v4.16b", "eor v2.16b, v2.16b, v4.16b", "eor v3.16b, v3.16b, v4.16b",
            "b 5f",
            "3:",
            "aese v0.16b, v14.16b", "aese v1.16b, v14.16b", "aese v2.16b, v14.16b", "aese v3.16b, v14.16b",
            "eor v0.16b, v0.16b, v15.16b", "eor v1.16b, v1.16b, v15.16b", "eor v2.16b, v2.16b, v15.16b", "eor v3.16b, v3.16b, v15.16b",
            "5:",
            "ld1 {{v4.16b}}, [{d}]", "eor v0.16b, v0.16b, v4.16b", "st1 {{v0.16b}}, [{d}], #16",
            "ld1 {{v4.16b}}, [{d}]", "eor v1.16b, v1.16b, v4.16b", "st1 {{v1.16b}}, [{d}], #16",
            "ld1 {{v4.16b}}, [{d}]", "eor v2.16b, v2.16b, v4.16b", "st1 {{v2.16b}}, [{d}], #16",
            "ld1 {{v4.16b}}, [{d}]", "eor v3.16b, v3.16b, v4.16b", "st1 {{v3.16b}}, [{d}], #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            "rev {t:w}, {c:w}",
            "str {t:w}, [{ctr}, #12]",
            "movi v0.16b, #0", "movi v1.16b, #0", "movi v2.16b, #0", "movi v3.16b, #0", "movi v4.16b, #0",
            "movi v5.16b, #0", "movi v6.16b, #0", "movi v7.16b, #0", "movi v8.16b, #0", "movi v9.16b, #0",
            "movi v10.16b, #0", "movi v11.16b, #0", "movi v12.16b, #0", "movi v13.16b, #0", "movi v14.16b, #0",
            "movi v15.16b, #0",
            ctr = in(reg) ctr,
            rounds = in(reg) rounds,
            k = inout(reg) rk => _,
            d = inout(reg) data => _,
            n = inout(reg) ngroups => _,
            c = out(reg) _,
            t = out(reg) _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _, out("v4") _, out("v5") _, out("v6") _,
            out("v7") _, out("v8") _, out("v9") _, out("v10") _, out("v11") _, out("v12") _, out("v13") _,
            out("v14") _, out("v15") _,
            options(nostack),
        );
    }
}
