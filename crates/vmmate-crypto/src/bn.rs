// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crypto/LICENSE)
//! Montgomery arithmetic on little-endian u64 limbs (docs/designs/crypto-bcrypt.md §8).
//!
//! Written from Koç, Acar, Kaliski, "Analyzing and comparing Montgomery multiplication algorithms"
//! (IEEE Micro 1996, the CIOS method) and the Handbook of Applied Cryptography ch. 14. Only public
//! values pass through here (RSA public keys and signatures, curve points being verified): the code
//! is not constant time and must never be used on secrets.
//!
//! On aarch64 the 64x64->128 products compile to `mul` + `umulh`.

#![allow(
    clippy::needless_range_loop,
    reason = "limb loops index several arrays in lock step"
)]

use core::cmp::Ordering;

#[inline(always)]
fn mac(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    // a*b + acc + carry <= (2^64-1)^2 + 2(2^64-1) = 2^128 - 1: no overflow
    let t = u128::from(a) * u128::from(b) + u128::from(acc) + u128::from(carry);
    (t as u64, (t >> 64) as u64)
}

#[inline(always)]
fn adc(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let t = u128::from(a) + u128::from(b) + u128::from(carry);
    (t as u64, (t >> 64) as u64)
}

/// `a` compared with `b` (same length), most significant limb first.
#[must_use]
pub fn cmp(a: &[u64], b: &[u64]) -> Ordering {
    debug_assert_eq!(a.len(), b.len());
    for i in (0..a.len()).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    Ordering::Equal
}

/// `a -= b` (same length); returns the borrow.
pub fn sub_assign(a: &mut [u64], b: &[u64]) -> u64 {
    debug_assert_eq!(a.len(), b.len());
    let mut borrow = 0u64;
    for i in 0..a.len() {
        let (d1, b1) = a[i].overflowing_sub(b[i]);
        let (d2, b2) = d1.overflowing_sub(borrow);
        a[i] = d2;
        borrow = u64::from(b1 | b2);
    }
    borrow
}

/// `a += b` (same length); returns the carry.
pub fn add_assign(a: &mut [u64], b: &[u64]) -> u64 {
    debug_assert_eq!(a.len(), b.len());
    let mut c = 0u64;
    for i in 0..a.len() {
        let (s, c1) = adc(a[i], b[i], c);
        a[i] = s;
        c = c1;
    }
    c
}

#[must_use]
pub fn is_zero(a: &[u64]) -> bool {
    a.iter().all(|&x| x == 0)
}

/// Big-endian bytes -> `limbs` little-endian limbs. None when the value does not fit.
#[must_use]
pub fn from_be(bytes: &[u8], limbs: usize) -> Option<Vec<u64>> {
    let mut out = vec![0u64; limbs];
    from_be_into(bytes, &mut out).then_some(out)
}

/// Big-endian bytes into `out` (zero-extended); false when the value does not fit.
pub fn from_be_into(bytes: &[u8], out: &mut [u64]) -> bool {
    let nz = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    let b = &bytes[nz..];
    if b.len() > out.len() * 8 {
        return false;
    }
    out.fill(0);
    for (i, &byte) in b.iter().rev().enumerate() {
        out[i / 8] |= u64::from(byte) << ((i % 8) * 8);
    }
    true
}

/// Little-endian limbs -> big-endian bytes of length `out.len()` (the value must fit).
pub fn to_be(limbs: &[u64], out: &mut [u8]) {
    let n = out.len();
    for (i, o) in out.iter_mut().rev().enumerate() {
        let w = i / 8;
        *o = if w < limbs.len() {
            (limbs[w] >> ((i % 8) * 8)) as u8
        } else {
            0
        };
    }
    debug_assert!(limbs.len() * 8 <= n || limbs[n.div_ceil(8)..].iter().all(|&x| x == 0));
}

/// Number of significant bits.
#[must_use]
pub fn bits(a: &[u64]) -> usize {
    for i in (0..a.len()).rev() {
        if a[i] != 0 {
            return i * 64 + 64 - a[i].leading_zeros() as usize;
        }
    }
    0
}

/// -n0^-1 mod 2^64 for odd n0 (Newton iteration: each step doubles the correct low bits).
#[must_use]
pub const fn neg_inv64(n0: u64) -> u64 {
    let mut x = n0; // correct to 3 bits for odd n0 (n0 * n0 = 1 mod 8)
    let mut i = 0;
    while i < 5 {
        x = x.wrapping_mul(2u64.wrapping_sub(n0.wrapping_mul(x)));
        i += 1;
    }
    x.wrapping_neg()
}

/// The CIOS Montgomery product t = a*b*2^(-64L) mod n into `out`, with `t` scratch of L+2
/// limbs. a, b < n; n odd; all slices of length L.
#[inline(always)]
pub fn mont_mul_into(out: &mut [u64], a: &[u64], b: &[u64], n: &[u64], n0: u64, t: &mut [u64]) {
    let l = n.len();
    // real asserts: they let the optimiser drop the bounds checks in the loops below
    assert!(l > 0 && a.len() == l && b.len() == l && out.len() == l && t.len() >= l + 2);
    let t = &mut t[..l + 1];
    t.fill(0);
    // FIOS form of CIOS: the product row and the reduction row in one pass over t (two carry
    // chains), the result shifted down one limb as it is written
    for &bi in b {
        let (x0, mut c1) = mac(t[0], a[0], bi, 0);
        let m = x0.wrapping_mul(n0);
        let (_, mut c2) = mac(x0, m, n[0], 0);
        for j in 1..l {
            let (x, k1) = mac(t[j], a[j], bi, c1);
            let (y, k2) = mac(x, m, n[j], c2);
            t[j - 1] = y;
            c1 = k1;
            c2 = k2;
        }
        let z = u128::from(t[l]) + u128::from(c1) + u128::from(c2);
        t[l - 1] = z as u64;
        t[l] = (z >> 64) as u64;
    }
    // t < 2n
    if t[l] != 0 || cmp(&t[..l], n) != Ordering::Less {
        sub_assign(&mut t[..l], n);
    }
    out.copy_from_slice(&t[..l]);
}

/// `x = 2x mod n` (x < n).
pub fn double_mod(x: &mut [u64], n: &[u64]) {
    let mut carry = 0u64;
    for v in x.iter_mut() {
        let nc = *v >> 63;
        *v = (*v << 1) | carry;
        carry = nc;
    }
    if carry != 0 || cmp(x, n) != Ordering::Less {
        sub_assign(x, n);
    }
}

/// `x = (x + y) mod n` (x, y < n).
pub fn add_mod(x: &mut [u64], y: &[u64], n: &[u64]) {
    let c = add_assign(x, y);
    if c != 0 || cmp(x, n) != Ordering::Less {
        sub_assign(x, n);
    }
}

/// `x = (x - y) mod n` (x, y < n).
pub fn sub_mod(x: &mut [u64], y: &[u64], n: &[u64]) {
    if sub_assign(x, y) != 0 {
        add_assign(x, n);
    }
}

