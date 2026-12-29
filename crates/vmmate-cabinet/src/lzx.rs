// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-cabinet/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/cabinet/fdi.c
//   Copyright 2000-2002 Stuart Caie
//   Copyright 2002 Patrik Stridvall
//   Copyright 2003 Greg Turner
// - dlls/cabinet/cabinet.h
//   Copyright 2002 Greg Turner
//   Copyright 2005 Gerold Jens Wucherpfennig
//! LZX decoder for cabinet folders.
//!
//! One [`Lzx`] decodes one folder, one CFDATA block (a frame of at most 32 KiB) per
//! [`Lzx::decode_frame`] call, with the semantics of Wine's `LZXfdi_decomp`: the bit stream restarts
//! at every frame, the Huffman length tables carry deltas across blocks, the code-length tables keep
//! Wine's 64-entry overrun area, and Intel E8 translation runs on the output of the first 32768
//! frames. Wine's out-of-bounds cases (a match running past the window end, an offset larger than
//! the window, an output before the window start) are errors here.
//!
//! The history is a linear buffer of the window plus a sliding area instead of a circular window, so
//! a match never wraps and may copy in 8-byte chunks past its end.

use std::fmt;

pub const FRAME: usize = 32768;

const NUM_CHARS: usize = 256;
const MAIN_MAXSYMBOLS: usize = NUM_CHARS + 50 * 8;
const LENGTH_MAXSYMBOLS: usize = 250;
const NUM_SECONDARY_LENGTHS: usize = 249;
const LENTABLE_SAFETY: usize = 64;
const MIN_MATCH: usize = 2;
const MAX_MATCH: usize = 257;

const BLOCK_VERBATIM: u8 = 1;
const BLOCK_ALIGNED: u8 = 2;
const BLOCK_UNCOMPRESSED: u8 = 3;

const LONG: u16 = 31;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Wine's DECR_DATAFORMAT.
    DataFormat,
    /// Wine's DECR_ILLEGALDATA.
    IllegalData,
    /// Wine's DECR_NOMEMORY: the window could not be allocated.
    NoMemory,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::DataFormat => "LZX data format error",
            Error::IllegalData => "LZX illegal data",
            Error::NoMemory => "LZX window allocation failed",
        })
    }
}

impl std::error::Error for Error {}

const fn extra_bits() -> [u8; 51] {
    let mut t = [0u8; 51];
    let mut i = 4;
    while i < 51 {
        let e = (i - 2) / 2;
        t[i] = if e > 17 { 17 } else { e as u8 };
        i += 1;
    }
    t
}

const fn position_base() -> [u32; 51] {
    let mut t = [0u32; 51];
    let mut i = 1;
    while i < 51 {
        t[i] = t[i - 1] + (1 << EXTRA_BITS[i - 1]);
        i += 1;
    }
    t
}

static EXTRA_BITS: [u8; 51] = extra_bits();
static POSITION_BASE: [u32; 51] = position_base();

