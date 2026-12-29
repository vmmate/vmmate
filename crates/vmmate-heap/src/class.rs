// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Size classes and slab geometry, all computed at compile time.
//!
//! Classes: 16..=256 in steps of 16 (16 classes), then 8 per power of two up to [`SMALL_MAX`]
//! (48 classes), so the internal waste of a small block is at most 12.5 %. Every class size is a
//! multiple of 16, so every block is 16-byte aligned (`MEMORY_ALLOCATION_ALIGNMENT` is 16 on 64-bit
//! Windows, 8 on 32-bit).
//!
//! A slab is a run of 4 KiB units placed at an address aligned to its own size, so a block's slab is
//! `ptr & !(slab_bytes - 1)`. Its header (`Slab`, two 128-byte lines), the free bitmap and one `u16`
//! of metadata per slot come first; the blocks start at [`first_off`], a multiple of 128.

/// Largest internal block size served by a size class.
pub const SMALL_MAX: usize = 16384;
/// Number of size classes.
pub const NCLASS: usize = 64;
/// Bytes of the `Slab` struct that precedes the bitmap.
pub const SLAB_HDR: usize = 256;
/// Allocation unit of a segment.
pub const UNIT: usize = 4096;
pub const UNIT_SHIFT: u32 = 12;

/// The class of an internal size (`size` 0 is served as 1).
#[inline]
pub const fn class_of(size: usize) -> usize {
    let s = if size == 0 { 1 } else { size };
    if s <= 256 {
        return s.div_ceil(16) - 1;
    }
    let e = (usize::BITS - 1 - (s - 1).leading_zeros()) as usize;
    16 + (e - 8) * 8 + (((s - 1) >> (e - 3)) & 7)
}

/// Block size of class `c`.
#[inline]
pub const fn class_size(c: usize) -> usize {
    if c < 16 {
        return 16 * (c + 1);
    }
    let g = (c - 16) / 8;
    let sub = (c - 16) % 8;
    let base = 256usize << g;
    base + (sub + 1) * (base / 8)
}

/// Units per slab of class `c`.
pub const fn slab_units(c: usize) -> usize {
    let s = class_size(c);
    if s <= 1024 {
        16
    } else if s <= 8192 {
        32
    } else {
        64
    }
}

pub(crate) const fn geometry(c: usize) -> (usize, usize) {
    let bytes = slab_units(c) * UNIT;
    let size = class_size(c);
    let mut n = bytes / size;
    loop {
        let words = n.div_ceil(64);
        let off = (SLAB_HDR + words * 8 + n * 2).div_ceil(128) * 128;
        if off + n * size <= bytes {
            return (n, off);
        }
        n -= 1;
    }
}

/// The reciprocal [`slot_div`] multiplies by for class `c`.
pub(crate) const fn recip_of(c: usize) -> u64 {
    (1u64 << 32).div_ceil(class_size(c) as u64)
}

const fn recip() -> [u64; NCLASS] {
    let mut t = [0u64; NCLASS];
    let mut c = 0;
    while c < NCLASS {
        t[c] = recip_of(c);
        c += 1;
    }
    t
}

const fn table(which: usize) -> [usize; NCLASS] {
    let mut t = [0usize; NCLASS];
    let mut c = 0;
    while c < NCLASS {
        let (n, off) = geometry(c);
        t[c] = match which {
            0 => n,
            1 => off,
            3 => SLAB_HDR + n.div_ceil(64) * 8,
            _ => slab_units(c) * UNIT,
        };
        c += 1;
    }
    t
}

static NSLOTS: [usize; NCLASS] = table(0);
static FIRST_OFF: [usize; NCLASS] = table(1);
static RECIP: [u64; NCLASS] = recip();
static SLAB_BYTES: [usize; NCLASS] = table(2);
static META_OFF: [usize; NCLASS] = table(3);

/// Offset of slot 0's metadata from the slab start (after the header and the free bitmap).
#[inline]
pub fn meta_off(c: usize) -> usize {
    META_OFF[c]
}

/// Slots per slab of class `c`.
#[inline]
pub fn nslots(c: usize) -> usize {
    NSLOTS[c]
}

/// Offset of the first block from the slab start.
#[inline]
pub fn first_off(c: usize) -> usize {
    FIRST_OFF[c]
}

/// Slab size in bytes (a power of two times 4 KiB, and the slab's alignment).
#[inline]
pub fn slab_bytes(c: usize) -> usize {
    SLAB_BYTES[c]
}

/// `off / class_size(c)` for `off < slab_bytes(c)` by multiply and shift (exact there: the
/// reciprocal's error times the offset stays below 2^32).
#[inline]
pub fn slot_div(c: usize, off: usize) -> usize {
    ((off as u64 * RECIP[c]) >> 32) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_round_trip_and_bound_waste() {
        for s in 0..=SMALL_MAX {
            let c = class_of(s);
            assert!(c < NCLASS, "size {s}");
            assert!(class_size(c) >= s.max(1), "size {s} class {c}");
            if c > 0 {
                assert!(class_size(c - 1) < s, "size {s} fits class {}", c - 1);
            }
            if s > 256 {
                assert!((class_size(c) - s) * 8 <= s, "waste at {s}");
            }
        }
        assert_eq!(class_of(SMALL_MAX), NCLASS - 1);
        assert_eq!(class_size(NCLASS - 1), SMALL_MAX);
        for c in 0..NCLASS {
            assert_eq!(class_size(c) % 16, 0);
            assert_eq!(class_of(class_size(c)), c);
        }
    }

    #[test]
    fn slab_geometry_fits_and_divides_exactly() {
        for c in 0..NCLASS {
            let (n, off, size, bytes) = (nslots(c), first_off(c), class_size(c), slab_bytes(c));
            assert!(n >= 8, "class {c}: {n} slots");
            assert_eq!(off % 128, 0);
            assert!(off >= SLAB_HDR + n.div_ceil(64) * 8 + 2 * n);
            assert!(off + n * size <= bytes);
            assert!(bytes.is_power_of_two() && bytes % (16 * 1024) == 0);
            for slot in 0..n {
                for d in [0, 1, size - 1] {
                    assert_eq!(
                        slot_div(c, slot * size + d),
                        slot,
                        "class {c} slot {slot} +{d}"
                    );
                }
            }
        }
    }
}
