// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! `memcpy`/`memmove`/`memset`/`memcmp`/`memchr` for the native faces. Small sizes with
//! overlapping head/tail accesses (no loop); from 65 bytes on a 64-byte NEON loop (`ldp`/`stp`
//! of q registers) in inline assembly. Assembly also keeps LLVM from turning a copy loop back
//! into a `memcpy` call: in the DLL `memcpy` is this function (it would call itself).
//!
//! Wine's aarch64/ARM64EC msvcrt copies 8 bytes per step in C (`dlls/msvcrt/string.c`); the host
//! (macOS libSystem) copies with NEON. These loops are the latter's shape.

#[inline(always)]
unsafe fn ld<T: Copy>(p: *const u8) -> T {
    // SAFETY: the caller's range holds size_of::<T>() bytes at p.
    unsafe { core::ptr::read_unaligned(p.cast::<T>()) }
}

#[inline(always)]
unsafe fn st<T: Copy>(p: *mut u8, v: T) {
    // SAFETY: as ld.
    unsafe { core::ptr::write_unaligned(p.cast::<T>(), v) }
}

/// `memmove` (and the Windows CRTs' `memcpy`, which tolerates overlap the same way).
///
/// # Safety
/// `[s, s+n)` readable, `[d, d+n)` writable.
#[inline]
pub unsafe fn copy(d: *mut u8, s: *const u8, n: usize) {
    // SAFETY: every access below is inside [s, s+n) / [d, d+n); all loads of a size class
    // happen before its stores, so overlap is handled for n <= 64.
    unsafe {
        match n {
            0 => {}
            1..=3 => {
                let (a, b, c) = (*s, *s.add(n / 2), *s.add(n - 1));
                *d = a;
                *d.add(n / 2) = b;
                *d.add(n - 1) = c;
            }
            4..=7 => {
                let (a, b) = (ld::<u32>(s), ld::<u32>(s.add(n - 4)));
                st(d, a);
                st(d.add(n - 4), b);
            }
            8..=16 => {
                let (a, b) = (ld::<u64>(s), ld::<u64>(s.add(n - 8)));
                st(d, a);
                st(d.add(n - 8), b);
            }
            17..=32 => {
                let (a, b) = (ld::<u128>(s), ld::<u128>(s.add(n - 16)));
                st(d, a);
                st(d.add(n - 16), b);
            }
            33..=64 => {
                let (a, b) = (ld::<u128>(s), ld::<u128>(s.add(16)));
                let (c, e) = (ld::<u128>(s.add(n - 32)), ld::<u128>(s.add(n - 16)));
                st(d, a);
                st(d.add(16), b);
                st(d.add(n - 32), c);
                st(d.add(n - 16), e);
            }
            _ => big_copy(d, s, n),
        }
    }
}

