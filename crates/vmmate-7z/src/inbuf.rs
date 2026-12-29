//! Buffered byte input for the entropy decoders.
//!
//! `byte()` never fails: once the inner reader is exhausted (or errors) it returns zeros and
//! sets `overrun`. Every decoder loop is bounded by its declared output size, so feeding
//! zeros cannot loop forever; callers check [`InBuf::check`] after each decode step and turn
//! an overrun into a "truncated stream" error. This keeps `Result` out of the hot path.

use std::io::{self, Read};

pub(crate) const IN_BUF_SIZE: usize = 1 << 16;

pub(crate) struct InBuf<R> {
    inner: R,
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
    /// Bytes consumed before the current buffer contents.
    base: u64,
    overrun: bool,
    err: Option<io::Error>,
}

impl<R: Read> InBuf<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self::with_capacity(inner, IN_BUF_SIZE)
    }

    pub(crate) fn with_capacity(inner: R, cap: usize) -> Self {
        InBuf {
            inner,
            buf: vec![0u8; cap.max(16)].into_boxed_slice(),
            pos: 0,
            len: 0,
            base: 0,
            overrun: false,
            err: None,
        }
    }

    #[inline(always)]
    pub(crate) fn byte(&mut self) -> u8 {
        if self.pos < self.len {
            let b = self.buf[self.pos];
            self.pos += 1;
            b
        } else {
            self.refill_byte()
        }
    }

    #[cold]
    #[inline(never)]
    fn refill_byte(&mut self) -> u8 {
        if self.overrun {
            return 0;
        }
        self.base += self.len as u64;
        self.pos = 0;
        self.len = 0;
        loop {
            match self.inner.read(&mut self.buf) {
                Ok(0) => {
                    self.overrun = true;
                    return 0;
                }
                Ok(n) => {
                    self.len = n.min(self.buf.len());
                    self.pos = 1;
                    return self.buf[0];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.err = Some(e);
                    self.overrun = true;
                    return 0;
                }
            }
        }
    }

    /// Buffered bytes (refilling if empty); empty only at EOF/error.
    pub(crate) fn available(&mut self) -> &[u8] {
        if self.pos >= self.len && !self.overrun {
            let b = self.refill_byte();
            if self.overrun {
                return &[];
            }
            // refill_byte consumed one byte; un-consume it.
            debug_assert_eq!(self.buf[0], b);
            self.pos = 0;
        }
        &self.buf[self.pos..self.len]
    }

    /// Consume `n` bytes previously returned by [`InBuf::available`].
    pub(crate) fn advance(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.len);
    }

    /// Total bytes handed out by `byte()`/`read_into()` (excluding overrun zeros).
    pub(crate) fn consumed(&self) -> u64 {
        self.base + self.pos as u64
    }

    /// Copy exactly `out.len()` bytes; on EOF fills zeros and marks overrun.
    pub(crate) fn read_into(&mut self, out: &mut [u8]) {
        let mut done = 0;
        while done < out.len() {
            if self.pos < self.len {
                let n = (self.len - self.pos).min(out.len() - done);
                out[done..done + n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
                self.pos += n;
                done += n;
            } else {
                out[done] = self.refill_byte();
                done += 1;
                if self.overrun {
                    out[done..].fill(0);
                    return;
                }
            }
        }
    }

    pub(crate) fn is_overrun(&self) -> bool {
        self.overrun
    }

    /// Error if the input ran out (or failed) while decoding.
    pub(crate) fn check(&mut self, what: &str) -> io::Result<()> {
        if let Some(e) = self.err.take() {
            return Err(e);
        }
        if self.overrun {
            return Err(crate::corrupt(format!("{what}: packed stream truncated")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_then_zero_overrun() {
        let data = [1u8, 2, 3];
        let mut b = InBuf::with_capacity(&data[..], 2);
        assert_eq!((b.byte(), b.byte(), b.byte()), (1, 2, 3));
        assert!(b.check("t").is_ok());
        assert_eq!(b.consumed(), 3);
        assert_eq!(b.byte(), 0);
        assert!(b.is_overrun());
        assert!(b.check("t").is_err());
    }

    #[test]
    fn read_into_spans_refills() {
        let data: Vec<u8> = (0..100u8).collect();
        let mut b = InBuf::with_capacity(&data[..], 16);
        let mut out = [0u8; 40];
        b.read_into(&mut out);
        assert_eq!(&out[..], &data[..40]);
        assert_eq!(b.consumed(), 40);
        let mut rest = [0u8; 70];
        b.read_into(&mut rest);
        assert_eq!(&rest[..60], &data[40..]);
        assert!(b.check("t").is_err());
    }
}
