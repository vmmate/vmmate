//! Simple in-place filters (BCJ x86, ARM64, Delta) and the streaming adapter that runs
//! them over a reader, plus `Exact`, which pins a coder output to its declared size.

use std::io::{self, Read};

use crate::corrupt;

/// An in-place, position-tracking filter. `code` converts a prefix of `buf` and returns
/// its length; the unconverted tail is presented again with more data appended. At end of
/// input the remaining tail is passed through unconverted (as 7-Zip / xz do).
pub(crate) trait Filter {
    fn code(&mut self, buf: &mut [u8]) -> usize;
}

/// x86 BCJ (7z method 03 03 01 03), from the public-domain xz/7-Zip algorithm.
pub(crate) struct BcjX86 {
    encoder: bool,
    pos: u32,
    prev_mask: u32,
    prev_pos: u32,
}

impl BcjX86 {
    pub(crate) fn new(encoder: bool, start: u32) -> Self {
        BcjX86 {
            encoder,
            pos: start,
            prev_mask: 0,
            prev_pos: start.wrapping_sub(5),
        }
    }
}

#[inline(always)]
fn test_ms_byte(b: u8) -> bool {
    b == 0 || b == 0xFF
}

impl Filter for BcjX86 {
    fn code(&mut self, buf: &mut [u8]) -> usize {
        const MASK_TO_ALLOWED: [bool; 8] = [true, true, true, false, true, false, false, false];
        const MASK_TO_BIT_NUMBER: [u32; 8] = [0, 1, 2, 2, 3, 3, 3, 3];
        let size = buf.len();
        if size < 5 {
            return 0;
        }
        let now = self.pos;
        let mut prev_mask = self.prev_mask;
        let mut prev_pos = self.prev_pos;
        if now.wrapping_sub(prev_pos) > 5 {
            prev_pos = now.wrapping_sub(5);
        }
        let limit = size - 5;
        let mut i = 0usize;
        while i <= limit {
            let b = buf[i];
            if b != 0xE8 && b != 0xE9 {
                i += 1;
                continue;
            }
            let offset = now.wrapping_add(i as u32).wrapping_sub(prev_pos);
            prev_pos = now.wrapping_add(i as u32);
            if offset > 5 {
                prev_mask = 0;
            } else {
                for _ in 0..offset {
                    prev_mask &= 0x77;
                    prev_mask <<= 1;
                }
            }
            let b4 = buf[i + 4];
            if test_ms_byte(b4)
                && MASK_TO_ALLOWED[((prev_mask >> 1) & 7) as usize]
                && (prev_mask >> 1) < 0x10
            {
                let mut src = u32::from_le_bytes([buf[i + 1], buf[i + 2], buf[i + 3], b4]);
                let mut dest;
                loop {
                    let ip = now.wrapping_add(i as u32).wrapping_add(5);
                    dest = if self.encoder {
                        src.wrapping_add(ip)
                    } else {
                        src.wrapping_sub(ip)
                    };
                    if prev_mask == 0 {
                        break;
                    }
                    let idx = MASK_TO_BIT_NUMBER[((prev_mask >> 1) & 7) as usize];
                    let bb = (dest >> (24 - idx * 8)) as u8;
                    if !test_ms_byte(bb) {
                        break;
                    }
                    src = dest ^ ((1u32 << (32 - idx * 8)) - 1);
                }
                buf[i + 4] = !(((dest >> 24) & 1).wrapping_sub(1)) as u8;
                buf[i + 3] = (dest >> 16) as u8;
                buf[i + 2] = (dest >> 8) as u8;
                buf[i + 1] = dest as u8;
                i += 5;
                prev_mask = 0;
            } else {
                i += 1;
                prev_mask |= 1;
                if test_ms_byte(b4) {
                    prev_mask |= 0x10;
                }
            }
        }
        self.prev_mask = prev_mask;
        self.prev_pos = prev_pos;
        self.pos = now.wrapping_add(i as u32);
        i
    }
}

/// ARM64 branch filter (7z method 0A), from the public-domain xz/7-Zip algorithm.
pub(crate) struct Arm64 {
    encoder: bool,
    pos: u32,
}

impl Arm64 {
    pub(crate) fn new(encoder: bool, start: u32) -> Self {
        Arm64 {
            encoder,
            pos: start,
        }
    }
}

