//! Bounds-checked little-endian readers. Every PE access in this crate goes through these.

use crate::error::{Error, Result};

#[inline]
pub fn slice<'a>(b: &'a [u8], off: usize, len: usize, what: &'static str) -> Result<&'a [u8]> {
    let end = off.checked_add(len).ok_or(Error::Truncated(what))?;
    b.get(off..end).ok_or(Error::Truncated(what))
}

#[inline]
pub fn u16_at(b: &[u8], off: usize, what: &'static str) -> Result<u16> {
    let s = slice(b, off, 2, what)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

#[inline]
pub fn u32_at(b: &[u8], off: usize, what: &'static str) -> Result<u32> {
    let s = slice(b, off, 4, what)?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

#[inline]
pub fn u64_at(b: &[u8], off: usize, what: &'static str) -> Result<u64> {
    let s = slice(b, off, 8, what)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

/// A NUL-terminated byte string starting at `off`, at most `max` bytes long (without the NUL).
pub fn cstr<'a>(b: &'a [u8], off: usize, max: usize, what: &'static str) -> Result<&'a [u8]> {
    let tail = b.get(off..).ok_or(Error::Truncated(what))?;
    let window = &tail[..tail.len().min(max.saturating_add(1))];
    match window.iter().position(|&c| c == 0) {
        Some(n) => Ok(&window[..n]),
        None if window.len() > max => Err(Error::Limit(what)),
        None => Err(Error::Truncated(what)),
    }
}

/// Lower-case ASCII into `buf`; returns the used prefix. Fails if `s` does not fit.
pub fn lower_into<'b>(s: &[u8], buf: &'b mut [u8]) -> Option<&'b [u8]> {
    let out = buf.get_mut(..s.len())?;
    for (o, &c) in out.iter_mut().zip(s) {
        *o = c.to_ascii_lowercase();
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_are_bounds_checked() {
        let b = [1u8, 2, 3, 4, 5];
        assert_eq!(u16_at(&b, 0, "x"), Ok(0x0201));
        assert_eq!(u32_at(&b, 1, "x"), Ok(0x05040302));
        assert!(u32_at(&b, 2, "x").is_err());
        assert!(u64_at(&b, 0, "x").is_err());
        assert!(slice(&b, usize::MAX, 2, "x").is_err());
    }

    #[test]
    fn cstr_limits() {
        let b = b"abc\0def";
        assert_eq!(cstr(b, 0, 16, "s"), Ok(&b"abc"[..]));
        assert_eq!(cstr(b, 4, 16, "s"), Err(Error::Truncated("s")));
        assert_eq!(cstr(b, 0, 2, "s"), Err(Error::Limit("s")));
        assert_eq!(cstr(b, 0, 3, "s"), Ok(&b"abc"[..]));
        assert_eq!(cstr(b, 99, 3, "s"), Err(Error::Truncated("s")));
    }
}
