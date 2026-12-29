//! AES-NI (AESENC/AESENCLAST/AESDEC/AESDECLAST/AESIMC/AESKEYGENASSIST and their VEX/VAES forms):
//! the round operations on a 128-bit state, byte 0 the least significant (row = i % 4, column =
//! i / 4, the SDM's and FIPS-197's column-major order).
//!
//! The S-box is computed (multiplicative inverse in GF(2^8) mod x^8+x^4+x^3+x+1, then the
//! affine map), not copied; `tests/aes.rs` checks it and the rounds against FIPS-197's vectors.
//! Written from FIPS-197 and the Intel SDM vol. 2 operation sections.

const fn xtime(a: u8) -> u8 {
    (a << 1) ^ if a & 0x80 != 0 { 0x1b } else { 0 }
}

const fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    r
}

const fn sbox() -> [u8; 256] {
    // p walks the powers of the generator 3, q the powers of its inverse, so q = p^-1 at each
    // step (255 steps cover every non-zero element); then the affine map
    let mut s = [0u8; 256];
    let (mut p, mut q) = (1u8, 1u8);
    loop {
        p = p ^ xtime(p);
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        s[p as usize] =
            q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4) ^ 0x63;
        if p == 1 {
            break;
        }
    }
    s[0] = 0x63;
    s
}

const fn inv_sbox(s: &[u8; 256]) -> [u8; 256] {
    let mut r = [0u8; 256];
    let mut x = 0usize;
    while x < 256 {
        r[s[x] as usize] = x as u8;
        x += 1;
    }
    r
}

pub const SBOX: [u8; 256] = sbox();
pub const INV_SBOX: [u8; 256] = inv_sbox(&SBOX);

pub type State = [u8; 16];

pub fn to_bytes(v: [u64; 2]) -> State {
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&v[0].to_le_bytes());
    b[8..].copy_from_slice(&v[1].to_le_bytes());
    b
}

pub fn from_bytes(b: State) -> [u64; 2] {
    [
        u64::from_le_bytes(b[..8].try_into().unwrap()),
        u64::from_le_bytes(b[8..].try_into().unwrap()),
    ]
}

pub fn shift_rows(s: State) -> State {
    let mut o = [0u8; 16];
    for r in 0..4 {
        for c in 0..4 {
            o[r + 4 * c] = s[r + 4 * ((c + r) % 4)];
        }
    }
    o
}

pub fn inv_shift_rows(s: State) -> State {
    let mut o = [0u8; 16];
    for r in 0..4 {
        for c in 0..4 {
            o[r + 4 * c] = s[r + 4 * ((c + 4 - r) % 4)];
        }
    }
    o
}

pub fn sub_bytes(s: State) -> State {
    s.map(|b| SBOX[b as usize])
}

pub fn inv_sub_bytes(s: State) -> State {
    s.map(|b| INV_SBOX[b as usize])
}

pub fn mix_columns(s: State) -> State {
    let mut o = [0u8; 16];
    for c in 0..4 {
        let a = &s[4 * c..4 * c + 4];
        for r in 0..4 {
            o[4 * c + r] =
                gmul(a[r], 2) ^ gmul(a[(r + 1) % 4], 3) ^ a[(r + 2) % 4] ^ a[(r + 3) % 4];
        }
    }
    o
}

pub fn inv_mix_columns(s: State) -> State {
    let mut o = [0u8; 16];
    for c in 0..4 {
        let a = &s[4 * c..4 * c + 4];
        for r in 0..4 {
            o[4 * c + r] = gmul(a[r], 14)
                ^ gmul(a[(r + 1) % 4], 11)
                ^ gmul(a[(r + 2) % 4], 13)
                ^ gmul(a[(r + 3) % 4], 9);
        }
    }
    o
}

fn xor(a: State, b: State) -> State {
    let mut o = a;
    for k in 0..16 {
        o[k] ^= b[k];
    }
    o
}

/// The AES-NI operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AesOp {
    Enc,
    EncLast,
    Dec,
    DecLast,
    Imc,
    KeygenAssist,
}