/// R^2 mod n for R = 2^(64L), n odd with its top limb nonzero.
///
/// The Montgomery form of 2^a is 2^a*R; squaring it in the Montgomery domain gives the form of
/// 2^(2a), doubling it the form of 2^(a+1). R^2 is the form of 2^(64L), reached from R mod n by an
/// addition chain over the bits of 64L: about log2(64L) products and as many doublings, instead
/// of 64L doublings of L limbs.
#[must_use]
pub fn r_squared(n: &[u64], n0: u64) -> Vec<u64> {
    let l = n.len();
    // R mod n: 2^(bits-1) < n, doubled up to 2^(64L)
    let nb = bits(n);
    let mut x = vec![0u64; l];
    x[(nb - 1) / 64] = 1u64 << ((nb - 1) % 64);
    for _ in 0..(64 * l - (nb - 1)) {
        double_mod(&mut x, n);
    }
    // x is now the form of 2^0; walk the bits of 64L from the top
    let target = 64 * l;
    let mut t = vec![0u64; l + 2];
    let mut y = vec![0u64; l];
    let top = usize::BITS - 1 - target.leading_zeros();
    // a = 1
    double_mod(&mut x, n);
    for bit in (0..top).rev() {
        mont_mul_into(&mut y, &x, &x, n, n0, &mut t);
        core::mem::swap(&mut x, &mut y);
        if (target >> bit) & 1 == 1 {
            double_mod(&mut x, n);
        }
    }
    x
}

/// `t += a * b` over `a.len()` limbs; returns the carry limb.
#[inline(always)]
fn addmul_1(t: &mut [u64], a: &[u64], b: u64) -> u64 {
    assert!(t.len() >= a.len());
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    let (mut c, done) = {
        let blocks = a.len() / 4;
        if blocks > 0 {
            // SAFETY: `blocks` * 4 limbs of `a` are read and of `t` read and written (t.len() >=
            // a.len() checked above); general registers only (none of the ones ARM64EC reserves:
            // the allocator picks them); the flags are clobbered (no preserves_flags).
            (
                unsafe { addmul_1_x4(t.as_mut_ptr(), a.as_ptr(), blocks, b) },
                blocks * 4,
            )
        } else {
            (0u64, 0)
        }
    };
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
    let (mut c, done) = (0u64, 0usize);
    for (ti, &ai) in t[done..].iter_mut().zip(&a[done..]) {
        let (lo, hi) = mac(*ti, ai, b, c);
        *ti = lo;
        c = hi;
    }
    c
}

/// `t[..4k] += a[..4k] * b`, four limbs per iteration (the products first, then two carry-flag
/// chains, as GMP's arm64 addmul_1 does); returns the carry limb.
///
/// # Safety
/// `t` and `a` hold `4 * blocks` limbs (`blocks` >= 1); `t` is writable and does not overlap `a`.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
unsafe fn addmul_1_x4(t: *mut u64, a: *const u64, blocks: usize, b: u64) -> u64 {
    let c: u64;
    // SAFETY: the caller's buffers; the loop runs `blocks` times over 32 bytes of each.
    unsafe {
        core::arch::asm!(
            "mov {c}, xzr",
            "2:",
            "ldp {a0}, {a1}, [{ap}], #16",
            "ldp {a2}, {a3}, [{ap}], #16",
            "umulh {h0}, {a0}, {b}",
            "mul {a0}, {a0}, {b}",
            "umulh {h1}, {a1}, {b}",
            "mul {a1}, {a1}, {b}",
            "umulh {h2}, {a2}, {b}",
            "mul {a2}, {a2}, {b}",
            "umulh {h3}, {a3}, {b}",
            "mul {a3}, {a3}, {b}",
            // the four products' low words + the carries: lo0 + c, lo1 + h0, lo2 + h1, lo3 + h2
            "adds {a0}, {a0}, {c}",
            "adcs {a1}, {a1}, {h0}",
            "adcs {a2}, {a2}, {h1}",
            "adcs {a3}, {a3}, {h2}",
            "adc {c}, {h3}, xzr",
            // + t
            "ldp {h0}, {h1}, [{tp}]",
            "ldp {h2}, {h3}, [{tp}, #16]",
            "adds {h0}, {h0}, {a0}",
            "adcs {h1}, {h1}, {a1}",
            "adcs {h2}, {h2}, {a2}",
            "adcs {h3}, {h3}, {a3}",
            "adc {c}, {c}, xzr",
            "stp {h0}, {h1}, [{tp}], #16",
            "stp {h2}, {h3}, [{tp}], #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            ap = inout(reg) a => _,
            tp = inout(reg) t => _,
            n = inout(reg) blocks => _,
            b = in(reg) b,
            c = out(reg) c,
            a0 = out(reg) _,
            a1 = out(reg) _,
            a2 = out(reg) _,
            a3 = out(reg) _,
            h0 = out(reg) _,
            h1 = out(reg) _,
            h2 = out(reg) _,
            h3 = out(reg) _,
            options(nostack),
        );
    }
    c
}

/// `t[..L] += a * (b0 + b1 * 2^64)` over L = `a.len()` >= 1 limbs; returns the two limbs above
/// (the value at limbs L and L + 1; t < B^L and a * (b0 + b1 B) < B^(L+2), so two suffice).
///
/// Two rows per pass over t: the single-row kernel is bound by its one carry
/// chain (about 1.5 cycles per limb on M2, measured), two rows with four independent carry chains
/// reach the multiplier's bound (2 mul/umulh per cycle).
#[inline(always)]
fn addmul_2(t: &mut [u64], a: &[u64], b0: u64, b1: u64) -> (u64, u64) {
    let l = a.len();
    assert!(l >= 1 && t.len() >= l);
    // column 0: a0*b0 only (row B starts one limb up)
    let v = u128::from(t[0]) + u128::from(a[0]) * u128::from(b0);
    t[0] = v as u64;
    // what is owed to the next column: row A's high word with its carry, row B's, the two
    // t-chains' carry bits (all summed in the Rust tail)
    #[cfg_attr(
        not(any(target_arch = "aarch64", target_arch = "arm64ec")),
        allow(unused_mut, reason = "the asm kernel updates them on Arm only")
    )]
    let (mut ca, mut cb, mut cta, mut ctb) = ((v >> 64) as u64, 0u64, 0u64, 0u64);
    let mut j = 1;
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    {
        let blocks = (l - 1) / 4;
        if blocks > 0 {
            // SAFETY: columns 1 .. 1 + 4*blocks <= L of t are read and written, a[0 .. 4*blocks + 1]
            // read (row B reads a[j-1] at most one limb below the block); t.len() >= L checked;
            // general registers only, flags clobbered.
            unsafe {
                addmul_2_x4(
                    t.as_mut_ptr().add(1),
                    a.as_ptr().add(1),
                    blocks,
                    b0,
                    b1,
                    &mut ca,
                    &mut cb,
                    &mut cta,
                    &mut ctb,
                );
            }
            j += 4 * blocks;
        }
    }
    let mut pend = u128::from(ca) + u128::from(cb) + u128::from(cta) + u128::from(ctb);
    while j < l {
        let pa = u128::from(a[j]) * u128::from(b0);
        let pb = u128::from(a[j - 1]) * u128::from(b1);
        let acc = u128::from(t[j])
            + (pa & u128::from(u64::MAX))
            + (pb & u128::from(u64::MAX))
            + (pend & u128::from(u64::MAX));
        t[j] = acc as u64;
        pend = (acc >> 64) + (pend >> 64) + (pa >> 64) + (pb >> 64);
        j += 1;
    }
    let pb = u128::from(a[l - 1]) * u128::from(b1);
    let top = pend + (pb & u128::from(u64::MAX));
    let hi = (top >> 64) + (pb >> 64);
    debug_assert!(hi >> 64 == 0);
    (top as u64, hi as u64)
}