/// MSB-first reader over 16-bit little-endian words, 64-bit buffer, zeros past the end.
struct Bits<'a> {
    data: &'a [u8],
    /// Where the stream last restarted: words are counted from here, not from byte 0.
    base: usize,
    pos: usize,
    buf: u64,
    n: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Bits {
            data,
            base: 0,
            pos: 0,
            buf: 0,
            n: 0,
        }
    }

    #[inline(always)]
    fn load32(&self) -> u32 {
        let b = match self.data.get(self.pos..self.pos + 4) {
            Some(s) => [s[0], s[1], s[2], s[3]],
            None => self.load32_tail(),
        };
        (u32::from(b[1]) << 24) | (u32::from(b[0]) << 16) | (u32::from(b[3]) << 8) | u32::from(b[2])
    }

    #[cold]
    fn load32_tail(&self) -> [u8; 4] {
        let mut b = [0u8; 4];
        for (k, v) in b.iter_mut().enumerate() {
            *v = self.data.get(self.pos + k).copied().unwrap_or(0);
        }
        b
    }

    /// Leaves at least 33 bits in the buffer.
    #[inline(always)]
    fn refill(&mut self) {
        if self.n <= 32 {
            self.buf |= u64::from(self.load32()) << (32 - self.n);
            self.n += 32;
            self.pos += 4;
        }
    }

    #[inline(always)]
    fn consume(&mut self, k: u32) {
        self.buf <<= k;
        self.n -= k;
    }

    /// Reads k <= 32 bits.
    #[inline(always)]
    fn read(&mut self, k: u32) -> u32 {
        if k == 0 {
            return 0;
        }
        self.refill();
        let v = (self.buf >> (64 - k)) as u32;
        self.consume(k);
        v
    }

    fn consumed_bits(&self) -> usize {
        self.pos * 8 - self.n as usize
    }

    /// Wine's INIT_BITSTREAM at byte `pos`.
    fn restart_at(&mut self, pos: usize) {
        self.base = pos;
        self.pos = pos;
        self.buf = 0;
        self.n = 0;
    }
}

/// Canonical Huffman decoder: a direct table for codes up to TB bits, a canonical walk above.
/// An all-zero length table decodes symbol 0 with no bits, as Wine's does.
struct Huff<const TB: u32, const NT: usize, const NSYMS: usize> {
    table: [u16; NT],
    first: [u32; 17],
    count: [u32; 17],
    offs: [u16; 17],
    syms: [u16; NSYMS],
}

impl<const TB: u32, const NT: usize, const NSYMS: usize> Huff<TB, NT, NSYMS> {
    fn new() -> Self {
        Huff {
            table: [0; NT],
            first: [0; 17],
            count: [0; 17],
            offs: [0; 17],
            syms: [0; NSYMS],
        }
    }

    /// Builds from `lens[..NSYMS]`; lengths above 16 take no code (Wine ignores them too). Errors
    /// on an over-full table, and on an incomplete one unless every length is zero.
    fn build(&mut self, lens: &[u8]) -> Result<(), Error> {
        let lens = &lens[..NSYMS];
        let mut count = [0u32; 17];
        for &l in lens {
            if (1..=16).contains(&l) {
                count[l as usize] += 1;
            }
        }
        let mut kraft = 0u32;
        for (l, &c) in count.iter().enumerate().skip(1) {
            kraft += c << (16 - l);
        }
        if kraft != 1 << 16 {
            if kraft == 0 && lens.iter().all(|&l| l == 0) {
                self.table.fill(0);
                self.count = [0; 17];
                return Ok(());
            }
            return Err(Error::IllegalData);
        }
        let mut next = [0u32; 17];
        let mut code = 0u32;
        let mut off = 0u16;
        for l in 1..=16 {
            code = (code + count[l - 1]) << 1;
            next[l] = code;
            self.first[l] = code;
            self.offs[l] = off;
            off += count[l] as u16;
        }
        self.count = count;
        let mut fill = [0u16; 17];
        for (s, &l) in lens.iter().enumerate() {
            if !(1..=16).contains(&l) {
                continue;
            }
            let l = u32::from(l);
            let c = next[l as usize];
            next[l as usize] += 1;
            self.syms[(self.offs[l as usize] + fill[l as usize]) as usize] = s as u16;
            fill[l as usize] += 1;
            if l <= TB {
                let start = (c << (TB - l)) as usize;
                let e = ((s as u16) << 5) | l as u16;
                self.table[start..start + (1 << (TB - l))].fill(e);
            } else {
                self.table[(c >> (l - TB)) as usize] = LONG;
            }
        }
        Ok(())
    }

    /// Needs at least 16 bits in the buffer.
    #[inline(always)]
    fn decode(&self, b: &mut Bits) -> usize {
        let e = self.table[(b.buf >> (64 - TB)) as usize];
        let l = u32::from(e & 31);
        if l != u32::from(LONG) {
            b.consume(l);
            return usize::from(e >> 5);
        }
        self.decode_long(b)
    }

