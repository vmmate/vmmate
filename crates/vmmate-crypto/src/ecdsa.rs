// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! ECDSA signature verification on P-256 and P-384 (docs/designs/crypto-bcrypt.md §8).
//!
//! Written from FIPS 186-5 §6.4.2 (verification), SEC 1 v2 §3.2.2.1 (public key validation),
//! NIST SP 800-186 (curve parameters) and the Explicit-Formulas Database (Bernstein-Lange:
//! dbl-2001-b, add-2007-bl, madd-2007-bl for a = -3 Jacobian coordinates).
//!
//! Shape (as fast implementations do it, e.g. Gueron-Krasnov 2014): field and scalar arithmetic in
//! the Montgomery domain on u64 limbs; u1*G + u2*Q by one interleaved double-and-add over wNAF
//! digits, G from a table of 32 affine odd multiples built once per process (mixed additions),
//! Q from 8 Jacobian odd multiples built per verification; the result is checked against r as
//! r*Z^2 == X (and (r+n)*Z^2 when r + n < p), so no field inversion is spent on it.
//!
//! Every input is public (key, hash, signature): not constant time, never for secrets. Exceptional
//! cases of the addition law (P = Q, P = -Q, infinity) are handled, not assumed away.

#![allow(
    clippy::needless_range_loop,
    reason = "limb and digit loops index several arrays in lock step"
)]

use crate::bn;
use core::cmp::Ordering;
use std::sync::OnceLock;

/// A modulus of N limbs with its Montgomery constants.
#[derive(Clone, Copy)]
struct Fm<const N: usize> {
    m: [u64; N],
    m0: u64,
    rr: [u64; N],
    /// R mod m (the Montgomery form of 1)
    one: [u64; N],
}

impl<const N: usize> Fm<N> {
    fn new(m: [u64; N]) -> Self {
        let m0 = bn::neg_inv64(m[0]);
        let rr: [u64; N] = bn::r_squared(&m, m0).try_into().expect("N limbs");
        let mut s = Self {
            m,
            m0,
            rr,
            one: [0; N],
        };
        let mut one = [0u64; N];
        one[0] = 1;
        s.one = s.mont_in(&one);
        s
    }

    #[inline(always)]
    fn mul(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut t = [0u64; 8];
        let mut o = [0u64; N];
        bn::mont_mul_into(&mut o, a, b, &self.m, self.m0, &mut t[..N + 2]);
        o
    }

    #[inline(always)]
    fn sqr(&self, a: &[u64; N]) -> [u64; N] {
        self.mul(a, a)
    }

    #[inline(always)]
    fn add(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        // a + b, then (a + b) - m; keep the difference unless it borrowed without a carry out
        let mut r = [0u64; N];
        let mut c = 0u64;
        for i in 0..N {
            let t = u128::from(a[i]) + u128::from(b[i]) + u128::from(c);
            r[i] = t as u64;
            c = (t >> 64) as u64;
        }
        let mut s = [0u64; N];
        let mut br = 0u64;
        for i in 0..N {
            let (d1, b1) = r[i].overflowing_sub(self.m[i]);
            let (d2, b2) = d1.overflowing_sub(br);
            s[i] = d2;
            br = u64::from(b1 | b2);
        }
        if c != 0 || br == 0 { s } else { r }
    }

    #[inline(always)]
    fn sub(&self, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut r = [0u64; N];
        let mut br = 0u64;
        for i in 0..N {
            let (d1, b1) = a[i].overflowing_sub(b[i]);
            let (d2, b2) = d1.overflowing_sub(br);
            r[i] = d2;
            br = u64::from(b1 | b2);
        }
        if br != 0 {
            let mut c = 0u64;
            for i in 0..N {
                let t = u128::from(r[i]) + u128::from(self.m[i]) + u128::from(c);
                r[i] = t as u64;
                c = (t >> 64) as u64;
            }
        }
        r
    }

    fn mont_in(&self, a: &[u64; N]) -> [u64; N] {
        self.mul(a, &self.rr)
    }

    fn mont_out(&self, a: &[u64; N]) -> [u64; N] {
        let mut one = [0u64; N];
        one[0] = 1;
        self.mul(a, &one)
    }