/// Columns j .. j + 4k of [`addmul_2`]: `t` points at column j, `a` at a[j] (a[j-1] readable);
/// the four carries in and out.
///
/// # Safety
/// `t` holds `4 * blocks` writable limbs, `a` points one limb above a readable array and holds
/// `4 * blocks` limbs; no overlap.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
#[allow(clippy::too_many_arguments, reason = "the kernel's carry state")]
unsafe fn addmul_2_x4(
    t: *mut u64,
    a: *const u64,
    blocks: usize,
    b0: u64,
    b1: u64,
    ca: &mut u64,
    cb: &mut u64,
    cta: &mut u64,
    ctb: &mut u64,
) {
    // SAFETY: the caller's buffers; the loop runs `blocks` times over 32 bytes of each, plus one
    // limb below `a` each time (a[j-1]). 21 general registers (ARM64EC leaves 22 to the
    // allocator); per block: row A (a[j..j+4] * b0) and row B (a[j-1..j+3] * b1) products, each
    // row's lo+hi chain carrying its own high word, then two t-chains whose carry bits are kept
    // in registers (cmp x, #1 restores C) so no chain waits on another across blocks.
    unsafe {
        core::arch::asm!(
            "2:",
            "ldp {a0}, {a1}, [{ap}], #16",
            "ldp {a2}, {a3}, [{ap}], #16",
            "mul {x0}, {a0}, {b0}",
            "umulh {y0}, {a0}, {b0}",
            "mul {x1}, {a1}, {b0}",
            "umulh {y1}, {a1}, {b0}",
            "mul {x2}, {a2}, {b0}",
            "umulh {y2}, {a2}, {b0}",
            "mul {x3}, {a3}, {b0}",
            "umulh {y3}, {a3}, {b0}",
            // row A: (x0 + ca, x1 + y0, x2 + y1, x3 + y2), ca = y3 + C
            "adds {x0}, {x0}, {ca}",
            "adcs {x1}, {x1}, {y0}",
            "adcs {x2}, {x2}, {y1}",
            "adcs {x3}, {x3}, {y2}",
            "adc {ca}, {y3}, xzr",
            // t += row A
            "ldp {y0}, {y1}, [{tp}]",
            "ldp {y2}, {y3}, [{tp}, #16]",
            "cmp {cta}, #1",
            "adcs {y0}, {y0}, {x0}",
            "adcs {y1}, {y1}, {x1}",
            "adcs {y2}, {y2}, {x2}",
            "adcs {y3}, {y3}, {x3}",
            "cset {cta}, cs",
            // row B on a[j-1], a[j], a[j+1], a[j+2] (a[j-1] reloaded into a3; highs into a3, a0..a2)
            "ldur {a3}, [{ap}, #-40]",
            "mul {x0}, {a3}, {b1}",
            "umulh {a3}, {a3}, {b1}",
            "mul {x1}, {a0}, {b1}",
            "umulh {a0}, {a0}, {b1}",
            "mul {x2}, {a1}, {b1}",
            "umulh {a1}, {a1}, {b1}",
            "mul {x3}, {a2}, {b1}",
            "umulh {a2}, {a2}, {b1}",
            "adds {x0}, {x0}, {cb}",
            "adcs {x1}, {x1}, {a3}",
            "adcs {x2}, {x2}, {a0}",
            "adcs {x3}, {x3}, {a1}",
            "adc {cb}, {a2}, xzr",
            // t += row B
            "cmp {ctb}, #1",
            "adcs {y0}, {y0}, {x0}",
            "adcs {y1}, {y1}, {x1}",
            "adcs {y2}, {y2}, {x2}",
            "adcs {y3}, {y3}, {x3}",
            "cset {ctb}, cs",
            "stp {y0}, {y1}, [{tp}], #16",
            "stp {y2}, {y3}, [{tp}], #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            ap = inout(reg) a => _,
            tp = inout(reg) t => _,
            n = inout(reg) blocks => _,
            b0 = in(reg) b0,
            b1 = in(reg) b1,
            ca = inout(reg) *ca,
            cb = inout(reg) *cb,
            cta = inout(reg) *cta,
            ctb = inout(reg) *ctb,
            a0 = out(reg) _,
            a1 = out(reg) _,
            a2 = out(reg) _,
            a3 = out(reg) _,
            x0 = out(reg) _,
            x1 = out(reg) _,
            x2 = out(reg) _,
            x3 = out(reg) _,
            y0 = out(reg) _,
            y1 = out(reg) _,
            y2 = out(reg) _,
            y3 = out(reg) _,
            options(nostack),
        );
    }
}

/// The full product a*b into `t` (2L limbs, overwritten): operand scanning, two rows per pass
/// ([`addmul_2`]), a last odd row by [`addmul_1`].
fn mul_wide(t: &mut [u64], a: &[u64], b: &[u64]) {
    let l = a.len();
    assert!(b.len() == l && t.len() >= 2 * l);
    t[..2 * l].fill(0);
    let mut i = 0;
    while i + 1 < l {
        // limbs i + l and i + l + 1 are still zero
        let (c0, c1) = addmul_2(&mut t[i..i + l], a, b[i], b[i + 1]);
        t[i + l] = c0;
        t[i + l + 1] = c1;
        i += 2;
    }
    if i < l {
        t[i + l] = addmul_1(&mut t[i..i + l], a, b[i]);
    }
}

/// `t[at..] += v` with the carry propagated (the caller knows the sum fits in t).
fn add_at(t: &mut [u64], at: usize, v: u128) {
    let s = u128::from(t[at]) + (v & u128::from(u64::MAX));
    t[at] = s as u64;
    let mut c = (s >> 64) + (v >> 64);
    let mut k = at + 1;
    while c != 0 {
        let s = u128::from(t[k]) + c;
        t[k] = s as u64;
        c = s >> 64;
        k += 1;
    }
}