    #[cold]
    fn decode_long(&self, b: &mut Bits) -> usize {
        let peek = (b.buf >> 48) as u32;
        for l in TB + 1..=16 {
            let c = peek >> (16 - l);
            let i = c.wrapping_sub(self.first[l as usize]);
            if i < self.count[l as usize] {
                b.consume(l);
                return usize::from(self.syms[usize::from(self.offs[l as usize]) + i as usize]);
            }
        }
        unreachable!("a complete canonical table decodes every 16-bit pattern")
    }
}

pub struct Lzx {
    wsize: usize,
    hist: Vec<u8>,
    p: usize,
    vpos: usize,
    r: [u32; 3],
    main_elements: usize,
    header_read: bool,
    frames_read: u32,
    block_remaining: usize,
    block_length: usize,
    block_type: u8,
    intel_filesize: i32,
    intel_curpos: i32,
    intel_started: bool,
    main_len: [u8; MAIN_MAXSYMBOLS + LENTABLE_SAFETY],
    length_len: [u8; LENGTH_MAXSYMBOLS + LENTABLE_SAFETY],
    aligned_len: [u8; 8],
    pre_len: [u8; 20],
    main: Box<Huff<12, 4096, MAIN_MAXSYMBOLS>>,
    length: Box<Huff<12, 4096, LENGTH_MAXSYMBOLS>>,
    aligned: Huff<7, 128, 8>,
    pre: Huff<8, 256, 20>,
}

const SLACK: usize = MAX_MATCH + 64;

/// A zeroed buffer, or NoMemory where vec! would abort (Wine's DECR_NOMEMORY).
pub(crate) fn zeroed(len: usize) -> Result<Vec<u8>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::NoMemory)?;
    v.resize(len, 0);
    Ok(v)
}

impl Lzx {
    /// `window_bits` is the folder's `(typeCompress >> 8) & 0x1f`.
    pub fn new(window_bits: u32) -> Result<Self, Error> {
        if !(15..=21).contains(&window_bits) {
            return Err(Error::DataFormat);
        }
        let wsize = 1usize << window_bits;
        Ok(Lzx {
            wsize,
            hist: zeroed(2 * wsize + FRAME + SLACK)?,
            p: wsize,
            vpos: 0,
            r: [1; 3],
            main_elements: main_elements(window_bits),
            header_read: false,
            frames_read: 0,
            block_remaining: 0,
            block_length: 0,
            block_type: 0,
            intel_filesize: 0,
            intel_curpos: 0,
            intel_started: false,
            main_len: [0; MAIN_MAXSYMBOLS + LENTABLE_SAFETY],
            length_len: [0; LENGTH_MAXSYMBOLS + LENTABLE_SAFETY],
            aligned_len: [0; 8],
            pre_len: [0; 20],
            main: Box::new(Huff::new()),
            length: Box::new(Huff::new()),
            aligned: Huff::new(),
            pre: Huff::new(),
        })
    }

    /// Starts a new folder, reusing the history buffer when it is big enough (Wine reuses its
    /// window the same way); the history before the folder's first byte reads as zeros.
    pub fn reset(&mut self, window_bits: u32) -> Result<(), Error> {
        if !(15..=21).contains(&window_bits) {
            return Err(Error::DataFormat);
        }
        let wsize = 1usize << window_bits;
        let len = 2 * wsize + FRAME + SLACK;
        if self.hist.len() < len {
            self.hist = zeroed(len)?;
        } else {
            self.hist[..wsize].fill(0);
        }
        self.wsize = wsize;
        self.p = wsize;
        self.vpos = 0;
        self.r = [1; 3];
        self.main_elements = main_elements(window_bits);
        self.header_read = false;
        self.frames_read = 0;
        self.block_remaining = 0;
        self.block_length = 0;
        self.block_type = 0;
        self.intel_filesize = 0;
        self.intel_curpos = 0;
        self.intel_started = false;
        self.main_len.fill(0);
        self.length_len.fill(0);
        Ok(())
    }