    /// a^(m-2) (the inverse for prime m), Montgomery form in and out. Public inputs only.
    fn inv(&self, a: &[u64; N]) -> [u64; N] {
        let mut e = self.m;
        let mut two = [0u64; N];
        two[0] = 2;
        bn::sub_assign(&mut e, &two);
        let mut acc = self.one;
        for i in (0..N * 64).rev() {
            acc = self.sqr(&acc);
            if (e[i / 64] >> (i % 64)) & 1 == 1 {
                acc = self.mul(&acc, a);
            }
        }
        acc
    }

    fn lt_m(&self, a: &[u64; N]) -> bool {
        bn::cmp(a, &self.m) == Ordering::Less
    }
}

/// A Jacobian point (X/Z^2, Y/Z^3), Montgomery form; Z = 0 is the point at infinity.
#[derive(Clone, Copy)]
struct Jac<const N: usize> {
    x: [u64; N],
    y: [u64; N],
    z: [u64; N],
}

/// An affine point, Montgomery form (never infinity).
#[derive(Clone, Copy)]
struct Aff<const N: usize> {
    x: [u64; N],
    y: [u64; N],
}

struct Curve<const N: usize> {
    p: Fm<N>,
    n: Fm<N>,
    /// b in Montgomery form (mod p)
    b: [u64; N],
    /// odd multiples 1G (G itself first), 3G, ..., 63G (affine)
    gtab: Vec<Aff<N>>,
    /// the field size in bytes
    bytes: usize,
}

const G_WINDOW: u32 = 7;
const Q_WINDOW: u32 = 5;

fn limbs<const N: usize>(hex: &str) -> [u64; N] {
    let b: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex constant"))
        .collect();
    let mut out = [0u64; N];
    assert!(bn::from_be_into(&b, &mut out));
    out
}

impl<const N: usize> Curve<N> {
    fn new(p: &str, n: &str, b: &str, gx: &str, gy: &str) -> Self {
        let pf = Fm::new(limbs::<N>(p));
        let nf = Fm::new(limbs::<N>(n));
        let g = Aff {
            x: pf.mont_in(&limbs::<N>(gx)),
            y: pf.mont_in(&limbs::<N>(gy)),
        };
        let mut c = Self {
            p: pf,
            n: nf,
            b: pf.mont_in(&limbs::<N>(b)),
            gtab: Vec::new(),
            bytes: N * 8,
        };
        c.gtab = c.odd_multiples_affine(&g, 1 << (G_WINDOW - 2));
        c
    }

    fn infinity(&self) -> Jac<N> {
        Jac {
            x: self.p.one,
            y: self.p.one,
            z: [0; N],
        }
    }

    fn jac(&self, a: &Aff<N>) -> Jac<N> {
        Jac {
            x: a.x,
            y: a.y,
            z: self.p.one,
        }
    }

    /// y^2 == x^3 - 3x + b (Montgomery form inputs).
    fn on_curve(&self, a: &Aff<N>) -> bool {
        let f = &self.p;
        let y2 = f.sqr(&a.y);
        let x3 = f.mul(&f.sqr(&a.x), &a.x);
        let three_x = f.add(&f.add(&a.x, &a.x), &a.x);
        let rhs = f.add(&f.sub(&x3, &three_x), &self.b);
        y2 == rhs
    }