/// The square a^2 into `t` (2L limbs, overwritten): the off-diagonal products once, doubled, plus
/// the diagonal (HAC 14.16): about L^2/2 products instead of L^2.
fn sqr_wide(t: &mut [u64], a: &[u64]) {
    let l = a.len();
    assert!(l > 0 && t.len() >= 2 * l);
    t[..2 * l].fill(0);
    // rows i and i + 1 together: a[i+2..]*a[i] at 2i+2 and a[i+2..]*a[i+1] at 2i+3 by addmul_2
    // (limbs i + l, i + l + 1 still zero), then the one product a[i]*a[i+1] at 2i+1
    let mut i = 0;
    while i + 2 < l {
        let (c0, c1) = addmul_2(&mut t[2 * i + 2..i + l], &a[i + 2..], a[i], a[i + 1]);
        t[i + l] = c0;
        t[i + l + 1] = c1;
        add_at(t, 2 * i + 1, u128::from(a[i]) * u128::from(a[i + 1]));
        i += 2;
    }
    if i + 1 < l {
        t[i + l] = addmul_1(&mut t[2 * i + 1..i + l], &a[i + 1..], a[i]);
    }
    // double and add the diagonal a[i]^2 at 2i, one pass: `sh` is the bit shifted out of the
    // limb below, `c` the addition's carry
    let mut sh = 0u64;
    let mut c = 0u64;
    for (i, &ai) in a.iter().enumerate() {
        let (lo, hi) = (t[2 * i], t[2 * i + 1]);
        let dlo = (lo << 1) | sh;
        let dhi = (hi << 1) | (lo >> 63);
        sh = hi >> 63;
        let sq = u128::from(ai) * u128::from(ai);
        let (s0, c0) = adc(dlo, sq as u64, c);
        let (s1, c1) = adc(dhi, (sq >> 64) as u64, c0);
        t[2 * i] = s0;
        t[2 * i + 1] = s1;
        c = c1;
    }
    debug_assert!(sh == 0 && c == 0);
}

/// Squarings of at least this many limbs split once more (Karatsuba); below it [`sqr_wide`].
/// Measured (kernel_speed / product_speed): see docs/designs/crypto-bcrypt.md §10.
pub const KARATSUBA_SQR: usize = 120;

/// Scratch limbs [`sqr_k`] needs for an `l`-limb square.
#[must_use]
pub const fn sqr_scratch(l: usize) -> usize {
    if l < KARATSUBA_SQR {
        0
    } else {
        let h = l.div_ceil(2);
        5 * h + 1 + sqr_scratch(h)
    }
}

/// The square a^2 into `t` (2L limbs, overwritten) by Karatsuba (a = a1*B^h + a0:
/// a^2 = a1^2 B^2h + (a0^2 + a1^2 - (a0 - a1)^2) B^h + a0^2, three half-size squares instead of
/// four), recursing while L >= [`KARATSUBA_SQR`]. `scratch` holds [`sqr_scratch`]`(L)` limbs.
pub fn sqr_k(t: &mut [u64], a: &[u64], scratch: &mut [u64]) {
    let l = a.len();
    if l < KARATSUBA_SQR {
        sqr_wide(t, a);
        return;
    }
    let h = l.div_ceil(2);
    let lh = l - h; // a1's length, h - 1 or h
    assert!(t.len() >= 2 * l && scratch.len() >= sqr_scratch(l) && lh >= 1);
    let (a0, a1) = a.split_at(h);
    let (d, rest) = scratch.split_at_mut(h);
    let (zm, rest) = rest.split_at_mut(2 * h);
    let (mid, rest) = rest.split_at_mut(2 * h + 1);
    // d = |a0 - a1| (a1 zero-extended to h limbs)
    let mut a1_lt = false;
    for i in (0..h).rev() {
        let y = if i < lh { a1[i] } else { 0 };
        if a0[i] != y {
            a1_lt = a0[i] < y;
            break;
        }
    }
    let mut borrow = 0u64;
    for i in 0..h {
        let y = if i < lh { a1[i] } else { 0 };
        let (x, z) = if a1_lt { (y, a0[i]) } else { (a0[i], y) };
        let (d1, b1) = x.overflowing_sub(z);
        let (d2, b2) = d1.overflowing_sub(borrow);
        d[i] = d2;
        borrow = u64::from(b1 | b2);
    }
    debug_assert_eq!(borrow, 0);
    sqr_k(zm, d, rest);
    {
        let (lo, hi) = t[..2 * l].split_at_mut(2 * h);
        sqr_k(lo, a0, rest);
        sqr_k(hi, a1, rest);
    }
    // mid = z0 + z2 - zm (>= 0, 2h + 1 limbs)
    let mut c: i128 = 0;
    for i in 0..2 * h {
        let z2 = if i < 2 * lh { t[2 * h + i] } else { 0 };
        c += i128::from(t[i]) + i128::from(z2) - i128::from(zm[i]);
        mid[i] = c as u64;
        c >>= 64;
    }
    debug_assert!(c >= 0);
    mid[2 * h] = c as u64;
    // t += mid * B^h (the sum is a^2 < B^2L: no carry leaves t)
    let mut carry = 0u64;
    for i in 0..=2 * h {
        let (s1, c1) = adc(t[h + i], mid[i], carry);
        t[h + i] = s1;
        carry = c1;
    }
    let mut i = 3 * h + 1;
    while carry != 0 && i < 2 * l {
        let (s1, c1) = t[i].overflowing_add(carry);
        t[i] = s1;
        carry = u64::from(c1);
        i += 1;
    }
    debug_assert_eq!(carry, 0);
}

/// Montgomery reduction: `out = t * R^-1 mod n` for t < n*R held in `t` (2L limbs, destroyed).
fn redc(out: &mut [u64], t: &mut [u64], n: &[u64], n0: u64) {
    let l = n.len();
    assert!(l > 0 && out.len() == l && t.len() >= 2 * l);
    let mut top = 0u64;
    let mut i = 0;
    // two rows per pass: m_i from t[i], m_(i+1) from t[i+1] as row i leaves it (only n[0], n[1]
    // of row i reach limb i + 1)
    while l >= 2 && i + 1 < l {
        let m0 = t[i].wrapping_mul(n0);
        let k = (u128::from(t[i]) + u128::from(m0) * u128::from(n[0])) >> 64;
        let w = u128::from(t[i + 1]) + u128::from(m0) * u128::from(n[1]) + k;
        let m1 = (w as u64).wrapping_mul(n0);
        let (c0, c1) = addmul_2(&mut t[i..i + l], n, m0, m1);
        debug_assert!(t[i] == 0 && t[i + 1] == 0);
        // the two carry limbs and the previous rows' overflow belong at limbs i + l, i + l + 1
        let s0 = u128::from(t[i + l]) + u128::from(c0) + u128::from(top);
        t[i + l] = s0 as u64;
        let s1 = u128::from(t[i + l + 1]) + u128::from(c1) + (s0 >> 64);
        t[i + l + 1] = s1 as u64;
        top = (s1 >> 64) as u64;
        i += 2;
    }
    if i < l {
        let m = t[i].wrapping_mul(n0);
        let c = addmul_1(&mut t[i..i + l], n, m);
        // this row's carry and the previous rows' overflow both belong at limb i + l
        let s = u128::from(t[i + l]) + u128::from(c) + u128::from(top);
        t[i + l] = s as u64;
        top = (s >> 64) as u64;
    }
    // t / R < 2n
    let r = &mut t[l..2 * l];
    if top != 0 || cmp(r, n) != Ordering::Less {
        sub_assign(r, n);
    }
    out.copy_from_slice(r);
}