    fn read_lens(
        pre: &mut Huff<8, 256, 20>,
        pre_len: &mut [u8; 20],
        lens: &mut [u8],
        first: usize,
        last: usize,
        b: &mut Bits,
    ) -> Result<(), Error> {
        for l in pre_len.iter_mut() {
            *l = b.read(4) as u8;
        }
        pre.build(pre_len)?;
        let mut x = first;
        while x < last {
            b.refill();
            let z = pre.decode(b);
            let (run, v) = match z {
                17 => (b.read(4) as usize + 4, 0u8),
                18 => (b.read(5) as usize + 20, 0u8),
                19 => {
                    let run = b.read(1) as usize + 4;
                    b.refill();
                    let z = pre.decode(b) as i32;
                    (run, delta(lens[x], z))
                }
                z => (1, delta(lens[x], z as i32)),
            };
            let dst = lens.get_mut(x..x + run).ok_or(Error::IllegalData)?;
            dst.fill(v);
            x += run;
        }
        Ok(())
    }

    fn read_block_header(&mut self, b: &mut Bits, input_len: usize) -> Result<(), Error> {
        if self.block_type == BLOCK_UNCOMPRESSED {
            let pos = b.pos + (self.block_length & 1);
            b.restart_at(pos);
        }
        self.block_type = b.read(3) as u8;
        let i = b.read(16) as usize;
        let j = b.read(8) as usize;
        self.block_length = (i << 8) | j;
        self.block_remaining = self.block_length;
        match self.block_type {
            BLOCK_VERBATIM | BLOCK_ALIGNED => {
                if self.block_type == BLOCK_ALIGNED {
                    for k in 0..8 {
                        self.aligned_len[k] = b.read(3) as u8;
                    }
                    self.aligned.build(&self.aligned_len)?;
                }
                Self::read_lens(
                    &mut self.pre,
                    &mut self.pre_len,
                    &mut self.main_len,
                    0,
                    256,
                    b,
                )?;
                Self::read_lens(
                    &mut self.pre,
                    &mut self.pre_len,
                    &mut self.main_len,
                    256,
                    self.main_elements,
                    b,
                )?;
                self.main.build(&self.main_len)?;
                if self.main_len[0xE8] != 0 {
                    self.intel_started = true;
                }
                Self::read_lens(
                    &mut self.pre,
                    &mut self.pre_len,
                    &mut self.length_len,
                    0,
                    NUM_SECONDARY_LENGTHS,
                    b,
                )?;
                self.length.build(&self.length_len)?;
            }
            BLOCK_UNCOMPRESSED => {
                self.intel_started = true;
                let pos = b.base + 2 * ((b.consumed_bits() - b.base * 8) / 16 + 1);
                b.restart_at(pos);
                for k in 0..3 {
                    let mut v = [0u8; 4];
                    for (n, x) in v.iter_mut().enumerate() {
                        *x = b.data.get(b.pos + n).copied().unwrap_or(0);
                    }
                    self.r[k] = u32::from_le_bytes(v);
                    b.pos += 4;
                }
                if b.pos > input_len + 2 {
                    return Err(Error::IllegalData);
                }
            }
            _ => return Err(Error::IllegalData),
        }
        Ok(())
    }

