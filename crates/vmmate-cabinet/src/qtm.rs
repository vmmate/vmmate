// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/cabinet/fdi.c
//   Copyright 2000-2002 Stuart Caie
//   Copyright 2002 Patrik Stridvall
//   Copyright 2003 Greg Turner
// - dlls/cabinet/cabinet.h
//   Copyright 2002 Greg Turner
//   Copyright 2005 Gerold Jens Wucherpfennig
//! Quantum decoder for cabinet folders, with the integer semantics of Wine's `QTMfdi_decomp`: an
//! arithmetic coder over 16-bit H/L/C restarted at every CFDATA frame, adaptive models kept across
//! frames, a circular window. Wine's out-of-bounds reads and writes (a match offset past the window,
//! a match running past the window end) are errors here; Wine reports the overrun as an error too,
//! after writing it.

use crate::lzx::Error;

#[derive(Clone, Copy, Default)]
struct Sym {
    sym: u16,
    cumfreq: u16,
}

struct Model {
    shiftsleft: i32,
    entries: usize,
    syms: Vec<Sym>,
}

impl Model {
    fn new(n: usize, s: u16) -> Self {
        let mut syms = vec![Sym::default(); n + 1];
        for (i, e) in syms.iter_mut().take(n).enumerate() {
            e.sym = s + i as u16;
            e.cumfreq = (n - i) as u16;
        }
        Model {
            shiftsleft: 4,
            entries: n,
            syms,
        }
    }

    fn update(&mut self, sym: usize) {
        for e in &mut self.syms[..sym] {
            e.cumfreq = e.cumfreq.wrapping_add(8);
        }
        if self.syms[0].cumfreq <= 3800 {
            return;
        }
        let n = self.entries;
        self.shiftsleft -= 1;
        if self.shiftsleft != 0 {
            for i in (0..n).rev() {
                self.syms[i].cumfreq >>= 1;
                if self.syms[i].cumfreq <= self.syms[i + 1].cumfreq {
                    self.syms[i].cumfreq = self.syms[i + 1].cumfreq.wrapping_add(1);
                }
            }
        } else {
            self.shiftsleft = 50;
            for i in 0..n {
                let next = self.syms[i + 1].cumfreq;
                let f = &mut self.syms[i].cumfreq;
                *f = f.wrapping_sub(next).wrapping_add(1) >> 1;
            }
            for i in 0..n.saturating_sub(1) {
                for j in i + 1..n {
                    if self.syms[i].cumfreq < self.syms[j].cumfreq {
                        self.syms.swap(i, j);
                    }
                }
            }
            for i in (0..n).rev() {
                let next = self.syms[i + 1].cumfreq;
                self.syms[i].cumfreq = self.syms[i].cumfreq.wrapping_add(next);
            }
        }
    }
}

/// Big-endian 16-bit refills into a 32-bit buffer, zeros past the end (Wine's Q_* macros).
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    left: u32,
}

impl Bits<'_> {
    fn fill(&mut self) {
        if self.left <= 16 {
            let b0 = u32::from(self.data.get(self.pos).copied().unwrap_or(0));
            let b1 = u32::from(self.data.get(self.pos + 1).copied().unwrap_or(0));
            self.buf |= ((b0 << 8) | b1) << (16 - self.left);
            self.left += 16;
            self.pos += 2;
        }
    }

    fn read(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        let mut need = n;
        while need > 0 {
            self.fill();
            let run = need.min(self.left);
            v = (v << run) | (self.buf >> (32 - run));
            self.buf = if run == 32 { 0 } else { self.buf << run };
            self.left -= run;
            need -= run;
        }
        v
    }
}

struct Coder<'a> {
    bits: Bits<'a>,
    h: u16,
    l: u16,
    c: u16,
}

impl Coder<'_> {
    fn symbol(&mut self, m: &mut Model) -> u16 {
        let f0 = u32::from(m.syms[0].cumfreq);
        let range = u32::from(self.h.wrapping_sub(self.l)) + 1;
        let t = (i32::from(self.c) - i32::from(self.l) + 1)
            .wrapping_mul(f0 as i32)
            .wrapping_sub(1);
        let symf = ((t as u32) / range) & 0xFFFF;
        let mut i = 1;
        while i < m.entries {
            if u32::from(m.syms[i].cumfreq) <= symf {
                break;
            }
            i += 1;
        }
        let sym = m.syms[i - 1].sym;
        let range = u32::from(self.h)
            .wrapping_sub(u32::from(self.l))
            .wrapping_add(1);
        let hi = u32::from(m.syms[i - 1].cumfreq).wrapping_mul(range) / f0;
        let lo = u32::from(m.syms[i].cumfreq).wrapping_mul(range) / f0;
        self.h = u32::from(self.l).wrapping_add(hi).wrapping_sub(1) as u16;
        self.l = u32::from(self.l).wrapping_add(lo) as u16;
        loop {
            if (self.l & 0x8000) != (self.h & 0x8000) {
                if (self.l & 0x4000) != 0 && (self.h & 0x4000) == 0 {
                    self.c ^= 0x4000;
                    self.l &= 0x3FFF;
                    self.h |= 0x4000;
                } else {
                    break;
                }
            }
            self.l <<= 1;
            self.h = (self.h << 1) | 1;
            self.c = (self.c << 1) | self.bits.read(1) as u16;
        }
        m.update(i);
        sym
    }
}

