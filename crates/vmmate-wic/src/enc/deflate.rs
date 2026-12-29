// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Deflate (RFC 1951) and its zlib wrapper (RFC 1950) for the PNG and TIFF ZIP encoders: hash-chain
//! LZ77 with bounded chains and one-step lazy matching, then per block the cheapest of dynamic
//! Huffman, fixed Huffman and stored.

use super::{Error, room};

const WSIZE: usize = 1 << 15;
const MAX_DIST: usize = WSIZE - 1;
const MIN_MATCH: usize = 4;
/// Chains link positions whose next five bytes hash alike: on filtered image rows four-byte
/// chains fill with short candidates and cost more search for less ratio.
const HASH_LEN: u32 = 5;
const HASH_MASK: u64 = (1 << (8 * HASH_LEN)) - 1;
const MAX_MATCH: usize = 258;
const BLOCK_TOKENS: usize = 1 << 14;

/// Match search effort per level: (chain length, lazy below, good length, nice length).
const LEVELS: [(u32, usize, usize, usize); 10] = [
    (0, 0, 0, 0),
    (4, 0, 8, 32),
    (8, 0, 16, 64),
    (12, 0, 16, 128),
    (16, 16, 16, 128),
    (32, 32, 32, MAX_MATCH),
    (48, 64, 32, MAX_MATCH),
    (96, 128, 64, MAX_MATCH),
    (256, MAX_MATCH, 128, MAX_MATCH),
    (1024, MAX_MATCH, MAX_MATCH, MAX_MATCH),
];

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// Length code index (0..29) of each match length minus 3.
const LEN_CODE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut c = 0;
    while c < 28 {
        let mut l = LEN_BASE[c] as usize - 3;
        while l < LEN_BASE[c + 1] as usize - 3 {
            t[l] = c as u8;
            l += 1;
        }
        c += 1;
    }
    t[255] = 28;
    t
};

/// Distance code index of distances 1..=256 (at d - 1) and above (at 256 + (d - 1) / 128).
const DIST_CODE: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut c = 0;
    while c < 30 {
        let lo = DIST_BASE[c] as usize;
        let hi = lo + (1usize << DIST_EXTRA[c]);
        let mut d = lo;
        while d < hi {
            if d <= 256 {
                t[d - 1] = c as u8;
                d += 1;
            } else {
                t[256 + ((d - 1) >> 7)] = c as u8;
                d += 128;
            }
        }
        c += 1;
    }
    t
};

#[inline(always)]
fn dist_code(d: usize) -> usize {
    if d <= 256 {
        DIST_CODE[(d.wrapping_sub(1)) & 255] as usize
    } else {
        DIST_CODE[256 + (((d - 1) >> 7) & 255)] as usize
    }
}

/// A zlib stream (2-byte header, deflate data, Adler-32) of `data` at `level` 0-9 (above 9: 9).
pub fn zlib(data: &[u8], level: u8) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    zlib_into(&mut out, data, level)?;
    Ok(out)
}

/// `zlib`, appending to `out`.
pub fn zlib_into(out: &mut Vec<u8>, data: &[u8], level: u8) -> Result<(), Error> {
    let level = level.min(9);
    let flg: u8 = match level {
        0 | 1 => 0x01,
        2..=5 => 0x5e,
        6 => 0x9c,
        _ => 0xda,
    };
    room(out, 2)?;
    out.extend_from_slice(&[0x78, flg]);
    deflate_into(out, data, level)?;
    room(out, 4)?;
    out.extend_from_slice(&adler32(1, data).to_be_bytes());
    Ok(())
}