    /// Decodes one CFDATA block (`input`, its compressed bytes) into `out`, whose length is the
    /// block's uncompressed size (at most [`FRAME`]).
    pub fn decode_frame(&mut self, input: &[u8], out: &mut [u8]) -> Result<(), Error> {
        let outlen = out.len();
        if outlen > FRAME {
            return Err(Error::DataFormat);
        }
        if self.p + FRAME + SLACK > 2 * self.wsize + FRAME + SLACK {
            let from = self.p - self.wsize;
            self.hist.copy_within(from..self.p, 0);
            self.p = self.wsize;
        }
        let mut b = Bits::new(input);
        if !self.header_read {
            let (mut i, mut j) = (0u32, 0u32);
            if b.read(1) != 0 {
                i = b.read(16);
                j = b.read(16);
            }
            self.intel_filesize = ((i << 16) | j) as i32;
            self.header_read = true;
        }
        let mut togo = outlen;
        while togo > 0 {
            if self.block_remaining == 0 {
                self.read_block_header(&mut b, input.len())?;
            }
            if b.consumed_bits() > input.len() * 8 + 16 {
                return Err(Error::IllegalData);
            }
            while self.block_remaining > 0 && togo > 0 {
                let this_run = self.block_remaining.min(togo);
                togo -= this_run;
                self.block_remaining -= this_run;
                self.vpos &= self.wsize - 1;
                if self.vpos + this_run > self.wsize {
                    return Err(Error::DataFormat);
                }
                let written = match self.block_type {
                    BLOCK_VERBATIM => self.run::<false>(&mut b, this_run)?,
                    BLOCK_ALIGNED => self.run::<true>(&mut b, this_run)?,
                    BLOCK_UNCOMPRESSED => {
                        let src = input
                            .get(b.pos..b.pos + this_run)
                            .ok_or(Error::IllegalData)?;
                        // verbatim runs may overrun their block by a match each, so several tiny
                        // ones can carry p past the frame's slack before a stored block
                        let dst = self
                            .hist
                            .get_mut(self.p..self.p + this_run)
                            .ok_or(Error::DataFormat)?;
                        dst.copy_from_slice(src);
                        b.pos += this_run;
                        self.p += this_run;
                        this_run
                    }
                    _ => return Err(Error::IllegalData),
                };
                self.vpos += written;
            }
        }
        if self.vpos != 0 && self.vpos < outlen {
            return Err(Error::DataFormat);
        }
        out.copy_from_slice(&self.hist[self.p - outlen..self.p]);
        let frame = self.frames_read;
        self.frames_read = self.frames_read.wrapping_add(1);
        if frame < 32768 && self.intel_filesize != 0 {
            if outlen <= 6 || !self.intel_started {
                self.intel_curpos = self.intel_curpos.wrapping_add(outlen as i32);
            } else {
                let curpos = self.intel_curpos;
                self.intel_curpos = curpos.wrapping_add(outlen as i32);
                e8_translate(out, curpos, self.intel_filesize);
            }
        }
        Ok(())
    }

    /// Decodes a verbatim or aligned run of `this_run` bytes; returns the bytes written, which a
    /// final match may take past `this_run` (Wine keeps those, and so do we).
    #[inline(always)]
    fn run<const ALIGNED: bool>(&mut self, b: &mut Bits, this_run: usize) -> Result<usize, Error> {
        let start = self.p;
        let limit = start + (self.wsize - self.vpos);
        let mut p = start;
        let end = start + this_run;
        // Every write below lands in hist[start..end + MAX_MATCH + 7]: literals at p < end, a
        // match of at most MAX_MATCH bytes starting before end, plus copy_match's 7-byte overcopy.
        // Only a stream of many tiny overrunning blocks gets here without that room.
        if end + MAX_MATCH + 8 > self.hist.len() {
            return Err(Error::DataFormat);
        }
        let [mut r0, mut r1, mut r2] = self.r;
        let wsize = self.wsize;
        let hist = &mut self.hist[..];
        let main = &*self.main;
        let length = &*self.length;
        let aligned = &self.aligned;
        while p < end {
            b.refill();
            let sym = main.decode(b);
            if sym < NUM_CHARS {
                // SAFETY: p < end and end + MAX_MATCH + 8 <= hist.len() (checked above).
                unsafe { *hist.get_unchecked_mut(p) = sym as u8 };
                p += 1;
                continue;
            }
            let m = sym - NUM_CHARS;
            let mut len = m & 7;
            if len == 7 {
                b.refill();
                len += length.decode(b);
            }
            len += MIN_MATCH;
            let slot = m >> 3;
            let off = if slot > 2 {
                let extra = u32::from(EXTRA_BITS[slot]);
                let base = POSITION_BASE[slot].wrapping_sub(2);
                let o = if !ALIGNED {
                    if slot == 3 {
                        1
                    } else {
                        base.wrapping_add(b.read(extra))
                    }
                } else if extra > 3 {
                    let v = b.read(extra - 3);
                    b.refill();
                    base.wrapping_add(v << 3)
                        .wrapping_add(aligned.decode(b) as u32)
                } else if extra == 3 {
                    b.refill();
                    base.wrapping_add(aligned.decode(b) as u32)
                } else if extra > 0 {
                    base.wrapping_add(b.read(extra))
                } else {
                    1
                };
                r2 = r1;
                r1 = r0;
                r0 = o;
                o
            } else if slot == 0 {
                r0
            } else if slot == 1 {
                std::mem::swap(&mut r1, &mut r0);
                r0
            } else {
                std::mem::swap(&mut r2, &mut r0);
                r0
            };
            let off = if off == 0 { wsize } else { off as usize };
            if off > wsize || p + len > limit {
                return Err(Error::DataFormat);
            }
            // SAFETY: off <= wsize <= p (the history starts wsize bytes into hist), and
            // p < end, len <= MAX_MATCH, so p + len + 7 < end + MAX_MATCH + 8 <= hist.len().
            unsafe { copy_match(hist.as_mut_ptr(), p, off, len) };
            p += len;
        }
        self.r = [r0, r1, r2];
        self.p = p;
        Ok(p - start)
    }
}

