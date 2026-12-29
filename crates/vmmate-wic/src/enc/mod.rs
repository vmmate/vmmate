// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The encoders: one frame (TIFF: several) of WIC pixels in, a complete file out, with the
//! header fields and native pixel formats Wine's windowscodecs writes (libpng.c, libjpeg.c,
//! libtiff.c, bmpencode.c). Portable Rust, host-tested; the COM layer feeds them at Commit.

use crate::fmt::{Fmt, MAX_FRAME_BYTES, row_bytes};

pub mod bmp;
pub mod deflate;
pub mod jpeg;
pub mod png;
pub mod tiff;

pub use crate::codec::Error;

/// One frame to encode: rows top-down, `stride` bytes apart, each at least
/// `row_bytes(width, fmt.bpp())` long.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    pub width: u32,
    pub height: u32,
    pub fmt: Fmt,
    pub stride: usize,
    pub pixels: &'a [u8],
    /// WICColor (0xAARRGGBB), for indexed formats
    pub palette: Option<&'a [u32]>,
    pub dpi: (f64, f64),
}

impl Image<'_> {
    /// Checks the format against an encoder's list and the buffer against the dimensions;
    /// returns the packed row size in bytes.
    pub(crate) fn check(&self, formats: &[Fmt]) -> Result<usize, Error> {
        if !formats.contains(&self.fmt) {
            return Err(Error::Unsupported);
        }
        if self.width == 0 || self.height == 0 {
            return Err(Error::Corrupt);
        }
        let rb = row_bytes(self.width, self.fmt.bpp()).ok_or(Error::TooBig)?;
        let size = (rb as u64)
            .checked_mul(u64::from(self.height))
            .ok_or(Error::TooBig)?;
        if size > MAX_FRAME_BYTES as u64 {
            return Err(Error::TooBig);
        }
        if self.stride < rb {
            return Err(Error::Corrupt);
        }
        let need = (self.stride as u64)
            .checked_mul(u64::from(self.height - 1))
            .and_then(|n| n.checked_add(rb as u64))
            .ok_or(Error::Corrupt)?;
        if need > self.pixels.len() as u64 {
            return Err(Error::Corrupt);
        }
        Ok(rb)
    }

    /// Row `y` (`rb` bytes), once `check` has passed.
    pub(crate) fn row(&self, y: u32, rb: usize) -> &[u8] {
        let at = self.stride * y as usize;
        self.pixels.get(at..at + rb).unwrap_or(&[])
    }
}

/// An empty buffer with room for `n` bytes, or `TooBig`.
pub(crate) fn buf(n: usize) -> Result<Vec<u8>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
    Ok(v)
}

/// Room for `n` more bytes in `v`, or `TooBig`.
pub(crate) fn room(v: &mut Vec<u8>, n: usize) -> Result<(), Error> {
    if v.len().saturating_add(n) > MAX_FRAME_BYTES.saturating_mul(2) {
        return Err(Error::TooBig);
    }
    v.try_reserve(n).map_err(|_| Error::TooBig)
}

/// Dots per inch to pixels per metre as Wine rounds them (`(dpi + 0.0127) / 0.0254`
/// truncated; negative, NaN and out-of-range values clamp).
pub(crate) fn per_metre(dpi: f64) -> u32 {
    let v = (dpi + 0.0127) / 0.0254;
    if v.is_nan() || v <= 0.0 {
        0
    } else if v >= f64::from(u32::MAX) {
        u32::MAX
    } else {
        v as u32
    }
}

/// Encoders never start more threads than this.
const MAX_THREADS: usize = 8;

/// Threads an encoder may spread independent work over (TIFF strips): the host's fastest cores
/// (P-cores), at most `MAX_THREADS`; 1 means none. Computed once per process.
pub(crate) fn threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        let avail = std::thread::available_parallelism().map_or(1, |n| n.get());
        thread_cap(fast_cores(), avail)
    })
}