/// One AES-NI operation: `state` (the destination's or VEX vvvv's value; unused by AESIMC and
/// AESKEYGENASSIST), `key` (the r/m operand), `imm` (AESKEYGENASSIST's round constant).
pub fn aes(op: AesOp, state: [u64; 2], key: [u64; 2], imm: u8) -> [u64; 2] {
    let s = to_bytes(state);
    let k = to_bytes(key);
    let r = match op {
        AesOp::Enc => xor(mix_columns(sub_bytes(shift_rows(s))), k),
        AesOp::EncLast => xor(sub_bytes(shift_rows(s)), k),
        AesOp::Dec => xor(inv_mix_columns(inv_sub_bytes(inv_shift_rows(s))), k),
        AesOp::DecLast => xor(inv_sub_bytes(inv_shift_rows(s)), k),
        AesOp::Imc => inv_mix_columns(k),
        AesOp::KeygenAssist => {
            let w = |i: usize| u32::from_le_bytes(k[4 * i..4 * i + 4].try_into().unwrap());
            let sub = |x: u32| u32::from_le_bytes(x.to_le_bytes().map(|b| SBOX[b as usize]));
            let rcon = imm as u32;
            let (x1, x3) = (sub(w(1)), sub(w(3)));
            let d = [x1, x1.rotate_right(8) ^ rcon, x3, x3.rotate_right(8) ^ rcon];
            let mut o = [0u8; 16];
            for i in 0..4 {
                o[4 * i..4 * i + 4].copy_from_slice(&d[i].to_le_bytes());
            }
            o
        }
    };
    from_bytes(r)
}

/// The byte permutation the JIT's AESKEYGENASSIST applies after AESE (whose result byte j is
/// S(src[ShiftRows(j)])): result byte m = AESE byte `KEYGEN_TBL[m]`.
pub const KEYGEN_TBL: [u8; 16] = keygen_tbl();

const fn keygen_tbl() -> [u8; 16] {
    // AESE (zero key) gives byte j = S(src[sr(j)]), sr(r + 4c) = r + 4((c + r) % 4); the byte
    // holding S(src[k]) is j = inv_sr(k) = r + 4((c - r) % 4) for k = r + 4c
    const fn pos(k: usize) -> u8 {
        let (r, c) = (k % 4, k / 4);
        (r + 4 * ((c + 4 - r) % 4)) as u8
    }
    let mut t = [0u8; 16];
    let mut m = 0;
    while m < 4 {
        t[m] = pos(4 + m); // SubWord(X1)
        t[4 + m] = pos(4 + (m + 1) % 4); // RotWord(SubWord(X1))
        t[8 + m] = pos(12 + m); // SubWord(X3)
        t[12 + m] = pos(12 + (m + 1) % 4); // RotWord(SubWord(X3))
        m += 1;
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbox_known_values() {
        assert_eq!(
            (SBOX[0], SBOX[1], SBOX[0x53], SBOX[0xff]),
            (0x63, 0x7c, 0xed, 0x16)
        );
        for x in 0..256 {
            assert_eq!(INV_SBOX[SBOX[x] as usize] as usize, x);
        }
    }

    #[test]
    fn rows_and_columns_invert() {
        let s: State = core::array::from_fn(|i| (i * 37 + 5) as u8);
        assert_eq!(inv_shift_rows(shift_rows(s)), s);
        assert_eq!(inv_mix_columns(mix_columns(s)), s);
        // FIPS-197 MixColumns example column db 13 53 45 -> 8e 4d a1 bc
        let mut c = [0u8; 16];
        c[..4].copy_from_slice(&[0xdb, 0x13, 0x53, 0x45]);
        assert_eq!(mix_columns(c)[..4], [0x8e, 0x4d, 0xa1, 0xbc]);
    }

    #[test]
    fn keygen_table_matches_the_definition() {
        for seed in 0..64u64 {
            let src = [
                seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                !seed.rotate_left(17),
            ];
            let aese = from_bytes(sub_bytes(shift_rows(to_bytes(src))));
            let b = to_bytes(aese);
            let perm: State = core::array::from_fn(|m| b[KEYGEN_TBL[m] as usize]);
            assert_eq!(from_bytes(perm), aes(AesOp::KeygenAssist, [0, 0], src, 0));
        }
    }
}