fn main_elements(window_bits: u32) -> usize {
    let posn_slots = match window_bits {
        20 => 42,
        21 => 50,
        w => (w as usize) << 1,
    };
    NUM_CHARS + (posn_slots << 3)
}

#[inline(always)]
fn delta(prev: u8, z: i32) -> u8 {
    let mut v = i32::from(prev) - z;
    if v < 0 {
        v += 17;
    }
    v as u8
}

/// Copies `len` bytes from `p - off` to `p`; may write up to 7 bytes past `p + len`, which is
/// free space ahead of the history.
///
/// # Safety
/// `off <= p`, `off >= 1`, and `hist` is valid for writes up to `p + len + 7`.
#[inline(always)]
unsafe fn copy_match(hist: *mut u8, p: usize, off: usize, len: usize) {
    // SAFETY: the caller's bounds; with off >= 8 each 8-byte read ends at or before the write's
    // start, so it reads bytes already final.
    unsafe {
        let mut dst = hist.add(p);
        let mut src = hist.add(p - off);
        let end = dst.add(len);
        if off >= 8 {
            while dst < end {
                dst.cast::<u64>()
                    .write_unaligned(src.cast::<u64>().read_unaligned());
                dst = dst.add(8);
                src = src.add(8);
            }
        } else {
            while dst < end {
                *dst = *src;
                dst = dst.add(1);
                src = src.add(1);
            }
        }
    }
}

fn e8_translate(data: &mut [u8], mut curpos: i32, filesize: i32) {
    let end = data.len().saturating_sub(10);
    let mut i = 0;
    while i < end {
        let skip = find_e8(&data[i..end]);
        curpos = curpos.wrapping_add(skip as i32);
        i += skip;
        if i >= end {
            break;
        }
        i += 1;
        let abs = i32::from_le_bytes([data[i], data[i + 1], data[i + 2], data[i + 3]]);
        if abs >= curpos.wrapping_neg() && abs < filesize {
            let rel = if abs >= 0 {
                abs.wrapping_sub(curpos)
            } else {
                abs.wrapping_add(filesize)
            };
            data[i..i + 4].copy_from_slice(&rel.to_le_bytes());
        }
        i += 4;
        curpos = curpos.wrapping_add(5);
    }
}