impl Filter for Arm64 {
    fn code(&mut self, buf: &mut [u8]) -> usize {
        let mut i = 0usize;
        while i + 4 <= buf.len() {
            let pc = self.pos.wrapping_add(i as u32);
            let mut instr = u32::from_le_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
            if (instr >> 26) == 0x25 {
                let src = instr;
                let mut p = pc >> 2;
                if !self.encoder {
                    p = 0u32.wrapping_sub(p);
                }
                instr = 0x9400_0000 | (src.wrapping_add(p) & 0x03FF_FFFF);
                buf[i..i + 4].copy_from_slice(&instr.to_le_bytes());
            } else if (instr & 0x9F00_0000) == 0x9000_0000 {
                let src = ((instr >> 29) & 3) | ((instr >> 3) & 0x001F_FFFC);
                if (src.wrapping_add(0x0002_0000) & 0x001C_0000) == 0 {
                    instr &= 0x9000_001F;
                    let mut p = pc >> 12;
                    if !self.encoder {
                        p = 0u32.wrapping_sub(p);
                    }
                    let dest = src.wrapping_add(p);
                    instr |= (dest & 3) << 29;
                    instr |= (dest & 0x0003_FFFC) << 3;
                    instr |= 0u32.wrapping_sub(dest & 0x0002_0000) & 0x00E0_0000;
                    buf[i..i + 4].copy_from_slice(&instr.to_le_bytes());
                }
            }
            i += 4;
        }
        self.pos = self.pos.wrapping_add(i as u32);
        i
    }
}

/// Delta filter (7z method 03): `out[i] = in[i] + out[i - dist]`.
pub(crate) struct Delta {
    encoder: bool,
    dist: usize,
    hist: [u8; 256],
    idx: u8,
}

impl Delta {
    pub(crate) fn new(encoder: bool, dist: usize) -> Self {
        Delta {
            encoder,
            dist: dist.clamp(1, 256),
            hist: [0; 256],
            idx: 0,
        }
    }
}

impl Filter for Delta {
    fn code(&mut self, buf: &mut [u8]) -> usize {
        let dist = self.dist as u8; // 256 wraps to 0: same slot, read before write.
        for b in buf.iter_mut() {
            let back = self.hist[self.idx.wrapping_sub(dist) as usize];
            if self.encoder {
                let orig = *b;
                *b = orig.wrapping_sub(back);
                self.hist[self.idx as usize] = orig;
            } else {
                *b = b.wrapping_add(back);
                self.hist[self.idx as usize] = *b;
            }
            self.idx = self.idx.wrapping_add(1);
        }
        buf.len()
    }
}

const FILTER_BUF: usize = 1 << 16;

/// Runs a [`Filter`] over a reader.
pub(crate) struct FilterReader<R, F> {
    inner: R,
    filter: F,
    buf: Box<[u8]>,
    /// buf[start..ready] is converted output; buf[ready..end] is pending input.
    start: usize,
    ready: usize,
    end: usize,
    eof: bool,
}

impl<R: Read, F: Filter> FilterReader<R, F> {
    pub(crate) fn new(inner: R, filter: F) -> Self {
        FilterReader {
            inner,
            filter,
            buf: vec![0u8; FILTER_BUF].into_boxed_slice(),
            start: 0,
            ready: 0,
            end: 0,
            eof: false,
        }
    }
}

impl<R: Read, F: Filter> Read for FilterReader<R, F> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.start == self.ready {
            if self.eof {
                if self.ready == self.end {
                    return Ok(0);
                }
                // Unconvertible tail passes through.
                self.ready = self.end;
                break;
            }
            // Move the pending tail to the front and refill.
            self.buf.copy_within(self.ready..self.end, 0);
            self.end -= self.ready;
            self.start = 0;
            self.ready = 0;
            while self.end < self.buf.len() {
                match self.inner.read(&mut self.buf[self.end..]) {
                    Ok(0) => {
                        self.eof = true;
                        break;
                    }
                    Ok(n) => self.end += n.min(self.buf.len() - self.end),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => return Err(e),
                }
            }
            self.ready = self.filter.code(&mut self.buf[..self.end]);
            if self.ready > self.end {
                return Err(corrupt("filter: internal size error"));
            }
        }
        let n = (self.ready - self.start).min(out.len());
        out[..n].copy_from_slice(&self.buf[self.start..self.start + n]);
        self.start += n;
        Ok(n)
    }
}

/// Yields exactly `size` bytes from `inner`, failing if it ends early.
pub(crate) struct Exact<R> {
    inner: R,
    remaining: u64,
    what: &'static str,
}

