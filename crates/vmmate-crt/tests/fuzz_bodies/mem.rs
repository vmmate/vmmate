// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
// The mem fuzz body (tests/fuzz_a64.rs: the seeds, the sweep and the mutation driver): memcpy,
// memmove, memset, memcmp, memchr, strlen and wcslen (vmmate_crt::mem and ::str, the code the
// native faces export) against byte-loop models. Every call works inside one buffer whose start is
// 64-byte aligned plus any offset in 0..64, with lengths 0-4096 (memset zero fills also 32-70 KiB,
// the dc zva path) and memmove ranges that overlap either way. The whole buffer, guard bytes on
// both sides included, must equal the model afterwards, so a store outside the range or a wrong
// byte inside it fails, as does a wrong length, pointer or sign.

use vmmate_crt::{mem, str as cstr};

/// Space before and after every call's range that it must leave alone.
const GUARD: usize = 64;
const MAX: usize = 4096;
const ZVA_MAX: usize = 70_000;

/// The fuzz input as a stream; past its end, a generator seeded from the whole input.
pub struct In<'a> {
    d: &'a [u8],
    i: usize,
    r: u64,
}

impl<'a> In<'a> {
    pub fn new(d: &'a [u8]) -> Self {
        let r = d.iter().fold(0x9e37_79b9_7f4a_7c15u64, |h, &b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
        In { d, i: 0, r: r | 1 }
    }
    pub fn u8(&mut self) -> u8 {
        if let Some(&v) = self.d.get(self.i) {
            self.i += 1;
            return v;
        }
        self.r ^= self.r << 13;
        self.r ^= self.r >> 7;
        self.r ^= self.r << 17;
        (self.r >> 24) as u8
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    pub fn bool(&mut self) -> bool {
        self.u8() & 1 != 0
    }
    /// A value in lo..=hi; an edge or its neighbour three times in eight.
    pub fn range(&mut self, lo: usize, hi: usize) -> usize {
        let span = hi - lo + 1;
        match self.u8() % 8 {
            0 => lo,
            1 => hi,
            2 => (lo + usize::from(self.u8() % 3)).min(hi),
            _ => lo + (usize::from(self.u16()) | usize::from(self.u8()) << 16) % span,
        }
    }
}

/// len usable bytes at a 64-aligned address plus off, with at least GUARD bytes on each side.
struct Buf {
    v: Vec<u8>,
    base: usize,
}

impl Buf {
    fn new(inp: &mut In, off: usize, len: usize) -> Buf {
        let mut v = vec![0u8; 64 + GUARD + off + len + GUARD];
        let start = v.as_ptr() as usize;
        let base = (start + GUARD).next_multiple_of(64) - start + off;
        let mul = inp.u8() | 1;
        for (i, b) in v.iter_mut().enumerate() {
            // position-dependent and never zero, so no copy gets it right by accident
            *b = (i as u8).wrapping_mul(mul).wrapping_add(0x5b) | 1;
        }
        Buf { v, base }
    }
    fn ptr(&mut self) -> *mut u8 {
        // SAFETY: base < v.len().
        unsafe { self.v.as_mut_ptr().add(self.base) }
    }
}

fn same(name: &str, got: &[u8], want: &[u8], what: &dyn std::fmt::Debug) {
    if let Some(i) = got.iter().zip(want).position(|(a, b)| a != b) {
        panic!(
            "{name}: byte {i} is {:#x}, the model has {:#x}; {what:?}",
            got[i], want[i]
        );
    }
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let op = inp.u8() % 7;
    let off = inp.range(0, 63);
    match op {
        0 => {
            // memcpy: separate buffers, each at its own offset
            let n = inp.range(0, MAX);
            let soff = inp.range(0, 63);
            let mut s = Buf::new(&mut inp, soff, n);
            for k in 0..n {
                s.v[s.base + k] = inp.u8();
            }
            let mut d = Buf::new(&mut inp, off, n);
            let mut want = d.v.clone();
            want[d.base..d.base + n].copy_from_slice(&s.v[s.base..s.base + n]);
            let before = s.v.clone();
            // SAFETY: n bytes at each pointer, in separate buffers.
            unsafe { mem::copy(d.ptr(), s.ptr(), n) };
            same("memcpy", &d.v, &want, &(off, soff, n));
            same("memcpy source", &s.v, &before, &(off, soff, n));
        }
        1 => {
            // memmove inside one buffer: source and destination anywhere in n + 64 bytes
            let n = inp.range(0, MAX);
            let span = n + 64;
            let soff = inp.range(0, span);
            let doff = inp.range(0, span);
            let mut b = Buf::new(&mut inp, off, span + n);
            for k in 0..span + n {
                b.v[b.base + k] = inp.u8();
            }
            let mut want = b.v.clone();
            want.copy_within(b.base + soff..b.base + soff + n, b.base + doff);
            let p = b.ptr();
            // SAFETY: both ranges lie in [base, base + span + n).
            unsafe { mem::copy(p.add(doff), p.add(soff), n) };
            same("memmove", &b.v, &want, &(off, soff, doff, n));
        }
        2 => {
            let c = if inp.u8().is_multiple_of(4) {
                0
            } else {
                inp.u8()
            };
            let n = if c == 0 && inp.u8().is_multiple_of(8) {
                inp.range(32_768, ZVA_MAX)
            } else {
                inp.range(0, MAX)
            };
            let mut d = Buf::new(&mut inp, off, n);
            let mut want = d.v.clone();
            want[d.base..d.base + n].fill(c);
            // SAFETY: n bytes at d.
            unsafe { mem::fill(d.ptr(), c, n) };
            same("memset", &d.v, &want, &(off, c, n));
        }
        3 => {
            // memcmp: equal contents, then one byte changed (or none)
            let n = inp.range(0, MAX);
            let boff = inp.range(0, 63);
            let mut a = Buf::new(&mut inp, off, n);
            let mut b = Buf::new(&mut inp, boff, n);
            for k in 0..n {
                let v = inp.u8();
                a.v[a.base + k] = v;
                b.v[b.base + k] = v;
            }
            if n > 0 && !inp.u8().is_multiple_of(4) {
                let at = inp.range(0, n - 1);
                b.v[b.base + at] = inp.u8();
            }
            let want = a.v[a.base..a.base + n].cmp(&b.v[b.base..b.base + n]) as i32;
            // SAFETY: n bytes at each.
            let got = unsafe { mem::compare(a.ptr(), b.ptr(), n) };
            assert_eq!(got, want, "memcmp {off} {boff} {n}");
        }
        4 => {
            let n = inp.range(0, MAX);
            let c = inp.u8();
            let mut b = Buf::new(&mut inp, off, n);
            for k in 0..n {
                b.v[b.base + k] = inp.u8();
            }
            // usually the byte once, at an edge-biased place
            if n > 0 && !inp.u8().is_multiple_of(4) {
                for k in 0..n {
                    if b.v[b.base + k] == c {
                        b.v[b.base + k] = c ^ 0x80;
                    }
                }
                let at = inp.range(0, n - 1);
                b.v[b.base + at] = c;
            }
            let want = b.v[b.base..b.base + n].iter().position(|&x| x == c);
            // half the time the byte fills the trailing guard, so a read past n finds it
            if inp.bool() {
                b.v[b.base + n..b.base + n + GUARD].fill(c);
            }
            let p = b.ptr();
            // SAFETY: n bytes at p.
            let got = unsafe { mem::find(p, c, n) };
            let got = (!got.is_null()).then(|| got as usize - p as usize);
            assert_eq!(got, want, "memchr {off} {c:#x} {n}");
        }
        5 => {
            let n = inp.range(0, MAX);
            let mut b = Buf::new(&mut inp, off, n + 1);
            for k in 0..n {
                b.v[b.base + k] = inp.u8() | 1;
            }
            b.v[b.base + n] = 0;
            // SAFETY: NUL at base + n; the aligned words read around it lie in the guards.
            let got = unsafe { cstr::strlen(b.ptr()) };
            assert_eq!(got, n, "strlen {off}");
        }
        _ => {
            // wcslen at any byte offset, odd ones included
            let n = inp.range(0, MAX / 2);
            let mut b = Buf::new(&mut inp, off, 2 * n + 2);
            for k in 0..n {
                let u = inp.u16();
                let u = if inp.u8().is_multiple_of(4) {
                    u & 0xff
                } else {
                    u
                };
                b.v[b.base + 2 * k..b.base + 2 * k + 2].copy_from_slice(&u.max(1).to_le_bytes());
            }
            b.v[b.base + 2 * n] = 0;
            b.v[b.base + 2 * n + 1] = 0;
            // SAFETY: a zero unit at unit n; the aligned words read around it lie in the guards.
            let got = unsafe { cstr::wcslen(b.ptr().cast::<u16>()) };
            assert_eq!(got, n, "wcslen {off}");
        }
    }
    1
}
