//! BCJ2 (7z method 03 03 01 1B): the 4-stream x86 branch converter.
//!
//! Inputs: 0 = main stream, 1 = CALL targets (big-endian u32), 2 = JUMP targets, 3 = range
//! coded "was this E8/E9/Jcc converted?" bits. Output: the reconstructed x86 code.

use std::io::{self, Read};

use crate::corrupt;
use crate::inbuf::InBuf;
use crate::lzma::Rc;

pub(crate) struct Bcj2Reader<R> {
    main: InBuf<R>,
    call: InBuf<R>,
    jump: InBuf<R>,
    rc_in: InBuf<R>,
    rc: Option<Rc>,
    probs: [u16; 258],
    prev: u8,
    out_pos: u32,
    pending: [u8; 4],
    pend_idx: usize,
    remaining: u64,
}

impl<R: Read> Bcj2Reader<R> {
    pub(crate) fn new(main: R, call: R, jump: R, rc: R, unpack_size: u64) -> Self {
        Bcj2Reader {
            main: InBuf::new(main),
            call: InBuf::with_capacity(call, 1 << 14),
            jump: InBuf::with_capacity(jump, 1 << 14),
            rc_in: InBuf::with_capacity(rc, 1 << 14),
            rc: None,
            probs: [1024; 258],
            prev: 0,
            out_pos: 0,
            pending: [0; 4],
            pend_idx: 4,
            remaining: unpack_size,
        }
    }
}

#[inline(always)]
fn is_j(b0: u8, b1: u8) -> bool {
    (b1 & 0xFE) == 0xE8 || (b0 == 0x0F && (b1 & 0xF0) == 0x80)
}

impl<R: Read> Read for Bcj2Reader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 || out.is_empty() {
            return Ok(0);
        }
        if self.rc.is_none() {
            self.rc = Some(Rc::init(&mut self.rc_in, false)?);
        }
        let rc = self.rc.as_mut().expect("initialised above");
        let want = (out.len() as u64).min(self.remaining) as usize;
        let mut i = 0usize;
        while i < want {
            if self.pend_idx < 4 {
                out[i] = self.pending[self.pend_idx];
                self.pend_idx += 1;
                i += 1;
                self.out_pos = self.out_pos.wrapping_add(1);
                continue;
            }
            // Copy main-stream bytes up to and including the next branch opcode.
            let avail = self.main.available();
            if avail.is_empty() {
                break;
            }
            let maxn = avail.len().min(want - i);
            let mut prev = self.prev;
            let mut k = 0usize;
            let mut found = false;
            let mut jprev = 0u8;
            while k < maxn {
                let b = avail[k];
                k += 1;
                if is_j(prev, b) {
                    found = true;
                    jprev = prev;
                    prev = b;
                    break;
                }
                prev = b;
            }
            out[i..i + k].copy_from_slice(&avail[..k]);
            self.main.advance(k);
            i += k;
            self.out_pos = self.out_pos.wrapping_add(k as u32);
            self.prev = prev;
            if !found || (self.remaining - i as u64) == 0 {
                continue;
            }
            let b = prev;
            let prev = jprev;
            let p = match b {
                0xE8 => &mut self.probs[prev as usize],
                0xE9 => &mut self.probs[256],
                _ => &mut self.probs[257],
            };
            if rc.bit(p, &mut self.rc_in) == 1 {
                let src = if b == 0xE8 {
                    &mut self.call
                } else {
                    &mut self.jump
                };
                let mut v = [0u8; 4];
                src.read_into(&mut v);
                src.check("BCJ2 call/jump stream")?;
                let dest = u32::from_be_bytes(v).wrapping_sub(self.out_pos.wrapping_add(4));
                self.pending = dest.to_le_bytes();
                self.pend_idx = 0;
                self.prev = (dest >> 24) as u8;
            }
            self.rc_in.check("BCJ2 range coder")?;
        }
        self.main.check("BCJ2 main stream")?;
        if i == 0 {
            return Err(corrupt("BCJ2: stream ended before declared size"));
        }
        self.remaining -= i as u64;
        Ok(i)
    }
}