/// (u1*B + u0) / d and the remainder for a normalised d (top bit set), u1 < d, with `v` its
/// reciprocal floor((B^2 - 1) / d) - B (Moller, Granlund, "Improved division by invariant
/// integers", IEEE TC 2011, algorithm 4).
#[inline(always)]
fn div_2by1(u1: u64, u0: u64, d: u64, v: u64) -> (u64, u64) {
    debug_assert!(d >> 63 == 1 && u1 < d);
    let q = u128::from(v) * u128::from(u1) + ((u128::from(u1) << 64) | u128::from(u0));
    let mut q1 = ((q >> 64) as u64).wrapping_add(1);
    let q0 = q as u64;
    let mut r = u0.wrapping_sub(q1.wrapping_mul(d));
    if r > q0 {
        q1 = q1.wrapping_sub(1);
        r = r.wrapping_add(d);
    }
    if r >= d {
        q1 += 1;
        r -= d;
    }
    (q1, r)
}

/// `t -= a * b` over `a.len()` limbs; returns the borrow limb (to subtract at limb a.len()).
#[inline(always)]
fn submul_1(t: &mut [u64], a: &[u64], b: u64) -> u64 {
    assert!(t.len() >= a.len());
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    let (mut c, done) = {
        let blocks = a.len() / 4;
        if blocks > 0 {
            // SAFETY: as addmul_1: `blocks` * 4 limbs of `a` read, of `t` read and written.
            (
                unsafe { submul_1_x4(t.as_mut_ptr(), a.as_ptr(), blocks, b) },
                blocks * 4,
            )
        } else {
            (0u64, 0)
        }
    };
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
    let (mut c, done) = (0u64, 0usize);
    for (ti, &ai) in t[done..].iter_mut().zip(&a[done..]) {
        let p = u128::from(ai) * u128::from(b) + u128::from(c);
        let (x, under) = ti.overflowing_sub(p as u64);
        *ti = x;
        c = ((p >> 64) as u64) + u64::from(under);
    }
    c
}

/// `t[..4k] -= a[..4k] * b` (the [`addmul_1_x4`] shape with a subtracting second chain).
///
/// # Safety
/// As [`addmul_1_x4`].
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
unsafe fn submul_1_x4(t: *mut u64, a: *const u64, blocks: usize, b: u64) -> u64 {
    let c: u64;
    // SAFETY: the caller's buffers; the loop runs `blocks` times over 32 bytes of each.
    unsafe {
        core::arch::asm!(
            "mov {c}, xzr",
            "2:",
            "ldp {a0}, {a1}, [{ap}], #16",
            "ldp {a2}, {a3}, [{ap}], #16",
            "umulh {h0}, {a0}, {b}",
            "mul {a0}, {a0}, {b}",
            "umulh {h1}, {a1}, {b}",
            "mul {a1}, {a1}, {b}",
            "umulh {h2}, {a2}, {b}",
            "mul {a2}, {a2}, {b}",
            "umulh {h3}, {a3}, {b}",
            "mul {a3}, {a3}, {b}",
            "adds {a0}, {a0}, {c}",
            "adcs {a1}, {a1}, {h0}",
            "adcs {a2}, {a2}, {h1}",
            "adcs {a3}, {a3}, {h2}",
            "adc {c}, {h3}, xzr",
            // t - the products (C clear = borrow)
            "ldp {h0}, {h1}, [{tp}]",
            "ldp {h2}, {h3}, [{tp}, #16]",
            "subs {h0}, {h0}, {a0}",
            "sbcs {h1}, {h1}, {a1}",
            "sbcs {h2}, {h2}, {a2}",
            "sbcs {h3}, {h3}, {a3}",
            "cinc {c}, {c}, cc",
            "stp {h0}, {h1}, [{tp}], #16",
            "stp {h2}, {h3}, [{tp}], #16",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            ap = inout(reg) a => _,
            tp = inout(reg) t => _,
            n = inout(reg) blocks => _,
            b = in(reg) b,
            c = out(reg) c,
            a0 = out(reg) _,
            a1 = out(reg) _,
            a2 = out(reg) _,
            a3 = out(reg) _,
            h0 = out(reg) _,
            h1 = out(reg) _,
            h2 = out(reg) _,
            h3 = out(reg) _,
            options(nostack),
        );
    }
    c
}

/// `2^(128L) mod n` (R^2) by one long division (Knuth, TAOCP vol. 2, 4.3.1 algorithm D) instead of
/// a chain of Montgomery products: about one product's work. n has L >= 2 limbs, top limb nonzero.
fn r_squared_div(n: &[u64]) -> Vec<u64> {
    let l = n.len();
    let mut out = vec![0u64; l];
    let mut scratch = vec![0u64; 3 * l + 3];
    rem_shifted_into(&mut out, &[1], 2 * l, n, &mut scratch);
    out
}

/// Scratch limbs [`rem_shifted_into`] needs for an `xl`-limb x shifted by `shift` limbs, modulus
/// `l` limbs.
#[must_use]
pub const fn rem_scratch(l: usize, xl: usize, shift: usize) -> usize {
    l + xl + shift + 2
}