impl<R: Read> Exact<R> {
    pub(crate) fn new(inner: R, size: u64, what: &'static str) -> Self {
        Exact {
            inner,
            remaining: size,
            what,
        }
    }
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || out.is_empty() {
            return Ok(0);
        }
        let want = (out.len() as u64).min(self.remaining) as usize;
        let n = self.inner.read(&mut out[..want])?;
        if n == 0 {
            return Err(corrupt(format!(
                "{}: stream shorter than declared size",
                self.what
            )));
        }
        let n = n.min(want);
        self.remaining -= n as u64;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run<F: Filter>(f: F, data: &[u8]) -> Vec<u8> {
        let mut r = FilterReader::new(data, f);
        let mut out = Vec::new();
        // Small reads exercise the tail-carry path.
        let mut chunk = [0u8; 7];
        loop {
            let n = r.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&chunk[..n]);
        }
        out
    }

    fn sample_code(n: usize) -> Vec<u8> {
        // Pseudo-x86-ish bytes with lots of E8/E9 and 00/FF high bytes.
        let mut s = 0x1234_5678u32;
        (0..n)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                match i % 11 {
                    0 => 0xE8,
                    4 => 0x00,
                    6 => 0xE9,
                    10 => 0xFF,
                    _ => s as u8,
                }
            })
            .collect()
    }

    #[test]
    fn delta_known_vector() {
        // dist 1: running sum.
        let enc = [1u8, 1, 1, 1, 0xFF];
        assert_eq!(run(Delta::new(false, 1), &enc), vec![1, 2, 3, 4, 3]);
        // dist 2: interleaved channels.
        let enc = [10u8, 20, 1, 2, 1, 2];
        assert_eq!(
            run(Delta::new(false, 2), &enc),
            vec![10, 20, 11, 22, 12, 24]
        );
    }

    #[test]
    fn delta_roundtrip_all_distances() {
        let data = sample_code(3000);
        for dist in [1usize, 2, 3, 4, 7, 255, 256] {
            let enc = run(Delta::new(true, dist), &data);
            assert_eq!(run(Delta::new(false, dist), &enc), data, "dist {dist}");
        }
    }

    #[test]
    fn bcj_x86_known_vector() {
        // CALL rel32 at offset 0 with absolute target 0x105 encodes to absolute; the
        // decoder turns it back into rel32 = 0x100 (target - (pos + 5)).
        let enc = [0xE8u8, 0x05, 0x01, 0x00, 0x00, 0x90, 0x90, 0x90, 0x90, 0x90];
        let dec = run(BcjX86::new(false, 0), &enc);
        assert_eq!(&dec[..5], &[0xE8, 0x00, 0x01, 0x00, 0x00]);
        assert_eq!(&dec[5..], &enc[5..]);
    }

    #[test]
    fn bcj_x86_roundtrip() {
        let data = sample_code(100_000);
        let enc = run(BcjX86::new(true, 0), &data);
        assert_ne!(enc, data, "filter must change something");
        assert_eq!(run(BcjX86::new(false, 0), &enc), data);
    }

    #[test]
    fn arm64_known_vector_and_roundtrip() {
        // BL with imm26 = 4 at pc 0x1000: encoded absolute = 4 + 0x1000/4 = 0x404.
        let mut enc = vec![0u8; 0x1000];
        enc.extend_from_slice(&(0x9400_0404u32).to_le_bytes());
        let dec = run(Arm64::new(false, 0), &enc);
        assert_eq!(&dec[0x1000..], &(0x9400_0004u32).to_le_bytes());
        let data: Vec<u8> = sample_code(40_000)
            .chunks(4)
            .enumerate()
            .flat_map(|(i, c)| match i % 3 {
                0 => (0x9400_0000u32 | (i as u32 * 77)).to_le_bytes().to_vec(),
                1 => (0x9000_0000u32 | ((i as u32 & 3) << 29) | 0x45)
                    .to_le_bytes()
                    .to_vec(),
                _ => c.to_vec(),
            })
            .collect();
        let enc = run(Arm64::new(true, 0), &data);
        assert_ne!(enc, data);
        assert_eq!(run(Arm64::new(false, 0), &enc), data);
    }

    #[test]
    fn exact_errors_when_short() {
        let mut r = Exact::new(&[1u8, 2, 3][..], 5, "t");
        let mut out = Vec::new();
        assert!(r.read_to_end(&mut out).is_err());
        let mut r = Exact::new(&[1u8, 2, 3][..], 2, "t");
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, vec![1, 2]);
    }
}