/// n > 64. Forward unless `d` lies inside `(s, s+n)`; the 64 bytes the loop does not cover are
/// loaded before the loop (the tail going forward, the head going backward) and stored after it,
/// so each source byte is read before any store can reach it.
#[inline(never)]
unsafe fn big_copy(d: *mut u8, s: *const u8, n: usize) {
    let blocks = (n - 1) / 64;
    // SAFETY: the ranges as copy's; the loop moves blocks*64 < n bytes.
    unsafe {
        if (d as usize).wrapping_sub(s as usize) >= n {
            let t: [u128; 4] = ld(s.add(n - 64));
            neon_fwd(d, s, blocks);
            st(d.add(n - 64), t);
        } else {
            let h: [u128; 4] = ld(s);
            neon_bwd(d.add(n), s.add(n), blocks);
            st(d, h);
        }
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
unsafe fn neon_fwd(d: *mut u8, s: *const u8, blocks: usize) {
    // SAFETY: blocks*64 bytes at s readable and at d writable; loads of a block precede its
    // stores. Registers allowed on ARM64EC (x0-x12, v0-v15).
    unsafe {
        core::arch::asm!(
            "2:",
            "ldp q0, q1, [{s}]",
            "ldp q2, q3, [{s}, #32]",
            "add {s}, {s}, #64",
            "subs {n}, {n}, #1",
            "stp q0, q1, [{d}]",
            "stp q2, q3, [{d}, #32]",
            "add {d}, {d}, #64",
            "b.ne 2b",
            d = inout(reg) d => _,
            s = inout(reg) s => _,
            n = inout(reg) blocks => _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            options(nostack),
        );
    }
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
unsafe fn neon_bwd(d_end: *mut u8, s_end: *const u8, blocks: usize) {
    // SAFETY: blocks*64 bytes below s_end readable and below d_end writable.
    unsafe {
        core::arch::asm!(
            "2:",
            "ldp q0, q1, [{s}, #-32]",
            "ldp q2, q3, [{s}, #-64]",
            "sub {s}, {s}, #64",
            "subs {n}, {n}, #1",
            "stp q0, q1, [{d}, #-32]",
            "stp q2, q3, [{d}, #-64]",
            "sub {d}, {d}, #64",
            "b.ne 2b",
            d = inout(reg) d_end => _,
            s = inout(reg) s_end => _,
            n = inout(reg) blocks => _,
            out("v0") _, out("v1") _, out("v2") _, out("v3") _,
            options(nostack),
        );
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
unsafe fn neon_fwd(d: *mut u8, s: *const u8, blocks: usize) {
    for k in 0..blocks {
        // SAFETY: as the aarch64 version.
        unsafe {
            let v: [u128; 4] = ld(s.add(64 * k));
            st(d.add(64 * k), core::hint::black_box(v));
        }
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
unsafe fn neon_bwd(d_end: *mut u8, s_end: *const u8, blocks: usize) {
    for k in 1..=blocks {
        // SAFETY: as the aarch64 version.
        unsafe {
            let v: [u128; 4] = ld(s_end.sub(64 * k));
            st(d_end.sub(64 * k), core::hint::black_box(v));
        }
    }
}

/// `memset`. Up to 256 bytes inline in the caller (the export: no call, no frame), longer
/// fills in [`fill_large`].
///
/// # Safety
/// `[d, d+n)` writable.
#[inline(always)]
pub unsafe fn fill(d: *mut u8, c: u8, n: usize) {
    let v8 = u64::from(c) * 0x0101_0101_0101_0101;
    // SAFETY: every store is inside [d, d+n).
    unsafe {
        match n {
            0 => {}
            1..=3 => {
                *d = c;
                *d.add(n / 2) = c;
                *d.add(n - 1) = c;
            }
            4..=7 => {
                st(d, v8 as u32);
                st(d.add(n - 4), v8 as u32);
            }
            8..=16 => {
                st(d, v8);
                st(d.add(n - 8), v8);
            }
            // 17..=256: straight-line stores from both ends, no loop and no call (WX-2f:
            // fill_large's loop behind a call cost 1.7x Wine's time at 256 bytes)
            17..=256 => fill_mid(d, v8, n),
            _ => fill_large(d, c, n),
        }
    }
}

/// 17..=256 bytes of `v8`'s byte: q-register stores (`stp q` pairs, 32 bytes each) from both
/// ends, overlapping in the middle.
///
/// Unaligned stores, so Normal memory only, as every memset/memcpy path here (the 1..=16 byte
/// stores, the copies, and [`ZVA_MIN`]'s `dc zva`): an unaligned access to Device memory faults.
/// A Wine process on macOS has no Device-type user mappings (see [`ZVA_MIN`]), and the
/// platforms' own memset makes the same unaligned head/tail stores. An aligned middle (a 32-byte
/// aligned `stp q` loop between an unaligned head and tail) was measured in WX-2e: memset_256
/// 0.68x Wine against 0.97x for these straight-line stores, so not kept.
///
/// # Safety
/// `[d, d+n)` writable, 17 <= n <= 256.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(always)]
unsafe fn fill_mid(d: *mut u8, v8: u64, n: usize) {
    // SAFETY: each store is inside [d, d+n): the head ones end at d+16/32/64/128 <= d+n and the
    // tail ones start at e-16/32/64/128 >= d, by the size branch taken.
    unsafe {
        core::arch::asm!(
            "dup v0.2d, {v}",
            "add {e}, {d}, {n}",
            "cmp {n}, #32",
            "b.hi 2f",
            "str q0, [{d}]",
            "stur q0, [{e}, #-16]",
            "b 9f",
            "2:",
            "stp q0, q0, [{d}]",
            "stp q0, q0, [{e}, #-32]",
            "cmp {n}, #64",
            "b.ls 9f",
            "stp q0, q0, [{d}, #32]",
            "stp q0, q0, [{e}, #-64]",
            "cmp {n}, #128",
            "b.ls 9f",
            "stp q0, q0, [{d}, #64]",
            "stp q0, q0, [{d}, #96]",
            "stp q0, q0, [{e}, #-128]",
            "stp q0, q0, [{e}, #-96]",
            "9:",
            d = in(reg) d,
            n = in(reg) n,
            v = in(reg) v8,
            e = out(reg) _,
            out("v0") _,
            options(nostack),
        );
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
#[inline(always)]
unsafe fn fill_mid(d: *mut u8, v8: u64, n: usize) {
    let v16 = u128::from(v8) | u128::from(v8) << 64;
    // SAFETY: as the aarch64 version.
    unsafe {
        if n <= 32 {
            st(d, v16);
            st(d.add(n - 16), v16);
            return;
        }
        st(d, [v16; 2]);
        st(d.add(n - 32), [v16; 2]);
        if n > 64 {
            st(d.add(32), [v16; 2]);
            st(d.add(n - 64), [v16; 2]);
        }
        if n > 128 {
            st(d.add(64), [v16; 4]);
            st(d.add(n - 128), [v16; 4]);
        }
    }
}

/// `memset` of more than 256 bytes.
///
/// # Safety
/// `[d, d+n)` writable, n > 256.
#[inline(never)]
unsafe fn fill_large(d: *mut u8, c: u8, n: usize) {
    let v8 = u64::from(c) * 0x0101_0101_0101_0101;
    let v16 = u128::from(v8) | u128::from(v8) << 64;
    // SAFETY: every store is inside [d, d+n).
    unsafe {
        if c == 0
            && n >= ZVA_MIN
            && let Some(bs) = zva_block()
        {
            // unaligned head/tail through the store path, the aligned middle by `dc zva` (1.7x
            // the stores at 64 KiB on M2; slower at 4 KiB)
            let start = (d as usize).next_multiple_of(bs);
            let end = (d as usize + n) & !(bs - 1);
            fill(d, 0, start - d as usize);
            zva_fill(start as *mut u8, bs, (end - start) / bs);
            fill(end as *mut u8, 0, d as usize + n - end);
            return;
        }
        // Wine's shape: an unaligned 32-byte head and 64-byte tail, the loop on 32-byte aligned
        // stores between them, 128 bytes per iteration
        st(d, [v16; 2]);
        st(d.add(n - 64), [v16; 4]);
        let a = (32 - (d as usize & 31)) & 31;
        // aligned 32-byte chunks from d+a that end at or before d+n-32 (the tail covers the rest)
        let chunks = (n - 32).saturating_sub(a) / 32;
        if chunks > 0 {
            neon_fill(d.add(a), v8, chunks);
        }
    }
}

/// Smallest zero fill done with `dc zva`.
///
/// `dc zva` faults on Device memory (review WX-2d). Kept: a Wine process on macOS has no
/// Device-type user mappings (VirtualAlloc/MapViewOfFile, Metal and IOSurface buffers are all
/// Normal memory, write-combined ones Normal non-cacheable, where `dc zva` is architecturally
/// fine), and the platforms' own memset/bzero use it on any pointer for large zero fills
/// (macOS libplatform `_platform_bzero`, the Windows ARM64 CRT's memset), so an app that memsets
/// Device memory faults there as well.
const ZVA_MIN: usize = 32768;

/// The `dc zva` block size, or None when the instruction is prohibited (DCZID_EL0.DZP) or the
/// block is outside 16..=256 bytes.
#[inline]
fn zva_block() -> Option<usize> {
    #[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
    {
        let z: u64;
        // SAFETY: DCZID_EL0 is readable at EL0 by the architecture.
        unsafe { core::arch::asm!("mrs {}, dczid_el0", out(reg) z, options(nomem, nostack)) };
        let bs = 4usize << (z & 15);
        (z & 16 == 0 && (16..=256).contains(&bs)).then_some(bs)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
    None
}

#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(never)]
unsafe fn zva_fill(d: *mut u8, bs: usize, blocks: usize) {
    if blocks == 0 {
        return;
    }
    // SAFETY: blocks*bs bytes at d (bs-aligned) writable.
    unsafe {
        core::arch::asm!(
            "2:",
            "dc zva, {d}",
            "add {d}, {d}, {bs}",
            "subs {n}, {n}, #1",
            "b.ne 2b",
            d = inout(reg) d => _,
            n = inout(reg) blocks => _,
            bs = in(reg) bs,
            options(nostack),
        );
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
unsafe fn zva_fill(_d: *mut u8, _bs: usize, _blocks: usize) {
    unreachable!()
}

/// `chunks` 32-byte stores from `d` (32-byte aligned), 128 bytes per iteration.
#[cfg(any(target_arch = "aarch64", target_arch = "arm64ec"))]
#[inline(never)]
unsafe fn neon_fill(d: *mut u8, v8: u64, chunks: usize) {
    // SAFETY: chunks*32 bytes at d writable.
    unsafe {
        core::arch::asm!(
            "dup v0.2d, {v}",
            "lsr {q}, {n}, #2",
            "cbz {q}, 3f",
            "2:",
            "stp q0, q0, [{d}]",
            "stp q0, q0, [{d}, #32]",
            "stp q0, q0, [{d}, #64]",
            "stp q0, q0, [{d}, #96]",
            "add {d}, {d}, #128",
            "subs {q}, {q}, #1",
            "b.ne 2b",
            "3:",
            "ands {n}, {n}, #3",
            "b.eq 5f",
            "4:",
            "stp q0, q0, [{d}], #32",
            "subs {n}, {n}, #1",
            "b.ne 4b",
            "5:",
            d = inout(reg) d => _,
            n = inout(reg) chunks => _,
            q = out(reg) _,
            v = in(reg) v8,
            out("v0") _,
            options(nostack),
        );
    }
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm64ec")))]
unsafe fn neon_fill(d: *mut u8, v8: u64, chunks: usize) {
    let v16 = u128::from(v8) | u128::from(v8) << 64;
    for k in 0..chunks {
        // SAFETY: as the aarch64 version.
        unsafe { st(d.add(32 * k), core::hint::black_box([v16; 2])) };
    }
}

/// `memcmp`: -1, 0 or 1 (the Windows CRTs' answer on every face).
///
/// # Safety
/// `[a, a+n)` and `[b, b+n)` readable.
pub unsafe fn compare(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    // SAFETY: reads inside both ranges.
    unsafe {
        while n - i >= 16 {
            let (x, y) = (ld::<u128>(a.add(i)), ld::<u128>(b.add(i)));
            if x != y {
                // the first differing byte decides: compare as big-endian numbers
                return if x.swap_bytes() < y.swap_bytes() {
                    -1
                } else {
                    1
                };
            }
            i += 16;
        }
        if n - i >= 8 {
            let (x, y) = (ld::<u64>(a.add(i)), ld::<u64>(b.add(i)));
            if x != y {
                return if x.swap_bytes() < y.swap_bytes() {
                    -1
                } else {
                    1
                };
            }
            i += 8;
        }
        while i < n {
            let (x, y) = (*a.add(i), *b.add(i));
            if x != y {
                return if x < y { -1 } else { 1 };
            }
            i += 1;
        }
    }
    0
}

/// `memchr`: the first `c as u8` in `[p, p+n)`.
///
/// # Safety
/// `[p, p+n)` readable.
pub unsafe fn find(p: *const u8, c: u8, n: usize) -> *const u8 {
    let pat = u64::from(c) * crate::str::ONES;
    let mut i = 0;
    // SAFETY: reads inside the range.
    unsafe {
        while n - i >= 8 {
            let z = crate::str::zbits(ld::<u64>(p.add(i)) ^ pat);
            if z != 0 {
                return p.add(i + z.trailing_zeros() as usize / 8);
            }
            i += 8;
        }
        while i < n {
            if *p.add(i) == c {
                return p.add(i);
            }
            i += 1;
        }
    }
    core::ptr::null()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(n: usize, k: u8) -> Vec<u8> {
        (0..n)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(k))
            .collect()
    }

    #[test]
    fn copy_every_size_and_overlap() {
        for n in 0..300usize {
            let src = pattern(n, 7);
            let mut dst = vec![0xaau8; n + 32];
            // SAFETY: test buffers of the sizes used.
            unsafe { copy(dst.as_mut_ptr().add(16), src.as_ptr(), n) };
            assert_eq!(&dst[16..16 + n], &src[..], "n={n}");
            assert!(dst[..16].iter().chain(&dst[16 + n..]).all(|&b| b == 0xaa));
            // overlap both ways at several distances
            for shift in [1usize, 3, 8, 15, 16, 17, 31, 63, 64, 65, 100] {
                let mut buf = pattern(n + shift, 3);
                let want_fwd: Vec<u8> = buf[shift..shift + n].to_vec();
                // SAFETY: inside buf.
                unsafe { copy(buf.as_mut_ptr(), buf.as_ptr().add(shift), n) };
                assert_eq!(&buf[..n], &want_fwd[..], "fwd n={n} shift={shift}");
                let mut buf = pattern(n + shift, 5);
                let want_bwd: Vec<u8> = buf[..n].to_vec();
                // SAFETY: inside buf.
                unsafe { copy(buf.as_mut_ptr().add(shift), buf.as_ptr(), n) };
                assert_eq!(
                    &buf[shift..shift + n],
                    &want_bwd[..],
                    "bwd n={n} shift={shift}"
                );
            }
        }
    }

    #[test]
    fn fill_mid_every_alignment() {
        // fill_mid's overlapping stores: every start residue mod 64 against every 17..=256 size
        let mut buf = vec![0u8; 256 + 192];
        let base = buf.as_ptr().align_offset(64);
        for off in 0..64 {
            for n in 17..=256usize {
                buf.fill(0x55);
                let at = base + off;
                // SAFETY: inside buf.
                unsafe { fill(buf.as_mut_ptr().add(at), 0xa7, n) };
                assert!(
                    buf[at..at + n].iter().all(|&b| b == 0xa7),
                    "n={n} off={off}"
                );
                assert!(
                    buf[..at].iter().chain(&buf[at + n..]).all(|&b| b == 0x55),
                    "n={n} off={off}"
                );
            }
        }
    }

    #[test]
    fn fill_compare_find() {
        for n in (0..300usize).chain([4095, 4096, 5000, 32767, 32768, 32769, 40000, 70001]) {
            for (off, c) in [(16, 0xc3u8), (1, 0), (16, 0), (63, 0), (31, 7)] {
                let mut dst = vec![0x55u8; n + 128];
                // SAFETY: inside dst.
                unsafe { fill(dst.as_mut_ptr().add(off), c, n) };
                assert!(dst[off..off + n].iter().all(|&b| b == c), "n={n} off={off}");
                assert!(dst[..off].iter().chain(&dst[off + n..]).all(|&b| b == 0x55));
            }
            if n >= 300 {
                continue;
            }
            let a = pattern(n, 1);
            for k in 0..n.min(40) {
                let mut b = a.clone();
                b[n - 1 - k] ^= 0x80;
                // SAFETY: equal-length buffers.
                let r = unsafe { compare(a.as_ptr(), b.as_ptr(), n) };
                assert_eq!(r, a.cmp(&b) as i32, "n={n} k={k}");
                // SAFETY: inside a.
                let f = unsafe { find(a.as_ptr(), a[k], n) };
                let want = a.iter().position(|&x| x == a[k]).unwrap();
                assert_eq!(f, a[want..].as_ptr(), "find n={n} k={k}");
            }
            // SAFETY: as above.
            assert_eq!(unsafe { compare(a.as_ptr(), a.as_ptr(), n) }, 0);
            // SAFETY: an empty range.
            assert!(unsafe { find(a.as_ptr(), 0x00, 0) }.is_null());
        }
    }
}