/// `out = x * B^shift mod n` (n >= 2 limbs, top limb nonzero; x * B^shift at least as long as n)
/// by schoolbook division (Knuth D, one quotient limb per row, Moller-Granlund 2-by-1 reciprocal:
/// one u128 division per call, asm `submul_1` rows). This is GMP's way into the Montgomery domain
/// (`redcify`: b * B^L mod n): about one L x L product, where a multiply by R^2 + REDC costs two
/// and R^2 itself one more division per key. `scratch`: [`rem_scratch`] limbs.
fn rem_shifted_into(out: &mut [u64], x: &[u64], shift: usize, n: &[u64], scratch: &mut [u64]) {
    let l = n.len();
    let xl = x.len();
    let ulen = xl + shift + 2;
    assert!(l >= 2 && n[l - 1] != 0 && out.len() == l && xl + shift + 1 >= l);
    assert!(scratch.len() >= rem_scratch(l, xl, shift));
    let s = n[l - 1].leading_zeros();
    let (d, rest) = scratch.split_at_mut(l);
    let u = &mut rest[..ulen];
    // normalised divisor (top bit set) and dividend (x * B^shift) << s, top limb zero
    d.copy_from_slice(n);
    u.fill(0);
    u[shift..shift + xl].copy_from_slice(x);
    if s > 0 {
        for i in (1..l).rev() {
            d[i] = (d[i] << s) | (d[i - 1] >> (64 - s));
        }
        d[0] <<= s;
        for i in (shift + 1..=shift + xl).rev() {
            u[i] = (u[i] << s) | (u[i - 1] >> (64 - s));
        }
        u[shift] <<= s;
    }
    let (dh, dl) = (d[l - 1], u128::from(d[l - 2]));
    // the 2-by-1 reciprocal of dh (Moller-Granlund 2011): one u128 division here instead of one
    // per quotient limb
    let v = (u128::MAX / u128::from(dh) - (1u128 << 64)) as u64;
    let b = 1u128 << 64;
    for j in (0..ulen - l).rev() {
        let (top, next) = (u[j + l], u[j + l - 1]);
        // u[j+l] <= dh (the running remainder is < d): q = B - 1 when equal
        let (mut qhat, mut rhat) = if top >= dh {
            debug_assert_eq!(top, dh);
            let q = u128::from(u64::MAX);
            (
                q,
                ((u128::from(top) << 64) | u128::from(next)) - q * u128::from(dh),
            )
        } else {
            let (q, r) = div_2by1(top, next, dh, v);
            (u128::from(q), u128::from(r))
        };
        while rhat < b && qhat * dl > ((rhat << 64) | u128::from(u[j + l - 2])) {
            qhat -= 1;
            rhat += u128::from(dh);
        }
        if qhat == 0 {
            continue;
        }
        // u[j..=j+l] -= qhat * d
        let bw = submul_1(&mut u[j..j + l], d, qhat as u64);
        let (x, under) = u[j + l].overflowing_sub(bw);
        u[j + l] = x;
        if under {
            // qhat was one too large: add d back
            let mut c = 0u64;
            for i in 0..l {
                let (s1, c1) = adc(u[i + j], d[i], c);
                u[i + j] = s1;
                c = c1;
            }
            u[j + l] = u[j + l].wrapping_add(c);
        }
    }
    // remainder u[0..l] >> s
    out.copy_from_slice(&u[..l]);
    if s > 0 {
        for i in 0..l - 1 {
            out[i] = (out[i] >> s) | (out[i + 1] << (64 - s));
        }
        out[l - 1] >>= s;
    }
}

/// An odd modulus with its Montgomery constant n0' (variable size: RSA). No R^2: a base enters the
/// Montgomery domain by one division (GMP's `redcify`), so an import is a parse plus n0'.
#[derive(Clone)]
pub struct Modulus {
    pub n: Vec<u64>,
    pub n0: u64,
}

impl Modulus {
    /// None unless `n` is odd and > 1. Leading zero limbs are trimmed.
    #[must_use]
    pub fn new(mut n: Vec<u64>) -> Option<Self> {
        while n.len() > 1 && n[n.len() - 1] == 0 {
            n.pop();
        }
        if n.is_empty() || n[0] & 1 == 0 || (n.len() == 1 && n[0] == 1) {
            return None;
        }
        let n0 = neg_inv64(n[0]);
        Some(Self { n, n0 })
    }

    #[must_use]
    pub fn limbs(&self) -> usize {
        self.n.len()
    }

    /// R^2 mod n (tests, benchmarks: the conversion oracle).
    #[must_use]
    pub fn r_squared(&self) -> Vec<u64> {
        if self.n.len() >= 2 {
            r_squared_div(&self.n)
        } else {
            r_squared(&self.n, self.n0)
        }
    }

    /// `out = x * R mod n` for x < n (the Montgomery form of x). `scratch`: [`Self::to_mont_scratch`].
    pub fn to_mont_into(&self, out: &mut [u64], x: &[u64], scratch: &mut [u64]) {
        let l = self.limbs();
        if l == 1 {
            out[0] = ((u128::from(x[0]) << 64) % u128::from(self.n[0])) as u64;
        } else {
            rem_shifted_into(out, &x[..l], l, &self.n, scratch);
        }
    }

    /// Scratch limbs [`Self::to_mont_into`] needs.
    #[must_use]
    pub const fn to_mont_scratch(l: usize) -> usize {
        rem_scratch(l, l, l)
    }