/// Index of the first 0xE8 in `d`, or `d.len()`.
#[inline]
fn find_e8(d: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let mut i = 0;
    while i + 8 <= d.len() {
        let w = u64::from_le_bytes([
            d[i],
            d[i + 1],
            d[i + 2],
            d[i + 3],
            d[i + 4],
            d[i + 5],
            d[i + 6],
            d[i + 7],
        ]) ^ (0xE8 * LO);
        let z = w.wrapping_sub(LO) & !w & HI;
        if z != 0 {
            return i + (z.trailing_zeros() / 8) as usize;
        }
        i += 8;
    }
    while i < d.len() && d[i] != 0xE8 {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_match_wine() {
        assert_eq!(&EXTRA_BITS[..12], &[0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4]);
        assert_eq!(EXTRA_BITS[36], 17);
        assert_eq!(EXTRA_BITS[50], 17);
        assert_eq!(POSITION_BASE[37], 393216);
        assert_eq!(POSITION_BASE[50], 2097152);
    }

    /// LZX bits: 16-bit little-endian words, read most significant bit first.
    struct W {
        out: Vec<u8>,
        acc: u32,
        n: u32,
    }

    impl W {
        fn put(&mut self, v: u32, k: u32) {
            for i in (0..k).rev() {
                self.acc = (self.acc << 1) | ((v >> i) & 1);
                self.n += 1;
                if self.n == 16 {
                    self.out.extend_from_slice(&(self.acc as u16).to_le_bytes());
                    self.acc = 0;
                    self.n = 0;
                }
            }
        }
        fn bits(&self) -> usize {
            self.out.len() * 8 + self.n as usize
        }
    }

    /// One frame of `blocks` one-byte verbatim blocks, each a single 256-byte match that runs
    /// 255 bytes past its block, then a stored block of `stored` bytes.
    fn overrun_frame(blocks: usize, stored: usize) -> Vec<u8> {
        let mut w = W {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        w.put(0, 1);
        let main_elements = super::main_elements(15);
        for blk in 0..blocks {
            w.put(u32::from(BLOCK_VERBATIM), 3);
            w.put(0, 16);
            w.put(1, 8);
            // trees: a pretree of symbols 0 and 16 (delta 0 and +1) with one-bit codes; the
            // first block sets the lengths, later ones repeat them
            for (first, last, ones) in [
                (0, 256, &[0x41usize][..]),
                (256, main_elements, &[256 + 7][..]),
                (0, NUM_SECONDARY_LENGTHS, &[0, 247][..]),
            ] {
                for k in 0..20 {
                    w.put(u32::from(k == 0 || k == 16), 4);
                }
                for x in first..last {
                    w.put(u32::from(blk == 0 && ones.contains(&x)), 1);
                }
            }
            // main 256+7 (repeat match r0 = 1, length via the length tree), length 247: 256
            w.put(1, 1);
            w.put(1, 1);
        }
        w.put(u32::from(BLOCK_UNCOMPRESSED), 3);
        w.put(0, 16);
        w.put(stored as u32, 8);
        let pad = 16 * (w.bits() / 16 + 1) - w.bits();
        w.put(0, pad as u32);
        for _ in 0..3 {
            w.put(1, 16);
            w.put(0, 16);
        }
        w.out.extend(std::iter::repeat_n(0x5a, stored));
        w.out
    }

    #[test]
    fn stored_block_after_overrunning_verbatim_blocks() {
        let mut out = vec![0u8; FRAME];
        // 255 blocks reach p = 32768 + 255 * 256, 577 bytes short of the end; in range
        let mut d = Lzx::new(15).unwrap();
        assert_eq!(
            d.decode_frame(&overrun_frame(255, 8), &mut out[..263]),
            Ok(())
        );
        // the 257th leaves 65 bytes of hist, so a 200-byte stored block overruns it
        let mut d = Lzx::new(15).unwrap();
        assert_eq!(
            d.decode_frame(&overrun_frame(257, 200), &mut out[..457]),
            Err(Error::DataFormat)
        );
    }

    #[test]
    fn window_bits_checked() {
        assert!(Lzx::new(14).is_err());
        assert!(Lzx::new(22).is_err());
        assert!(Lzx::new(21).is_ok());
    }
}
