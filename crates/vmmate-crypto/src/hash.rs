// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! MD5 (RFC 1321), SHA-1, SHA-256, SHA-384, SHA-512 (FIPS 180-4).
//!
//! One [`Hasher`] type for all five (bcrypt picks the algorithm at run time). Full blocks of the
//! input go straight to the compression function, many at a time (the ARMv8 kernels loop inside
//! the asm); only a partial block is buffered.

/// The hash algorithms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Alg {
    Md5,
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl Alg {
    /// Digest length in bytes.
    #[must_use]
    pub const fn output_len(self) -> usize {
        match self {
            Self::Md5 => 16,
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// Block length in bytes (the HMAC pad length).
    #[must_use]
    pub const fn block_len(self) -> usize {
        match self {
            Self::Md5 | Self::Sha1 | Self::Sha256 => 64,
            Self::Sha384 | Self::Sha512 => 128,
        }
    }

    const fn wide(self) -> bool {
        matches!(self, Self::Sha384 | Self::Sha512)
    }
}

/// The longest digest (SHA-512).
pub const MAX_OUTPUT: usize = 64;
/// The longest block (SHA-384/512).
pub const MAX_BLOCK: usize = 128;

const MD5_IV: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
const SHA1_IV: [u32; 5] = [
    0x6745_2301,
    0xefcd_ab89,
    0x98ba_dcfe,
    0x1032_5476,
    0xc3d2_e1f0,
];
const SHA256_IV: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];
const SHA384_IV: [u64; 8] = [
    0xcbbb_9d5d_c105_9ed8,
    0x629a_292a_367c_d507,
    0x9159_015a_3070_dd17,
    0x152f_ecd8_f70e_5939,
    0x6733_2667_ffc0_0b31,
    0x8eb4_4a87_6858_1511,
    0xdb0c_2e0d_64f9_8fa7,
    0x47b5_481d_befa_4fa4,
];
const SHA512_IV: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

/// SHA-256 round constants (FIPS 180-4 §4.2.2).
pub(crate) static K256: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-512 round constants (FIPS 180-4 §4.2.3).
pub(crate) static K512: [u64; 80] = [
    0x428a_2f98_d728_ae22,
    0x7137_4491_23ef_65cd,
    0xb5c0_fbcf_ec4d_3b2f,
    0xe9b5_dba5_8189_dbbc,
    0x3956_c25b_f348_b538,
    0x59f1_11f1_b605_d019,
    0x923f_82a4_af19_4f9b,
    0xab1c_5ed5_da6d_8118,
    0xd807_aa98_a303_0242,
    0x1283_5b01_4570_6fbe,
    0x2431_85be_4ee4_b28c,
    0x550c_7dc3_d5ff_b4e2,
    0x72be_5d74_f27b_896f,
    0x80de_b1fe_3b16_96b1,
    0x9bdc_06a7_25c7_1235,
    0xc19b_f174_cf69_2694,
    0xe49b_69c1_9ef1_4ad2,
    0xefbe_4786_384f_25e3,
    0x0fc1_9dc6_8b8c_d5b5,
    0x240c_a1cc_77ac_9c65,
    0x2de9_2c6f_592b_0275,
    0x4a74_84aa_6ea6_e483,
    0x5cb0_a9dc_bd41_fbd4,
    0x76f9_88da_8311_53b5,
    0x983e_5152_ee66_dfab,
    0xa831_c66d_2db4_3210,
    0xb003_27c8_98fb_213f,
    0xbf59_7fc7_beef_0ee4,
    0xc6e0_0bf3_3da8_8fc2,
    0xd5a7_9147_930a_a725,
    0x06ca_6351_e003_826f,
    0x1429_2967_0a0e_6e70,
    0x27b7_0a85_46d2_2ffc,
    0x2e1b_2138_5c26_c926,
    0x4d2c_6dfc_5ac4_2aed,
    0x5338_0d13_9d95_b3df,
    0x650a_7354_8baf_63de,
    0x766a_0abb_3c77_b2a8,
    0x81c2_c92e_47ed_aee6,
    0x9272_2c85_1482_353b,
    0xa2bf_e8a1_4cf1_0364,
    0xa81a_664b_bc42_3001,
    0xc24b_8b70_d0f8_9791,
    0xc76c_51a3_0654_be30,
    0xd192_e819_d6ef_5218,
    0xd699_0624_5565_a910,
    0xf40e_3585_5771_202a,
    0x106a_a070_32bb_d1b8,
    0x19a4_c116_b8d2_d0c8,
    0x1e37_6c08_5141_ab53,
    0x2748_774c_df8e_eb99,
    0x34b0_bcb5_e19b_48a8,
    0x391c_0cb3_c5c9_5a63,
    0x4ed8_aa4a_e341_8acb,
    0x5b9c_ca4f_7763_e373,
    0x682e_6ff3_d6b2_b8a3,
    0x748f_82ee_5def_b2fc,
    0x78a5_636f_4317_2f60,
    0x84c8_7814_a1f0_ab72,
    0x8cc7_0208_1a64_39ec,
    0x90be_fffa_2363_1e28,
    0xa450_6ceb_de82_bde9,
    0xbef9_a3f7_b2c6_7915,
    0xc671_78f2_e372_532b,
    0xca27_3ece_ea26_619c,
    0xd186_b8c7_21c0_c207,
    0xeada_7dd6_cde0_eb1e,
    0xf57d_4f7f_ee6e_d178,
    0x06f0_67aa_7217_6fba,
    0x0a63_7dc5_a2c8_98a6,
    0x113f_9804_bef9_0dae,
    0x1b71_0b35_131c_471b,
    0x28db_77f5_2304_7d84,
    0x32ca_ab7b_40c7_2493,
    0x3c9e_be0a_15c9_bebc,
    0x431d_67c4_9c10_0d4c,
    0x4cc5_d4be_cb3e_42b6,
    0x597f_299c_fc65_7e2a,
    0x5fcb_6fab_3ad6_faec,
    0x6c44_198c_4a47_5817,
];

/// Portable compression functions: the i386 face, and the reference the ARM kernels are tested
/// against. `blocks.len()` is a multiple of the block length.
pub mod portable {
    use super::{K256, K512};

    pub fn md5(s: &mut [u32; 4], blocks: &[u8]) {
        const R: [u32; 64] = [
            7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20,
            5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
        ];
        // floor(abs(sin(i + 1)) * 2^32)
        const T: [u32; 64] = [
            0xd76a_a478,
            0xe8c7_b756,
            0x2420_70db,
            0xc1bd_ceee,
            0xf57c_0faf,
            0x4787_c62a,
            0xa830_4613,
            0xfd46_9501,
            0x6980_98d8,
            0x8b44_f7af,
            0xffff_5bb1,
            0x895c_d7be,
            0x6b90_1122,
            0xfd98_7193,
            0xa679_438e,
            0x49b4_0821,
            0xf61e_2562,
            0xc040_b340,
            0x265e_5a51,
            0xe9b6_c7aa,
            0xd62f_105d,
            0x0244_1453,
            0xd8a1_e681,
            0xe7d3_fbc8,
            0x21e1_cde6,
            0xc337_07d6,
            0xf4d5_0d87,
            0x455a_14ed,
            0xa9e3_e905,
            0xfcef_a3f8,
            0x676f_02d9,
            0x8d2a_4c8a,
            0xfffa_3942,
            0x8771_f681,
            0x6d9d_6122,
            0xfde5_380c,
            0xa4be_ea44,
            0x4bde_cfa9,
            0xf6bb_4b60,
            0xbebf_bc70,
            0x289b_7ec6,
            0xeaa1_27fa,
            0xd4ef_3085,
            0x0488_1d05,
            0xd9d4_d039,
            0xe6db_99e5,
            0x1fa2_7cf8,
            0xc4ac_5665,
            0xf429_2244,
            0x432a_ff97,
            0xab94_23a7,
            0xfc93_a039,
            0x655b_59c3,
            0x8f0c_cc92,
            0xffef_f47d,
            0x8584_5dd1,
            0x6fa8_7e4f,
            0xfe2c_e6e0,
            0xa301_4314,
            0x4e08_11a1,
            0xf753_7e82,
            0xbd3a_f235,
            0x2ad7_d2bb,
            0xeb86_d391,
        ];
        for b in blocks.as_chunks::<64>().0 {
            let mut m = [0u32; 16];
            for (w, c) in m.iter_mut().zip(b.as_chunks::<4>().0) {
                *w = u32::from_le_bytes([c[0], c[1], c[2], c[3]]);
            }
            let [mut a, mut bb, mut c, mut d] = *s;
            for i in 0..64 {
                let (f, g) = match i / 16 {
                    0 => ((bb & c) | (!bb & d), i),
                    1 => ((d & bb) | (!d & c), (5 * i + 1) % 16),
                    2 => (bb ^ c ^ d, (3 * i + 5) % 16),
                    _ => (c ^ (bb | !d), (7 * i) % 16),
                };
                let t = d;
                d = c;
                c = bb;
                bb = bb.wrapping_add(
                    a.wrapping_add(f)
                        .wrapping_add(T[i])
                        .wrapping_add(m[g])
                        .rotate_left(R[i]),
                );
                a = t;
            }
            s[0] = s[0].wrapping_add(a);
            s[1] = s[1].wrapping_add(bb);
            s[2] = s[2].wrapping_add(c);
            s[3] = s[3].wrapping_add(d);
        }
    }

    pub fn sha1(s: &mut [u32; 5], blocks: &[u8]) {
        for b in blocks.as_chunks::<64>().0 {
            let mut w = [0u32; 80];
            for (i, c) in b.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            }
            for i in 16..80 {
                w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
            }
            let [mut a, mut bb, mut c, mut d, mut e] = *s;
            for (i, wi) in w.iter().enumerate() {
                let (f, k) = match i / 20 {
                    0 => ((bb & c) | (!bb & d), 0x5a82_7999),
                    1 => (bb ^ c ^ d, 0x6ed9_eba1),
                    2 => ((bb & c) | (bb & d) | (c & d), 0x8f1b_bcdc),
                    _ => (bb ^ c ^ d, 0xca62_c1d6),
                };
                let t = a
                    .rotate_left(5)
                    .wrapping_add(f)
                    .wrapping_add(e)
                    .wrapping_add(k)
                    .wrapping_add(*wi);
                e = d;
                d = c;
                c = bb.rotate_left(30);
                bb = a;
                a = t;
            }
            for (x, y) in s.iter_mut().zip([a, bb, c, d, e]) {
                *x = x.wrapping_add(y);
            }
        }
    }

    pub fn sha256(s: &mut [u32; 8], blocks: &[u8]) {
        for b in blocks.as_chunks::<64>().0 {
            let mut w = [0u32; 64];
            for (i, c) in b.as_chunks::<4>().0.iter().enumerate() {
                w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut v = *s;
            for i in 0..64 {
                let [a, bb, c, d, e, f, g, h] = v;
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ (!e & g);
                let t1 = h
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K256[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & bb) ^ (a & c) ^ (bb & c);
                let t2 = s0.wrapping_add(maj);
                v = [t1.wrapping_add(t2), a, bb, c, d.wrapping_add(t1), e, f, g];
            }
            for (x, y) in s.iter_mut().zip(v) {
                *x = x.wrapping_add(y);
            }
        }
    }

    pub fn sha512(s: &mut [u64; 8], blocks: &[u8]) {
        for b in blocks.as_chunks::<128>().0 {
            let mut w = [0u64; 80];
            for (i, c) in b.as_chunks::<8>().0.iter().enumerate() {
                w[i] = u64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            }
            for i in 16..80 {
                let s0 = w[i - 15].rotate_right(1) ^ w[i - 15].rotate_right(8) ^ (w[i - 15] >> 7);
                let s1 = w[i - 2].rotate_right(19) ^ w[i - 2].rotate_right(61) ^ (w[i - 2] >> 6);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let mut v = *s;
            for i in 0..80 {
                let [a, bb, c, d, e, f, g, h] = v;
                let s1 = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
                let ch = (e & f) ^ (!e & g);
                let t1 = h
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(K512[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39);
                let maj = (a & bb) ^ (a & c) ^ (bb & c);
                let t2 = s0.wrapping_add(maj);
                v = [t1.wrapping_add(t2), a, bb, c, d.wrapping_add(t1), e, f, g];
            }
            for (x, y) in s.iter_mut().zip(v) {
                *x = x.wrapping_add(y);
            }
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
use crate::arm as kern;

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
mod kern {
    pub use super::portable::{sha1, sha256, sha512};
}

/// The chaining state: 32-bit words (MD5, SHA-1, SHA-256) or 64-bit (SHA-384/512).
#[derive(Clone, Copy)]
enum State {
    W32([u32; 8]),
    W64([u64; 8]),
}

fn compress_state(alg: Alg, st: &mut State, blocks: &[u8]) {
    debug_assert_eq!(blocks.len() % alg.block_len(), 0);
    match (st, alg) {
        (State::W32(s), Alg::Md5) => {
            let mut w: [u32; 4] = [s[0], s[1], s[2], s[3]];
            portable::md5(&mut w, blocks);
            s[..4].copy_from_slice(&w);
        }
        (State::W32(s), Alg::Sha1) => {
            let mut w: [u32; 5] = [s[0], s[1], s[2], s[3], s[4]];
            kern::sha1(&mut w, blocks);
            s[..5].copy_from_slice(&w);
        }
        (State::W32(s), _) => kern::sha256(s, blocks),
        (State::W64(s), _) => kern::sha512(s, blocks),
    }
}

/// The digest bytes of a final state into `out[..output_len]`.
fn output(alg: Alg, st: &State, out: &mut [u8]) {
    let ol = alg.output_len();
    match st {
        State::W32(s) => {
            for (i, w) in s.iter().enumerate().take(ol / 4) {
                let b = if alg == Alg::Md5 {
                    w.to_le_bytes()
                } else {
                    w.to_be_bytes()
                };
                out[i * 4..i * 4 + 4].copy_from_slice(&b);
            }
        }
        State::W64(s) => {
            for (i, w) in s.iter().enumerate().take(ol / 8) {
                out[i * 8..i * 8 + 8].copy_from_slice(&w.to_be_bytes());
            }
        }
    }
}

/// An incremental hash of one algorithm. Wiped on drop (an HMAC's states are keyed).
#[derive(Clone)]
pub struct Hasher {
    alg: Alg,
    st: State,
    buf: [u8; MAX_BLOCK],
    used: usize,
    /// bytes hashed so far (the length field; 2^64 bytes is beyond any process)
    total: u64,
}

impl Hasher {
    #[must_use]
    pub fn new(alg: Alg) -> Self {
        let st = match alg {
            Alg::Md5 => {
                let mut s = [0u32; 8];
                s[..4].copy_from_slice(&MD5_IV);
                State::W32(s)
            }
            Alg::Sha1 => {
                let mut s = [0u32; 8];
                s[..5].copy_from_slice(&SHA1_IV);
                State::W32(s)
            }
            Alg::Sha256 => State::W32(SHA256_IV),
            Alg::Sha384 => State::W64(SHA384_IV),
            Alg::Sha512 => State::W64(SHA512_IV),
        };
        Self {
            alg,
            st,
            buf: [0; MAX_BLOCK],
            used: 0,
            total: 0,
        }
    }

    #[must_use]
    pub fn alg(&self) -> Alg {
        self.alg
    }

    /// Back to the initial state (same algorithm).
    pub fn reset(&mut self) {
        *self = Self::new(self.alg);
    }

    fn compress(&mut self, blocks: &[u8]) {
        compress_state(self.alg, &mut self.st, blocks);
    }

    pub fn update(&mut self, mut data: &[u8]) {
        let bl = self.alg.block_len();
        self.total = self.total.wrapping_add(data.len() as u64);
        if self.used > 0 {
            let take = (bl - self.used).min(data.len());
            self.buf[self.used..self.used + take].copy_from_slice(&data[..take]);
            self.used += take;
            data = &data[take..];
            if self.used < bl {
                return;
            }
            let block = self.buf;
            self.compress(&block[..bl]);
            self.used = 0;
        }
        let full = data.len() / bl * bl;
        if full > 0 {
            self.compress(&data[..full]);
        }
        let rest = &data[full..];
        self.buf[..rest.len()].copy_from_slice(rest);
        self.used = rest.len();
    }

    /// The digest into `out[..output_len]`; the hasher is left reset (ready for reuse).
    pub fn finish_into(&mut self, out: &mut [u8]) {
        let bl = self.alg.block_len();
        let len_bytes = if self.alg.wide() { 16 } else { 8 };
        let bits = self.total.wrapping_mul(8);
        let mut pad = [0u8; 2 * MAX_BLOCK];
        let mut n = self.used;
        pad[..n].copy_from_slice(&self.buf[..n]);
        pad[n] = 0x80;
        n += 1;
        let end = if n + len_bytes <= bl { bl } else { 2 * bl };
        let lp = &mut pad[end - 8..end];
        if self.alg == Alg::Md5 {
            lp.copy_from_slice(&bits.to_le_bytes());
        } else {
            // SHA-384/512: a 128-bit length, whose high half is zero here
            lp.copy_from_slice(&bits.to_be_bytes());
        }
        self.compress(&pad[..end]);
        // only the message tail and the length went into the pad
        crate::zeroize(&mut pad[..end]);
        output(self.alg, &self.st, out);
        // the assignment drops (wipes) the old state
        self.reset();
    }

    /// The digest as a fixed array (first `output_len` bytes valid).
    #[must_use]
    pub fn finish(&mut self) -> [u8; MAX_OUTPUT] {
        let mut o = [0u8; MAX_OUTPUT];
        self.finish_into(&mut o);
        o
    }

    /// One-shot digest.
    #[must_use]
    pub fn digest(alg: Alg, data: &[u8]) -> [u8; MAX_OUTPUT] {
        let mut h = Self::new(alg);
        h.update(data);
        h.finish()
    }

    /// The digest of this state followed by `block`, one final block the caller padded (its
    /// length field counts this state's bytes too); the hasher is unchanged. PBKDF2's inner loop:
    /// one compression, no buffering. Only for a state at a block boundary.
    pub fn digest_final_block(&self, block: &[u8], out: &mut [u8]) {
        debug_assert!(self.used == 0 && block.len() == self.alg.block_len());
        let mut st = self.st;
        compress_state(self.alg, &mut st, block);
        output(self.alg, &st, out);
        match &mut st {
            State::W32(s) => crate::zeroize_words(s),
            State::W64(s) => crate::zeroize_words(s),
        }
    }

    /// Bytes hashed so far.
    #[must_use]
    pub fn total(&self) -> u64 {
        self.total
    }

    fn wipe(&mut self) {
        match &mut self.st {
            State::W32(s) => crate::zeroize_words(s),
            State::W64(s) => crate::zeroize_words(s),
        }
        crate::zeroize(&mut self.buf);
    }
}

impl Drop for Hasher {
    fn drop(&mut self) {
        self.wipe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn d(alg: Alg, m: &[u8]) -> String {
        hex(&Hasher::digest(alg, m)[..alg.output_len()])
    }

    #[test]
    fn known_answers() {
        assert_eq!(d(Alg::Md5, b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(d(Alg::Md5, b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            d(Alg::Sha1, b"abc"),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            d(
                Alg::Sha1,
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            ),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        assert_eq!(
            d(Alg::Sha256, b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            d(Alg::Sha256, b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            d(Alg::Sha384, b"abc"),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            d(Alg::Sha512, b"abc"),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        let a = vec![b'a'; 1_000_000];
        assert_eq!(
            d(Alg::Sha256, &a),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        assert_eq!(d(Alg::Sha1, &a), "34aa973cd4c4daa4f61eeb2bdbad27316534016f");
        assert_eq!(
            d(Alg::Sha512, &a),
            "e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973ebde0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b"
        );
    }

    /// Reference digests from RustCrypto (host test oracle).
    fn oracle(alg: Alg, m: &[u8]) -> Vec<u8> {
        use sha2::Digest;
        match alg {
            Alg::Md5 => md5::Md5::digest(m).to_vec(),
            Alg::Sha1 => sha1::Sha1::digest(m).to_vec(),
            Alg::Sha256 => sha2::Sha256::digest(m).to_vec(),
            Alg::Sha384 => sha2::Sha384::digest(m).to_vec(),
            Alg::Sha512 => sha2::Sha512::digest(m).to_vec(),
        }
    }

    const ALL: [Alg; 5] = [Alg::Md5, Alg::Sha1, Alg::Sha256, Alg::Sha384, Alg::Sha512];

    #[test]
    fn every_length_and_split_matches_oracle() {
        let data: Vec<u8> = (0..1100u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        for alg in ALL {
            let ol = alg.output_len();
            for len in 0..data.len() {
                let m = &data[..len];
                let want = oracle(alg, m);
                assert_eq!(
                    &Hasher::digest(alg, m)[..ol],
                    &want[..],
                    "{alg:?} len {len}"
                );
                // two splits: bytewise near the start, and an arbitrary split
                if len % 7 == 0 {
                    let mut h = Hasher::new(alg);
                    let cut = (len * 5 / 13).min(len);
                    for b in &m[..cut.min(9)] {
                        h.update(core::slice::from_ref(b));
                    }
                    h.update(&m[cut.min(9)..cut]);
                    h.update(&m[cut..]);
                    assert_eq!(&h.finish()[..ol], &want[..], "{alg:?} split len {len}");
                }
            }
        }
    }

    #[test]
    fn finish_resets_for_reuse_and_clone_continues() {
        for alg in ALL {
            let mut h = Hasher::new(alg);
            h.update(b"first message");
            let _ = h.finish();
            h.update(b"abc");
            assert_eq!(&h.finish()[..alg.output_len()], &oracle(alg, b"abc")[..]);
            let mut a = Hasher::new(alg);
            a.update(b"hello ");
            let mut b = a.clone();
            a.update(b"world");
            b.update(b"there");
            assert_eq!(
                &a.finish()[..alg.output_len()],
                &oracle(alg, b"hello world")[..]
            );
            assert_eq!(
                &b.finish()[..alg.output_len()],
                &oracle(alg, b"hello there")[..]
            );
        }
    }

    #[test]
    fn portable_matches_kernels() {
        // the ARM kernels against the portable code on many blocks at once
        let data: Vec<u8> = (0..128 * 37u32).map(|i| (i * 7 + (i >> 5)) as u8).collect();
        let mut a = SHA256_IV;
        let mut b = SHA256_IV;
        portable::sha256(&mut a, &data[..64 * 37]);
        kern::sha256(&mut b, &data[..64 * 37]);
        assert_eq!(a, b);
        let mut a = SHA1_IV;
        let mut b = SHA1_IV;
        portable::sha1(&mut a, &data[..64 * 37]);
        kern::sha1(&mut b, &data[..64 * 37]);
        assert_eq!(a, b);
        let mut a = SHA512_IV;
        let mut b = SHA512_IV;
        portable::sha512(&mut a, &data);
        kern::sha512(&mut b, &data);
        assert_eq!(a, b);
    }
}