pub struct Quantum {
    window: Vec<u8>,
    posn: usize,
    length_extra: [u8; 27],
    length_base: [u32; 27],
    extra_bits: [u8; 42],
    position_base: [u32; 42],
    m7: Model,
    lit: [Model; 4],
    m4: Model,
    m5: Model,
    m6pos: Model,
    m6len: Model,
}

impl Quantum {
    /// `window_bits` is `(typeCompress >> 8) & 0x1f`; the level (bits 4-7) changes nothing here.
    pub fn new(window_bits: u32) -> Result<Self, Error> {
        if !(10..=21).contains(&window_bits) {
            return Err(Error::DataFormat);
        }
        let msz = window_bits as usize * 2;
        let mut q = Quantum {
            window: crate::lzx::zeroed(1 << window_bits)?,
            posn: 0,
            length_extra: [0; 27],
            length_base: [0; 27],
            extra_bits: [0; 42],
            position_base: [0; 42],
            m7: Model::new(7, 0),
            lit: [
                Model::new(64, 0),
                Model::new(64, 64),
                Model::new(64, 128),
                Model::new(64, 192),
            ],
            m4: Model::new(msz.min(24), 0),
            m5: Model::new(msz.min(36), 0),
            m6pos: Model::new(msz, 0),
            m6len: Model::new(27, 0),
        };
        let mut j = 0u32;
        for i in 0..27 {
            q.length_extra[i] = if i == 26 {
                0
            } else {
                (i.max(2) - 2) as u8 >> 2
            };
            q.length_base[i] = j;
            j += 1 << if i == 26 { 5 } else { q.length_extra[i] };
        }
        let mut j = 0u32;
        for i in 0..42 {
            q.extra_bits[i] = (i.max(2) - 2) as u8 >> 1;
            q.position_base[i] = j;
            j += 1 << q.extra_bits[i];
        }
        Ok(q)
    }

    pub fn decode_frame(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), Error> {
        let outlen = out.len();
        let wsize = self.window.len();
        let mut co = Coder {
            bits: Bits {
                data: input,
                pos: 0,
                buf: 0,
                left: 0,
            },
            h: 0xFFFF,
            l: 0,
            c: 0,
        };
        co.c = co.bits.read(16) as u16;
        self.posn &= wsize - 1;
        if self.posn + outlen > wsize {
            return Err(Error::DataFormat);
        }
        let mut togo = outlen as i64;
        while togo > 0 {
            let selector = co.symbol(&mut self.m7);
            let (len, off) = match selector {
                0..=3 => {
                    let sym = co.symbol(&mut self.lit[selector as usize]);
                    self.window[self.posn] = sym as u8;
                    self.posn += 1;
                    togo -= 1;
                    continue;
                }
                4 | 5 => {
                    let m = if selector == 4 {
                        &mut self.m4
                    } else {
                        &mut self.m5
                    };
                    let sym = usize::from(co.symbol(m));
                    let extra = co.bits.read(u32::from(self.extra_bits[sym]));
                    (
                        usize::from(selector) - 1,
                        self.position_base[sym] + extra + 1,
                    )
                }
                6 => {
                    let sym = usize::from(co.symbol(&mut self.m6len));
                    let extra = co.bits.read(u32::from(self.length_extra[sym]));
                    let len = (self.length_base[sym] + extra + 5) as usize;
                    let sym = usize::from(co.symbol(&mut self.m6pos));
                    let extra = co.bits.read(u32::from(self.extra_bits[sym]));
                    (len, self.position_base[sym] + extra + 1)
                }
                _ => return Err(Error::IllegalData),
            };
            let off = off as usize;
            togo -= len as i64;
            if off > wsize || self.posn + len > wsize {
                return Err(Error::IllegalData);
            }
            for _ in 0..len {
                self.window[self.posn] = self.window[(self.posn + wsize - off) % wsize];
                self.posn += 1;
            }
        }
        if togo != 0 {
            return Err(Error::IllegalData);
        }
        let end = if self.posn == 0 { wsize } else { self.posn };
        out.copy_from_slice(&self.window[end - outlen..end]);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_match_wine() {
        let q = Quantum::new(21).unwrap();
        assert_eq!(q.extra_bits[41], 19);
        assert_eq!(q.position_base[4], 4);
        assert_eq!(
            q.length_base[26],
            q.length_base[25] + (1 << q.length_extra[25])
        );
        assert!(Quantum::new(9).is_err());
        assert!(Quantum::new(22).is_err());
    }

    #[test]
    fn any_input_terminates() {
        let mut q = Quantum::new(15).unwrap();
        let mut out = [0u8; 4096];
        for seed in 0..64u32 {
            let input: Vec<u8> = (0..512u32)
                .map(|i| (i.wrapping_mul(2654435761).wrapping_add(seed) >> 13) as u8)
                .collect();
            let _ = q.decode_frame(&input, &mut out);
        }
    }
}