    fn dbl(&self, a: &Jac<N>) -> Jac<N> {
        let f = &self.p;
        if bn::is_zero(&a.z) {
            return *a;
        }
        // dbl-2001-b (a = -3)
        let delta = f.sqr(&a.z);
        let gamma = f.sqr(&a.y);
        let beta = f.mul(&a.x, &gamma);
        let t = f.mul(&f.sub(&a.x, &delta), &f.add(&a.x, &delta));
        let alpha = f.add(&f.add(&t, &t), &t);
        let beta2 = f.add(&beta, &beta);
        let beta4 = f.add(&beta2, &beta2);
        let beta8 = f.add(&beta4, &beta4);
        let x3 = f.sub(&f.sqr(&alpha), &beta8);
        let yz = f.add(&a.y, &a.z);
        let z3 = f.sub(&f.sub(&f.sqr(&yz), &gamma), &delta);
        let g2 = f.sqr(&gamma);
        let g4 = f.add(&g2, &g2);
        let g8 = f.add(&g4, &g4);
        let g8 = f.add(&g8, &g8);
        let y3 = f.sub(&f.mul(&alpha, &f.sub(&beta4, &x3)), &g8);
        Jac {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(&self, a: &Jac<N>, b: &Jac<N>) -> Jac<N> {
        let f = &self.p;
        if bn::is_zero(&a.z) {
            return *b;
        }
        if bn::is_zero(&b.z) {
            return *a;
        }
        // add-2007-bl
        let z1z1 = f.sqr(&a.z);
        let z2z2 = f.sqr(&b.z);
        let u1 = f.mul(&a.x, &z2z2);
        let u2 = f.mul(&b.x, &z1z1);
        let s1 = f.mul(&f.mul(&a.y, &b.z), &z2z2);
        let s2 = f.mul(&f.mul(&b.y, &a.z), &z1z1);
        let h = f.sub(&u2, &u1);
        let r = f.sub(&s2, &s1);
        if bn::is_zero(&h) {
            return if bn::is_zero(&r) {
                self.dbl(a)
            } else {
                self.infinity()
            };
        }
        let h2 = f.add(&h, &h);
        let i = f.sqr(&h2);
        let j = f.mul(&h, &i);
        let rr = f.add(&r, &r);
        let v = f.mul(&u1, &i);
        let x3 = f.sub(&f.sub(&f.sqr(&rr), &j), &f.add(&v, &v));
        let s1j = f.mul(&s1, &j);
        let y3 = f.sub(&f.mul(&rr, &f.sub(&v, &x3)), &f.add(&s1j, &s1j));
        let zz = f.add(&a.z, &b.z);
        let z3 = f.mul(&f.sub(&f.sub(&f.sqr(&zz), &z1z1), &z2z2), &h);
        Jac {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn madd(&self, a: &Jac<N>, b: &Aff<N>) -> Jac<N> {
        let f = &self.p;
        if bn::is_zero(&a.z) {
            return self.jac(b);
        }
        // madd-2007-bl
        let z1z1 = f.sqr(&a.z);
        let u2 = f.mul(&b.x, &z1z1);
        let s2 = f.mul(&f.mul(&b.y, &a.z), &z1z1);
        let h = f.sub(&u2, &a.x);
        let r0 = f.sub(&s2, &a.y);
        if bn::is_zero(&h) {
            return if bn::is_zero(&r0) {
                self.dbl(a)
            } else {
                self.infinity()
            };
        }
        let hh = f.sqr(&h);
        let i = f.add(&hh, &hh);
        let i = f.add(&i, &i);
        let j = f.mul(&h, &i);
        let r = f.add(&r0, &r0);
        let v = f.mul(&a.x, &i);
        let x3 = f.sub(&f.sub(&f.sqr(&r), &j), &f.add(&v, &v));
        let y1j = f.mul(&a.y, &j);
        let y3 = f.sub(&f.mul(&r, &f.sub(&v, &x3)), &f.add(&y1j, &y1j));
        let zh = f.add(&a.z, &h);
        let z3 = f.sub(&f.sub(&f.sqr(&zh), &z1z1), &hh);
        Jac {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn neg_y(&self, y: &[u64; N]) -> [u64; N] {
        self.p.sub(&[0; N], y)
    }

    /// P, 3P, 5P, ... (`count` points), Jacobian.
    fn odd_multiples(&self, p: &Jac<N>, count: usize) -> Vec<Jac<N>> {
        let p2 = self.dbl(p);
        let mut v = Vec::with_capacity(count);
        v.push(*p);
        for i in 1..count {
            let next = self.add(&v[i - 1], &p2);
            v.push(next);
        }
        v
    }

    fn odd_multiples_affine(&self, p: &Aff<N>, count: usize) -> Vec<Aff<N>> {
        let f = &self.p;
        self.odd_multiples(&self.jac(p), count)
            .iter()
            .map(|j| {
                // G has prime order > 63: no multiple here is infinity
                let zi = f.inv(&j.z);
                let zi2 = f.sqr(&zi);
                Aff {
                    x: f.mul(&j.x, &zi2),
                    y: f.mul(&j.y, &f.mul(&zi2, &zi)),
                }
            })
            .collect()
    }

    /// k as wNAF digits (least significant first), width w. k < 2^(64N).
    fn wnaf(k: &[u64; N], w: u32, out: &mut [i8]) -> usize {
        let mut x = [0u64; 8];
        x[..N].copy_from_slice(k);
        let x = &mut x[..N + 1];
        let half = 1i64 << (w - 1);
        let full = 1i64 << w;
        let mut len = 0;
        while !bn::is_zero(x) {
            let mut d = 0i64;
            if x[0] & 1 == 1 {
                d = (x[0] & (full as u64 - 1)) as i64;
                if d >= half {
                    d -= full;
                }
                // x -= d
                if d > 0 {
                    let mut b = [0u64; 8];
                    b[0] = d as u64;
                    bn::sub_assign(x, &b[..N + 1]);
                } else {
                    let mut b = [0u64; 8];
                    b[0] = (-d) as u64;
                    bn::add_assign(x, &b[..N + 1]);
                }
            }
            out[len] = d as i8;
            len += 1;
            // x >>= 1
            for i in 0..N {
                x[i] = (x[i] >> 1) | (x[i + 1] << 63);
            }
            x[N] >>= 1;
        }
        len
    }

    /// u1*G + u2*Q (normal-form scalars < n).
    fn mul2(&self, u1: &[u64; N], u2: &[u64; N], q: &Aff<N>) -> Jac<N> {
        let mut d1 = [0i8; 6 * 64 + 2];
        let mut d2 = [0i8; 6 * 64 + 2];
        let l1 = Self::wnaf(u1, G_WINDOW, &mut d1);
        let l2 = Self::wnaf(u2, Q_WINDOW, &mut d2);
        let qtab = self.odd_multiples(&self.jac(q), 1 << (Q_WINDOW - 2));
        let mut acc = self.infinity();
        for i in (0..l1.max(l2)).rev() {
            acc = self.dbl(&acc);
            let a = d1[i];
            if a != 0 {
                let pt = self.gtab[(a.unsigned_abs() as usize) >> 1];
                let pt = if a < 0 {
                    Aff {
                        x: pt.x,
                        y: self.neg_y(&pt.y),
                    }
                } else {
                    pt
                };
                acc = self.madd(&acc, &pt);
            }
            let b = d2[i];
            if b != 0 {
                let pt = qtab[(b.unsigned_abs() as usize) >> 1];
                let pt = if b < 0 {
                    Jac {
                        x: pt.x,
                        y: self.neg_y(&pt.y),
                        z: pt.z,
                    }
                } else {
                    pt
                };
                acc = self.add(&acc, &pt);
            }
        }
        acc
    }

    /// A validated public point (SEC 1 3.2.2.1: coordinates < p, on the curve; infinity cannot
    /// be encoded in these blobs; the cofactor is 1).
    fn point(&self, x_be: &[u8], y_be: &[u8]) -> Option<Aff<N>> {
        let mut x = [0u64; N];
        let mut y = [0u64; N];
        if !bn::from_be_into(x_be, &mut x) || !bn::from_be_into(y_be, &mut y) {
            return None;
        }
        if !self.p.lt_m(&x) || !self.p.lt_m(&y) {
            return None;
        }
        let a = Aff {
            x: self.p.mont_in(&x),
            y: self.p.mont_in(&y),
        };
        self.on_curve(&a).then_some(a)
    }

    /// FIPS 186-5 6.4.2 with the hash as given (bits2int: its leftmost bits up to the order's
    /// length). r, s big-endian.
    fn verify(&self, q: &Aff<N>, hash: &[u8], r_be: &[u8], s_be: &[u8]) -> bool {
        let n = &self.n;
        let mut r = [0u64; N];
        let mut s = [0u64; N];
        if !bn::from_be_into(r_be, &mut r) || !bn::from_be_into(s_be, &mut s) {
            return false;
        }
        if bn::is_zero(&r) || bn::is_zero(&s) || !n.lt_m(&r) || !n.lt_m(&s) {
            return false;
        }
        // the order's bit length is 64N for P-256 and P-384: take the leftmost bytes
        let h = &hash[..hash.len().min(self.bytes)];
        let mut e = [0u64; N];
        bn::from_be_into(h, &mut e);
        if !n.lt_m(&e) {
            bn::sub_assign(&mut e, &n.m);
        }
        // w = s^-1; u1 = e*w, u2 = r*w (mod n)
        let w = n.inv(&n.mont_in(&s));
        let u1 = n.mont_out(&n.mul(&n.mont_in(&e), &w));
        let u2 = n.mont_out(&n.mul(&n.mont_in(&r), &w));
        let pt = self.mul2(&u1, &u2, q);
        if bn::is_zero(&pt.z) {
            return false;
        }
        let f = &self.p;
        let z2 = f.sqr(&pt.z);
        if f.mul(&f.mont_in(&r), &z2) == pt.x {
            return true;
        }
        // x(R) may be r + n (x < p < 2n)
        let mut rn = r;
        if bn::add_assign(&mut rn, &n.m) == 0 && f.lt_m(&rn) {
            return f.mul(&f.mont_in(&rn), &z2) == pt.x;
        }
        false
    }
}

fn p256() -> &'static Curve<4> {
    static C: OnceLock<Curve<4>> = OnceLock::new();
    C.get_or_init(|| {
        Curve::new(
            "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
            "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
            "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
            "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
            "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        )
    })
}

fn p384() -> &'static Curve<6> {
    static C: OnceLock<Curve<6>> = OnceLock::new();
    C.get_or_init(|| {
        Curve::new(
            "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
            "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
            "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
            "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
            "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
        )
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurveId {
    P256,
    P384,
}

impl CurveId {
    /// The coordinate (and r, s) length in bytes.
    #[must_use]
    pub const fn bytes(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
        }
    }

    #[must_use]
    pub const fn bits(self) -> u32 {
        match self {
            Self::P256 => 256,
            Self::P384 => 384,
        }
    }
}

/// Nothing-up-my-sleeve public points for "no input may verify" tests and the fuzz target:
/// x = the curve's hash (SHA-256 for P-256, SHA-384 for P-384) of the seed string, the
/// first counter giving x < p on the curve, y the even root. Nobody knows their discrete logs
/// (G, the old fuzz key, has private key 1). `verify_tests::nums_points_derive` re-derives them.
#[doc(hidden)]
pub const NUMS: [(CurveId, &str, &str, &str); 2] = [
    (
        CurveId::P256,
        "vmmate nothing-up-my-sleeve fuzz key P-256 2",
        "c9d48021d64146aae3a7e2f255870bafe54f28e3e8304eeed9947c815bafba2a",
        "9825223086ff2da996cbe2eae093635ac1e25a942547af2a863d7bde52a47972",
    ),
    (
        CurveId::P384,
        "vmmate nothing-up-my-sleeve fuzz key P-384 0",
        "bb0b0d35a44817ec1c831d3349bb03abfc4980702aefe396e63687be6288ebcb433b97d3978a11e5c2bf0aad1b8bc71d",
        "cdbb5bc4263a610a917118dbade6013004ce7fa62f634783b3824e6831ceca0c09eccedc0da39f8236101b68a6d3360e",
    ),
];

#[derive(Clone, Copy)]
enum Q {
    P256(Aff<4>),
    P384(Aff<6>),
    /// not on the curve (or a coordinate >= p): imports, never verifies
    Invalid,
}

/// An ECDSA public key.
#[derive(Clone, Copy)]
pub struct PublicKey {
    id: CurveId,
    q: Q,
}

impl PublicKey {
    /// From big-endian affine coordinates (each at most the field length after leading zeros).
    /// An invalid point gives a key that never verifies ([`Self::is_valid`] false).
    #[must_use]
    pub fn new(id: CurveId, x: &[u8], y: &[u8]) -> Self {
        let q = match id {
            CurveId::P256 => p256().point(x, y).map_or(Q::Invalid, Q::P256),
            CurveId::P384 => p384().point(x, y).map_or(Q::Invalid, Q::P384),
        };
        Self { id, q }
    }

    #[must_use]
    pub fn curve(&self) -> CurveId {
        self.id
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        !matches!(self.q, Q::Invalid)
    }

    /// Verifies (r, s) over `hash` (any length >= 1; FIPS 186-5 truncation).
    #[must_use]
    pub fn verify(&self, hash: &[u8], r: &[u8], s: &[u8]) -> bool {
        if hash.is_empty() {
            return false;
        }
        match &self.q {
            Q::P256(q) => p256().verify(q, hash, r, s),
            Q::P384(q) => p384().verify(q, hash, r, s),
            Q::Invalid => false,
        }
    }

    /// Verifies an IEEE P1363 signature r || s that is exactly twice the curve's length (the
    /// strict form: Wycheproof's `SignatureSize` cases fail). BCrypt's own split (halves, an odd
    /// last byte unused, as SymCrypt) is the caller's: see vmmate-bcrypt `asym.rs`.
    #[must_use]
    pub fn verify_p1363(&self, hash: &[u8], sig: &[u8]) -> bool {
        let n = self.id.bytes();
        sig.len() == 2 * n && self.verify(hash, &sig[..n], &sig[n..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n_times_g_is_infinity<const N: usize>(c: &Curve<N>) {
        assert!(c.on_curve(&c.gtab[0]), "G on the curve");
        // n*G = (n-1)*G + G, and (n-1)*G = -G
        let mut nm1 = c.n.m;
        nm1[0] -= 1;
        let zero = [0u64; N];
        let p = c.mul2(&nm1, &zero, &c.gtab[0]);
        assert!(!bn::is_zero(&p.z));
        let s = c.madd(&p, &c.gtab[0]);
        assert!(bn::is_zero(&s.z), "n*G = infinity");
        // 2G by doubling and by addition agree; G + (-G) is infinity
        let d = c.dbl(&c.jac(&c.gtab[0]));
        let a = c.add(&c.jac(&c.gtab[0]), &c.jac(&c.gtab[0]));
        let f = &c.p;
        assert_eq!(f.mul(&d.x, &f.sqr(&a.z)), f.mul(&a.x, &f.sqr(&d.z)));
        let neg = Aff {
            x: c.gtab[0].x,
            y: c.neg_y(&c.gtab[0].y),
        };
        assert!(bn::is_zero(&c.madd(&c.jac(&c.gtab[0]), &neg).z));
    }

    #[test]
    fn curve_constants() {
        n_times_g_is_infinity(p256());
        n_times_g_is_infinity(p384());
    }

    /// Field product and point doubling cost (cargo test --release -- --ignored --nocapture field_speed).
    #[test]
    #[ignore = "timing; run by hand"]
    fn field_speed() {
        let c = p256();
        let mut x = c.gtab[1].x;
        let t = std::time::Instant::now();
        for _ in 0..1_000_000 {
            x = c.p.mul(&x, &c.gtab[0].y);
        }
        println!(
            "p256 mul {:.1} ns {}",
            t.elapsed().as_secs_f64() * 1e3,
            x[0] & 1
        );
        let mut j = c.jac(&c.gtab[0]);
        let t = std::time::Instant::now();
        for _ in 0..100_000 {
            j = c.dbl(&j);
        }
        println!(
            "p256 dbl {:.1} ns {}",
            t.elapsed().as_secs_f64() * 1e4,
            j.x[0] & 1
        );
    }

    // ---- directed edge cases ----

    fn sc_mul<const N: usize>(c: &Curve<N>, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let n = &c.n;
        n.mont_out(&n.mul(&n.mont_in(a), &n.mont_in(b)))
    }

    fn sc_inv<const N: usize>(c: &Curve<N>, a: &[u64; N]) -> [u64; N] {
        let n = &c.n;
        n.mont_out(&n.inv(&n.mont_in(a)))
    }

    fn sc_add<const N: usize>(c: &Curve<N>, a: &[u64; N], b: &[u64; N]) -> [u64; N] {
        let mut x = *a;
        bn::add_mod(&mut x, b, &c.n.m);
        x
    }

    fn sc_neg<const N: usize>(c: &Curve<N>, a: &[u64; N]) -> [u64; N] {
        let mut x = [0u64; N];
        bn::sub_mod(&mut x, a, &c.n.m);
        x
    }

    fn small<const N: usize>(v: u64) -> [u64; N] {
        let mut x = [0u64; N];
        x[0] = v;
        x
    }

    /// Normal-form affine coordinates, None for infinity.
    fn affine<const N: usize>(c: &Curve<N>, j: &Jac<N>) -> Option<([u64; N], [u64; N])> {
        if bn::is_zero(&j.z) {
            return None;
        }
        let f = &c.p;
        let zi = f.inv(&j.z);
        let zi2 = f.sqr(&zi);
        Some((
            f.mont_out(&f.mul(&j.x, &zi2)),
            f.mont_out(&f.mul(&j.y, &f.mul(&zi2, &zi))),
        ))
    }

    fn to_aff<const N: usize>(c: &Curve<N>, j: &Jac<N>) -> Aff<N> {
        let (x, y) = affine(c, j).expect("finite");
        Aff {
            x: c.p.mont_in(&x),
            y: c.p.mont_in(&y),
        }
    }

    fn be<const N: usize>(a: &[u64; N]) -> Vec<u8> {
        let mut o = vec![0u8; N * 8];
        bn::to_be(a, &mut o);
        o
    }

    /// d*G as an affine point.
    fn mul_g<const N: usize>(c: &Curve<N>, d: &[u64; N]) -> Aff<N> {
        to_aff(c, &c.mul2(d, &[0; N], &c.gtab[0]))
    }

    /// (r, s) for hash value e (< n) under private key d with nonce k.
    fn sign<const N: usize>(
        c: &Curve<N>,
        d: &[u64; N],
        k: &[u64; N],
        e: &[u64; N],
    ) -> ([u64; N], [u64; N]) {
        let (mut x, _) = affine(c, &c.mul2(k, &[0; N], &c.gtab[0])).expect("kG");
        if !c.n.lt_m(&x) {
            bn::sub_assign(&mut x, &c.n.m);
        }
        let s = sc_mul(c, &sc_inv(c, k), &sc_add(c, e, &sc_mul(c, &x, d)));
        (x, s)
    }

    /// u1*G + u2*Q by mul2 equals (u1 + d*u2)*G for Q = d*G: small scalars make the interleaved
    /// loop add equal points (P + P) and opposite points (P + -P) on the way.
    fn mul2_collisions<const N: usize>(c: &Curve<N>) {
        let nm1 = sc_neg(c, &small(1));
        let nm3 = sc_neg(c, &small(3));
        for d in [small::<N>(1), nm1, small(2), small(3), nm3] {
            let q = mul_g(c, &d);
            for u1 in 0..12u64 {
                for u2 in 1..12u64 {
                    let (a, b) = (small::<N>(u1), small::<N>(u2));
                    for (a, b) in [(a, b), (sc_neg(c, &a), b), (a, sc_neg(c, &b))] {
                        let got = affine(c, &c.mul2(&a, &b, &q));
                        let k = sc_add(c, &a, &sc_mul(c, &d, &b));
                        let want = affine(c, &c.mul2(&k, &[0; N], &c.gtab[0]));
                        assert!(got == want, "u1 {u1} u2 {u2}");
                    }
                }
            }
        }
    }

    fn directed<const N: usize>(c: &Curve<N>) {
        mul2_collisions(c);
        let nm1 = sc_neg(c, &small(1));
        let g = c.gtab[0];
        let neg_g = Aff {
            x: g.x,
            y: c.neg_y(&g.y),
        };
        let k = small::<N>(0x1234_5678_9abc_def1);
        // Q = G (d = 1) and Q = -G (d = n - 1): ordinary signatures verify
        for (d, q) in [(small::<N>(1), g), (nm1, neg_g)] {
            let e = small::<N>(0x0bad_cafe);
            let (r, s) = sign(c, &d, &k, &e);
            assert!(c.verify(&q, &be(&e), &be(&r), &be(&s)));
            assert!(!c.verify(&q, &be(&small::<N>(0x0bad_caff)), &be(&r), &be(&s)));
            let other = if d == nm1 { g } else { neg_g };
            assert!(!c.verify(&other, &be(&e), &be(&r), &be(&s)));
        }
        // Q = G with e = r: u1 = u2, so u1*G and u2*Q are the same point (a doubling inside mul2)
        let (r0, _) = sign(c, &small(1), &k, &small(1));
        let s = sc_mul(c, &sc_inv(c, &k), &sc_add(c, &r0, &r0));
        assert!(c.verify(&g, &be(&r0), &be(&r0), &be(&s)), "u1 = u2, Q = G");
        // Q = -G with e = -r: u1 = -u2, u1*G = u2*Q again (sum 2*u1*G)
        let e = sc_neg(c, &r0);
        let (r, s) = sign(c, &nm1, &k, &e);
        assert_eq!(r, r0);
        assert!(
            c.verify(&neg_g, &be(&e), &be(&r), &be(&s)),
            "u1 = -u2, Q = -G"
        );
        // u1*G = -u2*Q: the sum is infinity and never verifies, for any s
        for s in [small::<N>(1), small(2), nm1, k] {
            assert!(
                !c.verify(&neg_g, &be(&r0), &be(&r0), &be(&s)),
                "Q = -G, e = r"
            );
            assert!(
                !c.verify(&g, &be(&sc_neg(c, &r0)), &be(&r0), &be(&s)),
                "Q = G, e = -r"
            );
        }
        // u1 = 0 (e = 0, and e = n which reduces to 0) and the x(R) >= n path: R a point with
        // n <= x(R) < p (its discrete log is unknown, so take Q = R), r = x(R) - n, s = r:
        // u1 = 0, u2 = 1, u1*G + u2*Q = R
        let f = &c.p;
        // from n + 1 (x = n would give r = 0, rejected; on P-384 x = n is on the curve)
        let mut x = c.n.m;
        bn::add_assign(&mut x, &small::<N>(1));
        let mut e14 = f.m; // (p + 1) / 4: p = 3 mod 4 on both curves
        bn::add_assign(&mut e14, &small::<N>(1));
        for i in 0..N {
            e14[i] = (e14[i] >> 2) | if i + 1 < N { e14[i + 1] << 62 } else { 0 };
        }
        let rpt = loop {
            let xm = f.mont_in(&x);
            let three_x = f.add(&f.add(&xm, &xm), &xm);
            let rhs = f.add(&f.sub(&f.mul(&f.sqr(&xm), &xm), &three_x), &c.b);
            let mut y = f.one;
            for i in (0..N * 64).rev() {
                y = f.sqr(&y);
                if (e14[i / 64] >> (i % 64)) & 1 == 1 {
                    y = f.mul(&y, &rhs);
                }
            }
            if f.sqr(&y) == rhs {
                break Aff { x: xm, y };
            }
            bn::add_assign(&mut x, &small::<N>(1));
        };
        assert!(c.on_curve(&rpt), "R on the curve");
        assert!(f.lt_m(&x), "x < p");
        assert!(!c.n.lt_m(&x), "x >= n");
        let mut r = x;
        bn::sub_assign(&mut r, &c.n.m);
        assert!(
            c.verify(&rpt, &be(&[0; N]), &be(&r), &be(&r)),
            "x(R) >= n, u1 = 0"
        );
        assert!(
            c.verify(&rpt, &be(&c.n.m), &be(&r), &be(&r)),
            "e = n reduces to 0"
        );
        assert!(!c.verify(&rpt, &be(&small::<N>(1)), &be(&r), &be(&r)));
        // r = x(R) itself (>= n) is out of range
        assert!(!c.verify(&rpt, &be(&[0; N]), &be(&x), &be(&r)));
        // u1 = 0 on an ordinary key: e = 0, Q = dG, u2*Q = (r/s)*d*G = R needs s = r*d/k
        let d = small::<N>(0x7777_1111);
        let q = mul_g(c, &d);
        let (r, s) = sign(c, &d, &k, &[0; N]);
        assert!(c.verify(&q, &[0u8], &be(&r), &be(&s)), "u1 = 0");
        assert!(!c.verify(&q, &[1u8], &be(&r), &be(&s)));
    }

    #[test]
    fn directed_edge_cases() {
        directed(p256());
        directed(p384());
    }

    #[test]
    fn wnaf_reconstructs() {
        let k: [u64; 4] = [0xdead_beef_1234_5678, u64::MAX, 7, 0x8000_0000_0000_0001];
        let mut d = [0i8; 300];
        let l = Curve::<4>::wnaf(&k, 5, &mut d);
        // sum d_i 2^i as a 5-limb number
        let mut acc = [0u64; 5];
        for i in (0..l).rev() {
            // acc *= 2
            let mut c = 0;
            for w in acc.iter_mut() {
                let nc = *w >> 63;
                *w = (*w << 1) | c;
                c = nc;
            }
            let mut b = [0u64; 5];
            b[0] = d[i].unsigned_abs() as u64;
            if d[i] > 0 {
                bn::add_assign(&mut acc, &b);
            } else if d[i] < 0 {
                bn::sub_assign(&mut acc, &b);
            }
            assert!(d[i] == 0 || (d[i] & 1 == 1 && d[i].abs() < 16));
        }
        assert_eq!(&acc[..4], &k);
        assert_eq!(acc[4], 0);
    }
}