/// Adler-32 of `data` continuing from `a` (1 for a new stream).
#[must_use]
pub fn adler32(a: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    const NMAX: usize = 5552 / 32 * 32;
    let (mut s1, mut s2) = (a & 0xffff, a >> 16);
    for chunk in data.chunks(NMAX) {
        let (blocks, rest) = chunk.as_chunks::<32>();
        for b in blocks {
            let mut sum = 0u32;
            let mut weighted = 0u32;
            for (i, &x) in b.iter().enumerate() {
                sum += u32::from(x);
                weighted += (32 - i as u32) * u32::from(x);
            }
            s2 += 32 * s1 + weighted;
            s1 += sum;
        }
        for &x in rest {
            s1 += u32::from(x);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline(always)]
    fn put(&mut self, bits: u32, len: u32) {
        self.acc |= u64::from(bits) << self.n;
        self.n += len;
        if self.n >= 32 {
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    fn align(&mut self) {
        while self.n > 0 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.acc = 0;
    }
}

/// Raw deflate data of `data` at `level` 0-9, appended to `out`.
pub fn deflate_into(out: &mut Vec<u8>, data: &[u8], level: u8) -> Result<(), Error> {
    if data.len() >= u32::MAX as usize {
        return Err(Error::TooBig);
    }
    let level = level.min(9) as usize;
    let mut bits = Bits { out, acc: 0, n: 0 };
    if level == 0 || data.len() < MIN_MATCH {
        stored(&mut bits, data, true)?;
        bits.align();
        return Ok(());
    }
    let (chain, lazy, good, nice) = LEVELS[level];
    let hbits = (usize::BITS - data.len().leading_zeros()).clamp(8, 15);
    let wsize = WSIZE.min(data.len().next_power_of_two());
    let mut m = Matcher {
        data,
        head: alloc_u32(1 << hbits)?,
        prev: alloc_u32(wsize)?,
        pmask: wsize - 1,
        shift: 64 - hbits,
        chain,
        good,
        nice,
    };
    let mut tokens: Vec<u32> = Vec::new();
    tokens
        .try_reserve_exact(BLOCK_TOKENS + 2)
        .map_err(|_| Error::TooBig)?;
    let mut lf = [0u32; 286];
    let mut df = [0u32; 30];
    let n = data.len();
    let limit = n - (MIN_MATCH - 1);
    let mut p = 0usize;
    let mut start = 0usize;
    let mut cur: Option<(usize, usize)> = None;
    while p < n {
        if tokens.len() >= BLOCK_TOKENS {
            block(&mut bits, &data[start..p], &tokens, &mut lf, &mut df, false)?;
            tokens.clear();
            start = p;
        }
        let (len, dist) = match cur.take() {
            Some(x) => x,
            None if p < limit => m.find(p),
            None => (0, 0),
        };
        if len < MIN_MATCH {
            let b = data[p];
            tokens.push(u32::from(b));
            lf[b as usize] += 1;
            p += 1;
            continue;
        }
        let mut done = p + 1;
        if len < lazy && p + 1 < limit {
            let next = m.find(p + 1);
            done = p + 2;
            if next.0 > len {
                let b = data[p];
                tokens.push(u32::from(b));
                lf[b as usize] += 1;
                p += 1;
                cur = Some(next);
                continue;
            }
        }
        lf[257 + LEN_CODE[len - 3] as usize] += 1;
        df[dist_code(dist)] += 1;
        tokens.push(((dist as u32) << 16) | len as u32);
        for q in done..(p + len).min(limit) {
            m.insert(q);
        }
        p += len;
    }
    block(&mut bits, &data[start..], &tokens, &mut lf, &mut df, true)?;
    bits.align();
    Ok(())
}

fn alloc_u32(n: usize) -> Result<Vec<u32>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
    v.resize(n, 0);
    Ok(v)
}

struct Matcher<'a> {
    data: &'a [u8],
    head: Vec<u32>,
    prev: Vec<u32>,
    pmask: usize,
    shift: u32,
    chain: u32,
    good: usize,
    nice: usize,
}

impl Matcher<'_> {
    /// Links `p` into its chain (keyed by its next `HASH_LEN` bytes); returns the previous head.
    #[inline(always)]
    fn insert(&mut self, p: usize) -> usize {
        let v = match self.data.get(p..p + 8) {
            Some(s) => u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
            None => {
                let mut b = [0u8; 8];
                for (d, s) in b.iter_mut().zip(self.data.get(p..).unwrap_or(&[])) {
                    *d = *s;
                }
                u64::from_le_bytes(b)
            }
        } & HASH_MASK;
        let h = (v.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize;
        let c = self.head[h];
        self.head[h] = p as u32 + 1;
        self.prev[p & self.pmask] = c;
        c as usize
    }

    /// The longest earlier match at `p` (which it inserts): (length, distance); (0, 0) when none.
    fn find(&mut self, p: usize) -> (usize, usize) {
        let mut cand = self.insert(p);
        let d = self.data;
        let max = (d.len() - p).min(MAX_MATCH);
        let mut best = MIN_MATCH - 1;
        let mut dist = 0;
        let mut chain = self.chain;
        while cand > 0 && chain > 0 {
            let c = cand - 1;
            if c >= p || p - c > MAX_DIST {
                break;
            }
            if d.get(c + best) == d.get(p + best) {
                let l = match_len(d, c, p, max);
                if l > best {
                    best = l;
                    dist = p - c;
                    if l >= self.nice || l >= max {
                        break;
                    }
                    if l >= self.good {
                        chain >>= 2;
                    }
                }
            }
            cand = self.prev[c & self.pmask] as usize;
            chain = chain.saturating_sub(1);
        }
        if dist == 0 { (0, 0) } else { (best, dist) }
    }
}

#[inline(always)]
fn match_len(d: &[u8], a: usize, b: usize, max: usize) -> usize {
    let mut i = 0;
    while i + 8 <= max {
        let (Some(x), Some(y)) = (d.get(a + i..a + i + 8), d.get(b + i..b + i + 8)) else {
            break;
        };
        let x = u64::from_le_bytes([x[0], x[1], x[2], x[3], x[4], x[5], x[6], x[7]]);
        let y = u64::from_le_bytes([y[0], y[1], y[2], y[3], y[4], y[5], y[6], y[7]]);
        let diff = x ^ y;
        if diff != 0 {
            return i + (diff.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < max && d.get(a + i) == d.get(b + i) {
        i += 1;
    }
    i
}

fn stored(bits: &mut Bits, data: &[u8], last: bool) -> Result<(), Error> {
    room(
        bits.out,
        data.len() + data.len().div_ceil(65535).max(1) * 5 + 8,
    )?;
    let mut rest = data;
    loop {
        let (now, next) = rest.split_at(rest.len().min(65535));
        bits.put(u32::from(last && next.is_empty()), 3);
        bits.align();
        let len = now.len() as u16;
        bits.out.extend_from_slice(&len.to_le_bytes());
        bits.out.extend_from_slice(&(!len).to_le_bytes());
        bits.out.extend_from_slice(now);
        rest = next;
        if rest.is_empty() {
            return Ok(());
        }
    }
}

/// Code lengths of at most `max` bits for `freq`; when fewer than two symbols are used, the first
/// unused ones get codes too (one-code trees trip some inflaters).
fn lengths(freq: &[u32], max: usize, out: &mut [u8]) {
    out.fill(0);
    let mut syms = [(0u32, 0u16); 288];
    let mut n = 0;
    for (s, &f) in freq.iter().enumerate().take(288) {
        if f > 0 {
            syms[n] = (f, s as u16);
            n += 1;
        }
    }
    for (s, &f) in freq.iter().enumerate() {
        if n >= 2 {
            break;
        }
        if f == 0 {
            syms[n] = (1, s as u16);
            n += 1;
        }
    }
    let syms = &mut syms[..n];
    syms.sort_unstable();
    let mut a = [0u32; 288];
    for (x, &(f, _)) in a.iter_mut().zip(syms.iter()) {
        *x = f;
    }
    minimum_redundancy(&mut a[..n]);
    let mut count = [0u32; 33];
    for &l in &a[..n] {
        count[(l as usize).min(32)] += 1;
    }
    for i in max + 1..33 {
        count[max] += count[i];
        count[i] = 0;
    }
    let mut total: u64 = (1..=max).map(|i| u64::from(count[i]) << (max - i)).sum();
    while total > 1u64 << max {
        count[max] -= 1;
        if let Some(i) = (1..max).rev().find(|&i| count[i] > 0) {
            count[i] -= 1;
            count[i + 1] += 2;
        }
        total -= 1;
    }
    let mut k = 0;
    for len in (1..=max).rev() {
        for _ in 0..count[len] {
            if let Some(slot) = syms.get(k).and_then(|&(_, s)| out.get_mut(s as usize)) {
                *slot = len as u8;
            }
            k += 1;
        }
    }
}

/// Moffat and Katajainen's in-place minimum-redundancy code: `a` holds frequencies in ascending
/// order on entry, code lengths on return.
fn minimum_redundancy(a: &mut [u32]) {
    let n = a.len();
    if n < 2 {
        a.fill(1);
        return;
    }
    a[0] += a[1];
    let mut root = 0usize;
    let mut leaf = 2usize;
    for next in 1..n - 1 {
        if leaf >= n || a[root] < a[leaf] {
            a[next] = a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] = a[leaf];
            leaf += 1;
        }
        if leaf >= n || (root < next && a[root] < a[leaf]) {
            a[next] += a[root];
            a[root] = next as u32;
            root += 1;
        } else {
            a[next] += a[leaf];
            leaf += 1;
        }
    }
    a[n - 2] = 0;
    for next in (0..n - 2).rev() {
        a[next] = a[a[next] as usize] + 1;
    }
    let mut avbl = 1usize;
    let mut used = 0usize;
    let mut dpth = 0u32;
    let mut root = n as isize - 2;
    let mut next = n as isize - 1;
    while avbl > 0 {
        while root >= 0 && a[root as usize] == dpth {
            used += 1;
            root -= 1;
        }
        while avbl > used && next >= 0 {
            a[next as usize] = dpth;
            next -= 1;
            avbl -= 1;
        }
        avbl = 2 * used;
        dpth += 1;
        used = 0;
    }
}

/// Canonical codes, bit-reversed for LSB-first output.
fn codes(lens: &[u8], out: &mut [u16]) {
    let mut count = [0u16; 16];
    for &l in lens {
        count[l as usize & 15] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for b in 1..16 {
        code = code.wrapping_add(count[b - 1]) << 1;
        next[b] = code;
    }
    for (o, &l) in out.iter_mut().zip(lens) {
        if l > 0 {
            let c = next[l as usize & 15];
            next[l as usize & 15] = c.wrapping_add(1);
            *o = c.reverse_bits() >> (16 - l);
        }
    }
}

const FIXED_LL: [u8; 288] = {
    let mut l = [8u8; 288];
    let mut i = 144;
    while i < 288 {
        l[i] = if i < 256 {
            9
        } else if i < 280 {
            7
        } else {
            8
        };
        i += 1;
    }
    l
};
const FIXED_DL: [u8; 30] = [5; 30];
const ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn block(
    bits: &mut Bits,
    raw: &[u8],
    tokens: &[u32],
    lf: &mut [u32; 286],
    df: &mut [u32; 30],
    last: bool,
) -> Result<(), Error> {
    lf[256] = 1;
    let mut ll = [0u8; 288];
    let mut dl = [0u8; 30];
    lengths(&lf[..], 15, &mut ll[..286]);
    lengths(&df[..], 15, &mut dl);
    let hlit = 257.max(286 - ll[..286].iter().rev().take_while(|&&l| l == 0).count());
    let hdist = 1.max(30 - dl.iter().rev().take_while(|&&l| l == 0).count());
    let mut cl = [0u16; 320];
    let mut clf = [0u32; 19];
    let ncl = rle(&ll[..hlit], &dl[..hdist], &mut cl, &mut clf);
    let mut cll = [0u8; 19];
    lengths(&clf, 7, &mut cll);
    let hclen = 4.max(19 - ORDER.iter().rev().take_while(|&&i| cll[i] == 0).count());

    let mut extra = 0u64;
    for c in 0..29 {
        extra += u64::from(lf[257 + c]) * u64::from(LEN_EXTRA[c]);
    }
    for c in 0..30 {
        extra += u64::from(df[c]) * u64::from(DIST_EXTRA[c]);
    }
    let mut dyn_bits = 17 + 3 * hclen as u64 + extra;
    for (i, &f) in clf.iter().enumerate() {
        let x = match i {
            16 => 2,
            17 => 3,
            18 => 7,
            _ => 0,
        };
        dyn_bits += u64::from(f) * (u64::from(cll[i]) + x);
    }
    let mut fix_bits = 3 + extra;
    for i in 0..286 {
        dyn_bits += u64::from(lf[i]) * u64::from(ll[i]);
        fix_bits += u64::from(lf[i]) * u64::from(FIXED_LL[i]);
    }
    for i in 0..30 {
        dyn_bits += u64::from(df[i]) * u64::from(dl[i]);
        fix_bits += u64::from(df[i]) * 5;
    }
    lf.fill(0);
    df.fill(0);
    let stored_bits = (raw.len() as u64 + 5 * raw.len().div_ceil(65535).max(1) as u64) * 8 + 7;
    let best = dyn_bits.min(fix_bits);
    if stored_bits <= best {
        return stored(bits, raw, last);
    }
    room(bits.out, (best / 8) as usize + 16)?;
    let mut lc = [0u16; 288];
    let mut dc = [0u16; 30];
    if fix_bits <= dyn_bits {
        bits.put(u32::from(last) | 2, 3);
        codes(&FIXED_LL, &mut lc);
        codes(&FIXED_DL, &mut dc);
        emit(bits, tokens, &lc, &FIXED_LL, &dc, &FIXED_DL);
        return Ok(());
    }
    bits.put(u32::from(last) | 4, 3);
    bits.put((hlit - 257) as u32, 5);
    bits.put((hdist - 1) as u32, 5);
    bits.put((hclen - 4) as u32, 4);
    for &i in &ORDER[..hclen] {
        bits.put(u32::from(cll[i]), 3);
    }
    let mut clc = [0u16; 19];
    codes(&cll, &mut clc);
    for &c in &cl[..ncl] {
        let sym = (c & 31) as usize;
        bits.put(u32::from(clc[sym]), u32::from(cll[sym]));
        match sym {
            16 => bits.put(u32::from(c >> 5), 2),
            17 => bits.put(u32::from(c >> 5), 3),
            18 => bits.put(u32::from(c >> 5), 7),
            _ => {}
        }
    }
    codes(&ll, &mut lc);
    codes(&dl, &mut dc);
    emit(bits, tokens, &lc, &ll, &dc, &dl);
    Ok(())
}

/// Run-length codes of the concatenated code lengths (symbol in the low 5 bits, repeat extra
/// above); returns their count.
fn rle(ll: &[u8], dl: &[u8], cl: &mut [u16; 320], freq: &mut [u32; 19]) -> usize {
    let mut all = [0u8; 316];
    let n = ll.len() + dl.len();
    all[..ll.len()].copy_from_slice(ll);
    all[ll.len()..n].copy_from_slice(dl);
    let mut ncl = 0;
    let mut push = |sym: u16, extra: usize| {
        if let Some(slot) = cl.get_mut(ncl) {
            *slot = sym | ((extra as u16) << 5);
            ncl += 1;
        }
        freq[sym as usize] += 1;
    };
    let mut i = 0;
    while i < n {
        let v = all[i];
        let mut run = 1;
        while i + run < n && all[i + run] == v {
            run += 1;
        }
        i += run;
        if v == 0 {
            while run >= 11 {
                let r = run.min(138);
                push(18, r - 11);
                run -= r;
            }
            if run >= 3 {
                push(17, run - 3);
                run = 0;
            }
        } else {
            push(u16::from(v), 0);
            run -= 1;
            while run >= 3 {
                let r = run.min(6);
                push(16, r - 3);
                run -= r;
            }
        }
        for _ in 0..run {
            push(u16::from(v), 0);
        }
    }
    ncl
}

fn emit(
    bits: &mut Bits,
    tokens: &[u32],
    lc: &[u16; 288],
    ll: &[u8; 288],
    dc: &[u16; 30],
    dl: &[u8; 30],
) {
    for &t in tokens {
        let dist = (t >> 16) as usize;
        if dist == 0 {
            let s = (t & 0xff) as usize;
            bits.put(u32::from(lc[s]), u32::from(ll[s]));
            continue;
        }
        let len = (t & 0xffff) as usize;
        let c = LEN_CODE[len.wrapping_sub(3) & 255] as usize;
        let n = u32::from(ll[257 + c]);
        bits.put(
            u32::from(lc[257 + c]) | ((len - LEN_BASE[c] as usize) as u32) << n,
            n + u32::from(LEN_EXTRA[c]),
        );
        let d = dist_code(dist);
        bits.put(
            u32::from(dc[d]) | (((dist - DIST_BASE[d] as usize) as u32) << dl[d]),
            u32::from(dl[d]) + u32::from(DIST_EXTRA[d]),
        );
    }
    bits.put(u32::from(lc[256]), u32::from(ll[256]));
}