/// The cap from the fastest cores' count (None: unknown or a single class) and the logical
/// processors available.
fn thread_cap(fast: Option<usize>, avail: usize) -> usize {
    fast.unwrap_or(avail).clamp(1, MAX_THREADS)
}

/// Cores of the highest EfficiencyClass in a GetLogicalProcessorInformationEx(RelationProcessorCore)
/// buffer; None when it lists no core or a single class (then every core is equally fast).
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only Windows answers the query; host-tested")
)]
fn fastest_class(info: &[u8]) -> Option<usize> {
    let mut per_class = [0usize; 256];
    let mut at = 0usize;
    while let Some(head) = info.get(at..at + 10) {
        let rel = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
        let size = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        if size < 10 || info.len() - at < size {
            break;
        }
        if rel == 0 {
            per_class[usize::from(head[9])] += 1;
        }
        at += size;
    }
    let classes = per_class.iter().filter(|&&n| n > 0).count();
    let top = per_class.iter().rev().find(|&&n| n > 0)?;
    (classes > 1).then_some(*top)
}

#[cfg(windows)]
fn fast_cores() -> Option<usize> {
    windows_core::link!("kernel32.dll" "system" fn GetLogicalProcessorInformationEx(relationship: i32, buffer: *mut u8, length: *mut u32) -> i32);
    let mut len = 0u32;
    // SAFETY: a size query (NULL buffer), then a buffer of the size it reported
    unsafe {
        GetLogicalProcessorInformationEx(0, core::ptr::null_mut(), &mut len);
        if len == 0 || len > 1 << 20 {
            return None;
        }
        let mut v: Vec<u8> = Vec::new();
        v.try_reserve_exact(len as usize).ok()?;
        v.resize(len as usize, 0);
        if GetLogicalProcessorInformationEx(0, v.as_mut_ptr(), &mut len) == 0 {
            return None;
        }
        v.truncate(len as usize);
        fastest_class(&v)
    }
}

#[cfg(not(windows))]
fn fast_cores() -> Option<usize> {
    None
}

#[cfg(test)]
mod tests {
    use super::{fastest_class, thread_cap};

    fn core(class: u8) -> Vec<u8> {
        let mut e = vec![0u8; 48];
        e[4] = 48;
        e[9] = class;
        e
    }

    #[test]
    fn cap_takes_the_fast_cores_or_what_is_available_within_one_to_eight() {
        assert_eq!(thread_cap(Some(4), 8), 4);
        assert_eq!(thread_cap(Some(12), 16), 8);
        assert_eq!(thread_cap(None, 6), 6);
        assert_eq!(thread_cap(None, 32), 8);
        assert_eq!(thread_cap(None, 0), 1);
        assert_eq!(thread_cap(Some(0), 4), 1);
    }

    #[test]
    fn fastest_class_counts_the_top_class_of_a_mixed_list() {
        let m1: Vec<u8> = [0, 0, 0, 0, 1, 1, 1, 1]
            .iter()
            .flat_map(|&c| core(c))
            .collect();
        assert_eq!(fastest_class(&m1), Some(4));
        let pro: Vec<u8> = [1, 1, 0, 0, 1, 1, 1, 1, 1, 1]
            .iter()
            .flat_map(|&c| core(c))
            .collect();
        assert_eq!(fastest_class(&pro), Some(8));
        let flat: Vec<u8> = [0; 6].iter().flat_map(|&c| core(c)).collect();
        assert_eq!(fastest_class(&flat), None);
        assert_eq!(fastest_class(&[]), None);
        let mut other = core(1);
        other[0] = 2;
        let mixed: Vec<u8> = [other, core(0), core(0)].concat();
        assert_eq!(fastest_class(&mixed), None);
        assert_eq!(fastest_class(&m1[..100]), None);
        assert_eq!(fastest_class(&m1[..48 * 5 + 20]), Some(1));
        let mut zero = core(1);
        zero[4] = 0;
        assert_eq!(fastest_class(&[zero, core(0)].concat()), None);
    }
}
