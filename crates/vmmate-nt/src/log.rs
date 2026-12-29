// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! One-line diagnostics on stderr without allocation (`vmmate-nt: ...`).

use core::fmt::{self, Write};

pub struct Buf<const N: usize> {
    pub buf: [u8; N],
    pub len: usize,
}

impl<const N: usize> Buf<N> {
    pub const fn new() -> Self {
        Buf {
            buf: [0; N],
            len: 0,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Default for Buf<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Write for Buf<N> {
    /// Truncates silently when full.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let n = s.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// Writes `vmmate-nt: <args>\n` to fd 2 in one `write`.
pub fn line(args: fmt::Arguments) {
    line_to(2, args);
}

/// Writes `vmmate-nt: <args>\n` to `fd` in one `write`.
pub fn line_to(fd: i32, args: fmt::Arguments) {
    let mut b = Buf::<1100>::new();
    let _ = b.write_str("vmmate-nt: ");
    let _ = b.write_fmt(args);
    if b.len == b.buf.len() {
        b.len -= 1;
    }
    b.buf[b.len] = b'\n';
    b.len += 1;
    // SAFETY: writing an owned buffer to stderr.
    unsafe {
        libc::write(fd, b.buf.as_ptr().cast(), b.len);
    }
}

/// Bytes as text for messages (non-UTF-8 bytes shown as `?`).
pub struct Bytes<'a>(pub &'a [u8]);

impl fmt::Display for Bytes<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &c in self.0 {
            f.write_char(if c.is_ascii_graphic() || c == b' ' {
                c as char
            } else {
                '?'
            })?;
        }
        Ok(())
    }
}

/// UTF-16LE bytes as text for messages (non-ASCII shown as `?`).
pub struct Utf16<'a>(pub &'a [u8]);

impl fmt::Display for Utf16<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for c in self.0.chunks(2) {
            let u = u16::from_le_bytes([c[0], *c.get(1).unwrap_or(&0)]);
            f.write_char(if (0x20..0x7f).contains(&u) {
                u as u8 as char
            } else {
                '?'
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buf_truncates() {
        let mut b = Buf::<8>::new();
        b.write_str("0123456789").unwrap();
        assert_eq!(b.as_bytes(), b"01234567");
        assert_eq!(format!("{}", Bytes(b"a\x01b")), "a?b");
    }
}