    /// `base^e mod n` for base < n (normal form in and out); e >= 1. Left-to-right square and
    /// multiply (the exponent is public); the base enters the domain by one division, squarings
    /// by [`sqr_k`], every product reduced by [`redc`]. e = 65537: one division, 16 squarings,
    /// one multiply.
    #[must_use]
    pub fn pow_u64(&self, base: &[u64], e: u64) -> Vec<u64> {
        let l = self.limbs();
        let mut acc = vec![0u64; l];
        let top = 63 - e.leading_zeros();
        if top == 0 {
            // e = 1
            acc.copy_from_slice(&base[..l]);
            return acc;
        }
        // one allocation for the scratch (a PE module's heap is Wine's, slower than the host's):
        // bm | t (2L) | squaring scratch, the conversion's scratch over t and what follows
        let tail = (2 * l + sqr_scratch(l)).max(Self::to_mont_scratch(l));
        let mut buf = vec![0u64; l + tail];
        let (bm, rest) = buf.split_at_mut(l);
        self.to_mont_into(bm, base, rest);
        let (t, sc) = rest.split_at_mut(2 * l);
        acc.copy_from_slice(bm);
        for bit in (1..top).rev() {
            sqr_k(t, &acc, sc);
            redc(&mut acc, t, &self.n, self.n0);
            if (e >> bit) & 1 == 1 {
                mul_wide(t, &acc, bm);
                redc(&mut acc, t, &self.n, self.n0);
            }
        }
        // the last bit: square, then (e odd) multiply by the base in normal form, which leaves
        // the Montgomery domain in the same product: (x R)(b) / R = x b
        sqr_k(t, &acc, sc);
        redc(&mut acc, t, &self.n, self.n0);
        if e & 1 == 1 {
            mul_wide(t, &acc, base);
        } else {
            // even e (not an RSA exponent; kept general): acc * 1 / R
            t[..l].copy_from_slice(&acc);
            t[l..].fill(0);
        }
        redc(&mut acc, t, &self.n, self.n0);
        acc
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_u128(a: &[u64]) -> u128 {
        u128::from(a[0]) | (u128::from(*a.get(1).unwrap_or(&0)) << 64)
    }

    fn pow_ref(b: u128, mut e: u64, n: u128) -> u128 {
        // n < 2^63 so products fit
        let mut r = 1u128;
        let mut b = b % n;
        while e > 0 {
            if e & 1 == 1 {
                r = r * b % n;
            }
            b = b * b % n;
            e >>= 1;
        }
        r
    }

    #[test]
    fn neg_inv() {
        for n0 in [1u64, 3, 0xffff_ffff_ffff_ffff, 0x1234_5678_9abc_def1] {
            assert_eq!(n0.wrapping_mul(neg_inv64(n0)), u64::MAX);
        }
    }

    #[test]
    fn small_pow_matches_reference() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        for i in 0..2000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let n = (s >> 2) | 1 | (1 << 40);
            let n = n & ((1 << 62) - 1) | 1;
            let m = Modulus::new(vec![n]).unwrap();
            let b = (s.rotate_left(17)) % n;
            // odd, even and the smallest exponents (the last step differs for even e)
            let e = match i % 4 {
                0 | 1 => (s.rotate_left(31) & 0xffff) | 1,
                2 => ((s.rotate_left(31) & 0xffff) | 2) & !1,
                _ => [1, 2, 3, 4, 65537][(i / 4) % 5],
            };
            let r = m.pow_u64(&[b], e);
            assert_eq!(to_u128(&r), pow_ref(u128::from(b), e, u128::from(n)));
        }
    }

    #[test]
    fn r_squared_multi_limb() {
        // n = 2^127 - 1 (two limbs): R = 2^128 = 2 mod n, R^2 = 4
        let n = vec![u64::MAX, u64::MAX >> 1];
        let m = Modulus::new(n).unwrap();
        assert_eq!(m.r_squared(), vec![4, 0]);
        // 3 limbs, top limb small: n = 2^129 + 1 -> compare with doubling 2*192 times
        let n = vec![1, 0, 2];
        let m = Modulus::new(n.clone()).unwrap();
        let mut x = vec![1u64, 0, 0];
        for _ in 0..384 {
            double_mod(&mut x, &n);
        }
        assert_eq!(m.r_squared(), x);
    }

    #[test]
    fn division_r_squared_and_squaring_match_the_chain() {
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for l in (2..40).chain([63, 64, 65, 128, 256]) {
            for k in 0..4 {
                let mut n: Vec<u64> = (0..l).map(|_| next()).collect();
                n[0] |= 1;
                // top limbs with few bits, all bits, and a single bit
                n[l - 1] = match k {
                    0 => n[l - 1] >> (next() % 63),
                    1 => u64::MAX,
                    2 => 1,
                    _ => n[l - 1] | 1,
                };
                let n0 = neg_inv64(n[0]);
                assert_eq!(r_squared_div(&n), r_squared(&n, n0), "l {l} k {k}");
                // sqr_wide + redc == the FIOS product
                let m = Modulus::new(n.clone()).unwrap();
                let mut a: Vec<u64> = (0..l).map(|_| next()).collect();
                a[l - 1] = 0;
                let mut t = vec![0u64; 2 * l];
                let mut o1 = vec![0u64; l];
                let mut o2 = vec![0u64; l];
                let mut o3 = vec![0u64; l];
                let mut f = vec![0u64; l + 2];
                mont_mul_into(&mut o1, &a, &a, &m.n, m.n0, &mut f);
                sqr_wide(&mut t, &a);
                redc(&mut o2, &mut t, &m.n, m.n0);
                mul_wide(&mut t, &a, &a);
                redc(&mut o3, &mut t, &m.n, m.n0);
                assert_eq!(o1, o2);
                assert_eq!(o1, o3);
            }
        }
    }

    /// The division into the Montgomery domain (`to_mont_into`) equals the product by R^2 + REDC
    /// on random moduli of 1-260 limbs (top limb sparse, full, 1) and x in {0, 1, n - 1, random}.
    #[test]
    fn division_conversion_matches_r_squared_product() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for l in (1..48).chain([63, 64, 65, 96, 127, 128, 129, 256, 260]) {
            for k in 0..3 {
                let mut n: Vec<u64> = (0..l).map(|_| next()).collect();
                n[0] |= 1;
                n[l - 1] = match k {
                    0 => (n[l - 1] >> (next() % 63)).max(1),
                    1 => u64::MAX,
                    _ => 1,
                };
                n[0] |= 1;
                if l == 1 && n[0] == 1 {
                    n[0] = 3;
                }
                let m = Modulus::new(n.clone()).unwrap();
                let rr = m.r_squared();
                let mut nm1 = n.clone();
                nm1[0] -= 1;
                let mut r: Vec<u64> = (0..l).map(|_| next()).collect();
                r[l - 1] = 0;
                let zero = vec![0u64; l];
                let mut one = vec![0u64; l];
                one[0] = 1;
                let mut sc = vec![0u64; Modulus::to_mont_scratch(l)];
                for x in [&zero, &one, &nm1, &r] {
                    let mut want = vec![0u64; l];
                    if l == 1 {
                        want[0] = ((u128::from(x[0]) << 64) % u128::from(n[0])) as u64;
                    } else {
                        let mut t = vec![0u64; 2 * l];
                        mul_wide(&mut t, x, &rr);
                        redc(&mut want, &mut t, &m.n, m.n0);
                    }
                    let mut got = vec![0u64; l];
                    sc.fill(0x5a5a_5a5a_5a5a_5a5a);
                    m.to_mont_into(&mut got, x, &mut sc);
                    assert_eq!(got, want, "l {l} k {k}");
                }
            }
        }
    }

    /// Reference full product, one u128 at a time.
    fn mul_ref(a: &[u64], b: &[u64]) -> Vec<u64> {
        let mut t = vec![0u64; a.len() + b.len()];
        for (i, &bi) in b.iter().enumerate() {
            let mut c = 0u128;
            for (j, &aj) in a.iter().enumerate() {
                let v = u128::from(t[i + j]) + u128::from(aj) * u128::from(bi) + c;
                t[i + j] = v as u64;
                c = v >> 64;
            }
            t[i + a.len()] = c as u64;
        }
        t
    }

    #[test]
    fn two_row_kernel_matches_reference() {
        let mut s = 0x0123_4567_89ab_cdefu64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for l in 1..=70 {
            for k in 0..4 {
                let pick = |x: u64| match k {
                    0 => x,
                    1 => u64::MAX,
                    2 => x | (1 << 63),
                    _ => x & 0xff,
                };
                let a: Vec<u64> = (0..l).map(|_| pick(next())).collect();
                let t0: Vec<u64> = (0..l).map(|_| pick(next())).collect();
                let (b0, b1) = (pick(next()), pick(next()));
                let mut t = t0.clone();
                let (c0, c1) = addmul_2(&mut t, &a, b0, b1);
                // reference: t0 + a*b0 + a*b1*B
                let mut want = t0.clone();
                want.extend([0, 0]);
                let p = mul_ref(&a, &[b0, b1]);
                assert_eq!(add_assign(&mut want, &p), 0);
                t.extend([c0, c1]);
                assert_eq!(t, want, "l {l} k {k}");
                // products and squares
                let b: Vec<u64> = (0..l).map(|_| pick(next())).collect();
                let mut w = vec![0u64; 2 * l];
                mul_wide(&mut w, &a, &b);
                assert_eq!(w, mul_ref(&a, &b), "mul l {l} k {k}");
                sqr_wide(&mut w, &a);
                assert_eq!(w, mul_ref(&a, &a), "sqr l {l} k {k}");
            }
        }
    }

    #[test]
    fn submul_and_2by1_division() {
        let mut s = 0x7777_aaaa_5555_3333u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for l in 1..=40 {
            for k in 0..3 {
                let a: Vec<u64> = (0..l)
                    .map(|_| if k == 1 { u64::MAX } else { next() })
                    .collect();
                let t0: Vec<u64> = (0..l).map(|_| if k == 2 { 0 } else { next() }).collect();
                let b = if k == 1 { u64::MAX } else { next() };
                let mut t = t0.clone();
                let bw = submul_1(&mut t, &a, b);
                // t + a*b == t0 + bw * B^l
                let p = mul_ref(&a, &[b]);
                let mut lhs = t.clone();
                lhs.push(0);
                assert_eq!(add_assign(&mut lhs, &p), 0);
                let mut rhs = t0.clone();
                rhs.push(bw);
                assert_eq!(lhs, rhs, "l {l} k {k}");
            }
        }
        for _ in 0..100_000 {
            let d = next() | (1 << 63);
            let u1 = next() % d;
            let u0 = next();
            let v = (u128::MAX / u128::from(d) - (1u128 << 64)) as u64;
            let n = (u128::from(u1) << 64) | u128::from(u0);
            let (q, r) = div_2by1(u1, u0, d, v);
            assert_eq!(
                (u128::from(q), u128::from(r)),
                (n / u128::from(d), n % u128::from(d))
            );
        }
    }

    #[test]
    fn redc_matches_fios_at_rsa_sizes() {
        let mut s = 0xfeed_face_cafe_beefu64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for l in [
            1usize, 2, 3, 4, 5, 7, 8, 9, 16, 31, 32, 33, 48, 63, 64, 65, 96, 128, 129,
        ] {
            for k in 0..3 {
                let mut n: Vec<u64> = (0..l).map(|_| next()).collect();
                n[0] |= 1;
                n[l - 1] = match k {
                    0 => u64::MAX,
                    1 => 1,
                    _ => n[l - 1] | 1,
                };
                if l == 1 && n[0] == 1 {
                    n[0] = 3;
                }
                let m = Modulus::new(n.clone()).unwrap();
                // a, b < n: copies of rr and of a product
                let a = m.r_squared();
                let mut f = vec![0u64; l + 2];
                let mut b = vec![0u64; l];
                mont_mul_into(&mut b, &a, &a, &m.n, m.n0, &mut f);
                let mut o1 = vec![0u64; l];
                mont_mul_into(&mut o1, &a, &b, &m.n, m.n0, &mut f);
                let mut t = vec![0u64; 2 * l];
                mul_wide(&mut t, &a, &b);
                let mut o2 = vec![0u64; l];
                redc(&mut o2, &mut t, &m.n, m.n0);
                assert_eq!(o1, o2, "l {l} k {k}");
            }
        }
    }

    #[test]
    fn karatsuba_square_matches_schoolbook() {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let kt = KARATSUBA_SQR;
        for l in [
            kt - 1,
            kt,
            kt + 1,
            kt + 2,
            kt + 3,
            2 * kt - 1,
            2 * kt,
            2 * kt + 1,
            256,
            257,
            4 * kt + 3,
        ] {
            for k in 0..5 {
                let a: Vec<u64> = (0..l)
                    .map(|i| match k {
                        0 => next(),
                        1 => u64::MAX,
                        // a0 < a1, a0 = a1 (d = 0), a top limb zero
                        2 => {
                            if i < l.div_ceil(2) {
                                1
                            } else {
                                u64::MAX
                            }
                        }
                        3 => (i % l.div_ceil(2)) as u64,
                        _ => {
                            if i + 1 == l {
                                0
                            } else {
                                next()
                            }
                        }
                    })
                    .collect();
                let mut t1 = vec![0u64; 2 * l];
                let mut t2 = vec![0xdeadu64; 2 * l];
                let mut sc = vec![0x5au64; sqr_scratch(l)];
                sqr_wide(&mut t1, &a);
                sqr_k(&mut t2, &a, &mut sc);
                assert_eq!(t1, t2, "l {l} k {k}");
                mul_wide(&mut t2, &a, &a);
                assert_eq!(t1, t2, "l {l} k {k} mul");
            }
        }
    }

    /// FIOS product vs squaring + REDC at RSA sizes (cargo test --release -- --ignored
    /// --nocapture --test-threads=1 product_speed).
    #[test]
    #[ignore = "timing; run by hand"]
    fn product_speed() {
        for l in [32usize, 48, 64, 96, 128] {
            let mut n = vec![0x9e37_79b9_7f4a_7c15u64; l];
            n[0] |= 1;
            let m = Modulus::new(n).unwrap();
            let rr = m.r_squared();
            let mut a = rr.clone();
            let mut o = vec![0u64; l];
            let mut f = vec![0u64; l + 2];
            let mut t = vec![0u64; 2 * l];
            let iters = 20000;
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                mont_mul_into(&mut o, &a, &a, &m.n, m.n0, &mut f);
                a.copy_from_slice(&o);
            }
            let fios = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                sqr_wide(&mut t, &a);
                redc(&mut o, &mut t, &m.n, m.n0);
                a.copy_from_slice(&o);
            }
            let sos = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                mul_wide(&mut t, &a, &rr);
                redc(&mut o, &mut t, &m.n, m.n0);
                a.copy_from_slice(&o);
            }
            let mulr = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                sqr_wide(&mut t, &a);
            }
            let sq = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                mul_wide(&mut t, &a, &rr);
            }
            let mu = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                t[..l].copy_from_slice(&a);
                redc(&mut o, &mut t, &m.n, m.n0);
            }
            let rd = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let mut sc = vec![0u64; sqr_scratch(l)];
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                sqr_k(&mut t, &a, &mut sc);
            }
            let sk = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            let mut cs = vec![0u64; Modulus::to_mont_scratch(l)];
            let t0 = std::time::Instant::now();
            for _ in 0..iters {
                m.to_mont_into(&mut o, &a, &mut cs);
                a[0] ^= o[0] & 1;
            }
            let cv = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters);
            println!(
                "{l} limbs: FIOS {fios:.0} ns, sqr+redc {sos:.0} ns, mul+redc {mulr:.0} ns; sqr {sq:.0} sqr_k {sk:.0} mul {mu:.0} redc {rd:.0} to_mont(div) {cv:.0} {}",
                t[0] & 1
            );
        }
    }

    /// The row kernel alone, ns per limb product (cargo test --release -- --ignored --nocapture
    /// kernel_speed).
    #[test]
    #[ignore = "timing; run by hand"]
    fn kernel_speed() {
        let a: Vec<u64> = (0..64u64)
            .map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
            .collect();
        let mut t = vec![0u64; 64];
        let iters = 200_000u32;
        for _ in 0..3 {
            let t0 = std::time::Instant::now();
            let mut c = 0u64;
            for i in 0..iters {
                c ^= addmul_1(&mut t, &a, u64::from(i) | 0x8000_0000_0000_0001);
            }
            let ns = t0.elapsed().as_secs_f64() * 1e9 / f64::from(iters) / 64.0;
            println!("addmul_1 64: {ns:.3} ns/limb {}", c & 1);
        }
    }

    #[test]
    fn bytes_round_trip() {
        let b = [0u8, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let l = from_be(&b, 2).unwrap();
        assert_eq!(l, vec![0x0203_0405_0607_0809, 0x01]);
        let mut o = [0u8; 11];
        to_be(&l, &mut o);
        assert_eq!(o, b);
        assert!(from_be(&[1; 17], 2).is_none());
        assert_eq!(bits(&l), 65);
    }
}
