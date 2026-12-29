// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Narrow and wide string scanning and comparison of the Windows CRTs (64-bit faces).
//!
//! Answers (Wine's `dlls/msvcrt/string.c`/`wcs.c` on `_WIN64`, the same for msvcrt.dll and
//! ucrtbase.dll): `strcmp`, `strncmp`, `wcscmp` return -1/0/1; `wcsncmp` the difference of the
//! first differing units; the case-insensitive family the difference after lower-casing.
//!
//! **Case folding is locale-independent here, or declined.** In the "C" locale only 'A'..='Z'
//! fold; every other locale folds 'A'..='Z' the same way and may fold more (bytes and units
//! from 0x80 up). So two *different* units of which one is >= 0x80 decline (the call goes to Wine's
//! CRT, which knows the thread's locale); identical units compare equal in any locale.
//!
//! Word-at-a-time scans read whole aligned 8-byte words, which never cross a page, so they read
//! nothing the string's own page does not hold (the classic libc technique; volatile loads keep
//! the compiler from reasoning about the bytes past the terminator).

pub(crate) const ONES: u64 = 0x0101_0101_0101_0101;
const HIGHS: u64 = 0x8080_8080_8080_8080;
const ONES16: u64 = 0x0001_0001_0001_0001;
const HIGHS16: u64 = 0x8000_8000_8000_8000;

/// Bytes of `x` that are zero, as their high bits (exact for the lowest zero byte).
#[inline(always)]
pub(crate) fn zbits(x: u64) -> u64 {
    x.wrapping_sub(ONES) & !x & HIGHS
}

/// 16-bit units of `x` that are zero, as their high bits (exact for the lowest zero unit).
#[inline(always)]
fn zbits16(x: u64) -> u64 {
    x.wrapping_sub(ONES16) & !x & HIGHS16
}

#[inline(always)]
#[allow(
    unexpected_cfgs,
    reason = "cfg(fuzzing) is set by cargo fuzz (crates/vmmate-crt/fuzz) only"
)]
unsafe fn aligned_word(p: *const u8) -> u64 {
    // The word past a string's NUL is inside its page but may be outside its object, which
    // AddressSanitizer reports; the x86_64 fuzz build reads it with an uninstrumented load
    // (inline asm), so ASan keeps checking every other access.
    #[cfg(all(fuzzing, target_arch = "x86_64"))]
    {
        let v: u64;
        // SAFETY: as below.
        unsafe {
            core::arch::asm!("mov {v}, qword ptr [{p}]", p = in(reg) p, v = out(reg) v,
                options(nostack, readonly, preserves_flags))
        };
        v
    }
    #[cfg(not(all(fuzzing, target_arch = "x86_64")))]
    // SAFETY: p is 8-aligned and its page holds the string's next byte (caller).
    unsafe {
        core::ptr::read_volatile(p.cast::<u64>())
    }
}

/// `strlen`.
///
/// # Safety
/// A NUL-terminated string at `s`.
pub unsafe fn strlen(s: *const u8) -> usize {
    let mis = s as usize & 7;
    let base = s.wrapping_sub(mis);
    // SAFETY: aligned words from the one holding s[0] on, each in a page the string reaches.
    unsafe {
        // the bytes before s in the first word count as non-zero
        let pre = if mis == 0 {
            0
        } else {
            u64::MAX >> (64 - 8 * mis)
        };
        let mut z = zbits(aligned_word(base) | pre);
        let mut off = 0;
        while z == 0 {
            off += 8;
            z = zbits(aligned_word(base.add(off)));
        }
        off + z.trailing_zeros() as usize / 8 - mis
    }
}

/// `strnlen`: never reads past the NUL or the `n`th byte.
///
/// # Safety
/// `s` readable up to its NUL or `n` bytes, whichever comes first.
pub unsafe fn strnlen(s: *const u8, n: usize) -> usize {
    let mut i = 0;
    // SAFETY: up to the terminator or n.
    while i < n && unsafe { *s.add(i) } != 0 {
        i += 1;
    }
    i
}

/// `wcslen` (units).
///
/// # Safety
/// A NUL-terminated wide string at `s`.
pub unsafe fn wcslen(s: *const u16) -> usize {
    if s as usize & 1 != 0 {
        // misaligned: unit by unit, as byte pairs. A u16 load loop is LLVM's `wcslen` idiom on
        // Windows targets (wchar_t is 16 bits): it became a call to `wcslen`, i.e. this export,
        // a tail call into itself that hung every odd-address string.
        let b = s.cast::<u8>();
        let mut n = 0;
        // SAFETY: up to the terminator.
        while unsafe { *b.add(2 * n) | *b.add(2 * n + 1) } != 0 {
            n += 1;
        }
        return n;
    }
    let mis = (s as usize & 7) / 2;
    let base = (s as *const u8).wrapping_sub(2 * mis);
    // SAFETY: as strlen, with units.
    unsafe {
        let pre = if mis == 0 {
            0
        } else {
            u64::MAX >> (64 - 16 * mis)
        };
        let mut z = zbits16(aligned_word(base) | pre);
        let mut off = 0;
        while z == 0 {
            off += 8;
            z = zbits16(aligned_word(base.add(off)));
        }
        (off + z.trailing_zeros() as usize / 8) / 2 - mis
    }
}

#[inline(always)]
fn sign(v: i32) -> i32 {
    v.signum()
}

/// `strcmp`: -1/0/1.
///
/// # Safety
/// NUL-terminated strings.
pub unsafe fn strcmp(a: *const u8, b: *const u8) -> i32 {
    // SAFETY: up to the first difference or terminator.
    unsafe { strncmp(a, b, usize::MAX) }
}

/// `strncmp`: -1/0/1 (64-bit CRTs).
///
/// # Safety
/// Strings readable up to their terminator or `n` bytes.
pub unsafe fn strncmp(a: *const u8, b: *const u8, n: usize) -> i32 {
    // SAFETY: the caller's strings.
    sign(unsafe { strncmp_diff(a, b, n) })
}

/// `strncmp` as i386 msvcrt.dll answers it (Wine string.c without `_WIN64`/`_UCRT`): the
/// difference of the first differing bytes, unsigned.
///
/// # Safety
/// As [`strncmp`].
pub unsafe fn strncmp_diff(a: *const u8, b: *const u8, n: usize) -> i32 {
    let mut i = 0;
    // SAFETY: word reads only while both stay within their 8-aligned... pages (checked).
    unsafe {
        while i < n {
            let (pa, pb) = (a.add(i), b.add(i));
            if n - i >= 8 && same_page8(pa) && same_page8(pb) {
                let (x, y) = (
                    core::ptr::read_unaligned(pa.cast::<u64>()),
                    core::ptr::read_unaligned(pb.cast::<u64>()),
                );
                if x == y && zbits(x) == 0 {
                    i += 8;
                    continue;
                }
            }
            let (x, y) = (*pa, *pb);
            if x != y {
                return i32::from(x) - i32::from(y);
            }
            if x == 0 {
                return 0;
            }
            i += 1;
        }
    }
    0
}

/// The 8 bytes at p do not cross a 4 KiB boundary (so they are as readable as p).
#[inline(always)]
fn same_page8(p: *const u8) -> bool {
    p as usize & 0xfff <= 0xff8
}

/// `wcscmp` (-1/0/1) and `wcsncmp` (`diff`: the difference of the first differing units).
///
/// # Safety
/// Wide strings readable up to their terminator or `n` units.
pub unsafe fn wcsncmp(a: *const u16, b: *const u16, n: usize, diff: bool) -> i32 {
    let mut i = 0;
    // SAFETY: unit reads up to the first difference, terminator or n.
    unsafe {
        while i < n {
            let (x, y) = (
                core::ptr::read_unaligned(a.add(i)),
                core::ptr::read_unaligned(b.add(i)),
            );
            if x != y || x == 0 {
                let d = i32::from(x) - i32::from(y);
                return if diff { d } else { sign(d) };
            }
            i += 1;
        }
    }
    0
}

/// `wcschr`: the first `c` in the string, its terminator included (`c` = 0 finds it).
///
/// # Safety
/// A NUL-terminated wide string at `s`.
pub unsafe fn wcschr(s: *const u16, c: u16) -> *const u16 {
    let mut p = s;
    // SAFETY: up to the terminator.
    unsafe {
        if p as usize & 1 == 0 {
            // units up to the next 8-byte boundary, then aligned words
            while p as usize & 7 != 0 {
                let u = *p;
                if u == c {
                    return p;
                }
                if u == 0 {
                    return core::ptr::null();
                }
                p = p.add(1);
            }
            let pat = u64::from(c) * ONES16;
            loop {
                let w = aligned_word(p.cast());
                let (zc, z0) = (zbits16(w ^ pat), zbits16(w));
                if zc | z0 != 0 {
                    break;
                }
                p = p.add(4);
            }
        }
        loop {
            let u = core::ptr::read_unaligned(p);
            if u == c {
                return p;
            }
            if u == 0 {
                return core::ptr::null();
            }
            p = p.add(1);
        }
    }
}

/// `strchr`: the first byte equal to `c` (the terminator when `c` is 0), else NULL. Wine's and
/// the CRTs' answer: `c` is truncated to a byte.
///
/// # Safety
/// A NUL-terminated string at `s`.
pub unsafe fn strchr(s: *const u8, c: u8) -> *const u8 {
    let mis = s as usize & 7;
    let base = s.wrapping_sub(mis);
    let pat = u64::from(c) * ONES;
    // SAFETY: aligned words from the one holding s[0] on, each in a page the string reaches.
    unsafe {
        // the bytes before s in the first word count as neither terminator nor match
        let pre = if mis == 0 {
            0
        } else {
            u64::MAX >> (64 - 8 * mis)
        };
        let mut w = aligned_word(base);
        let mut z = zbits(w | pre) | zbits((w ^ pat) | pre);
        let mut off = 0;
        while z == 0 {
            off += 8;
            w = aligned_word(base.add(off));
            z = zbits(w) | zbits(w ^ pat);
        }
        // the lowest flagged byte is exact (each zbits is exact for its own lowest byte)
        let p = base.add(off + z.trailing_zeros() as usize / 8);
        if *p == c { p } else { core::ptr::null() }
    }
}

/// `strrchr`: the last byte equal to `c` (the terminator when `c` is 0), else NULL.
///
/// # Safety
/// A NUL-terminated string at `s`.
pub unsafe fn strrchr(s: *const u8, c: u8) -> *const u8 {
    // SAFETY: [s, s+len] is the string with its terminator.
    unsafe {
        let len = strlen(s);
        if c == 0 {
            return s.add(len);
        }
        let mut i = len;
        while i > 0 {
            i -= 1;
            if *s.add(i) == c {
                return s.add(i);
            }
        }
        core::ptr::null()
    }
}

/// `wcsrchr`: the last unit equal to `c` (the terminator when `c` is 0), else NULL.
///
/// # Safety
/// A NUL-terminated wide string at `s`.
pub unsafe fn wcsrchr(s: *const u16, c: u16) -> *const u16 {
    // SAFETY: [s, s+len] is the string with its terminator.
    unsafe {
        let len = wcslen(s);
        if c == 0 {
            return s.add(len);
        }
        let mut i = len;
        while i > 0 {
            i -= 1;
            if core::ptr::read_unaligned(s.add(i)) == c {
                return s.add(i);
            }
        }
        core::ptr::null()
    }
}

/// ASCII lower case of the 8 bytes of `x`, all below 0x80.
#[inline(always)]
fn fold8(x: u64) -> u64 {
    // per byte b < 0x80: b + 0x3f has its high bit iff b >= 'A', b + 0x25 iff b > 'Z'
    let upper =
        x.wrapping_add(0x3f3f_3f3f_3f3f_3f3f) & !x.wrapping_add(0x2525_2525_2525_2525) & HIGHS;
    x | upper >> 2
}

/// `_strnicmp` / `_stricmp` (`n` = INT_MAX) and their `_l` forms: the difference of the first
/// differing bytes after ASCII lower-casing; None (decline) for NULL, `n` > INT_MAX, or two
/// different bytes of which one is >= 0x80.
///
/// # Safety
/// Non-NULL strings readable up to their terminator or `n` bytes.
pub unsafe fn strnicmp(a: *const u8, b: *const u8, n: usize) -> Option<i32> {
    if n == 0 {
        return Some(0);
    }
    if a.is_null() || b.is_null() || n > i32::MAX as usize {
        return None;
    }
    let mut i = 0;
    // SAFETY: as strncmp.
    unsafe {
        while i < n {
            let (pa, pb) = (a.add(i), b.add(i));
            if n - i >= 8 && same_page8(pa) && same_page8(pb) {
                let (x, y) = (
                    core::ptr::read_unaligned(pa.cast::<u64>()),
                    core::ptr::read_unaligned(pb.cast::<u64>()),
                );
                if zbits(x) == 0 && (x == y || ((x | y) & HIGHS == 0 && fold8(x) == fold8(y))) {
                    i += 8;
                    continue;
                }
            }
            let (x, y) = (*pa, *pb);
            if x != y {
                if x >= 0x80 || y >= 0x80 {
                    return None;
                }
                let (p, q) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
                if p != q {
                    return Some(i32::from(p) - i32::from(q));
                }
            } else if x == 0 {
                return Some(0);
            }
            i += 1;
        }
    }
    Some(0)
}

/// How the CRT folds a wide unit in the locale that applies (Wine's msvcrt `_towlower_l`): in
/// the "C" locale (no LC_CTYPE handle) only 'A'..'Z'; in any other locale
/// `LCMapStringW(LCMAP_LOWERCASE)`, i.e. the NLS default table ([`crate::casemap::lower`]: no
/// locale uses linguistic casing here).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WFold {
    /// The "C" locale.
    Ascii,
    /// Any other locale.
    Nls,
}

#[inline(always)]
fn lo_ascii16(u: u16) -> u16 {
    if u.wrapping_sub(0x41) < 26 {
        u + 0x20
    } else {
        u
    }
}

/// ASCII lower case of the 4 units of `x` (every other unit unchanged, 0x8000.. included).
#[inline(always)]
fn fold4(x: u64) -> u64 {
    // per unit u: t = u & 0x7fff; t + 0x7fbf has bit 15 iff t >= 'A', t + 0x7fa5 iff t > 'Z'
    // (no carry out of the unit: t <= 0x7fff); a unit with bit 15 set is not a letter
    let t = x & !HIGHS16;
    let upper = t.wrapping_add(0x7fbf_7fbf_7fbf_7fbf)
        & !t.wrapping_add(0x7fa5_7fa5_7fa5_7fa5)
        & !x
        & HIGHS16;
    x | upper >> 10
}

/// `_wcsnicmp` / `_wcsicmp` (`n` = usize::MAX) and their `_l` forms, as Wine's
/// `_wcsnicmp_l`: the difference of the first units that differ after the locale's fold (or of
/// the terminator's position). Units that differ only in ASCII case compare equal in every
/// locale, so `fold` (the locale's [`WFold`]; None declines to Wine) is asked only at the
/// first non-ASCII unit that differs from the other string's, at most once per call. None
/// (decline) for NULL strings (Wine's invalid-parameter path). No INT_MAX limit: Wine's and
/// Windows' wide forms have none. 4 units per step where both reads stay in their page.
///
/// # Safety
/// Non-NULL wide strings readable up to their terminator or `n` units.
pub unsafe fn wcsnicmp(
    a: *const u16,
    b: *const u16,
    n: usize,
    fold: impl FnOnce() -> Option<WFold>,
) -> Option<i32> {
    if n == 0 {
        return Some(0);
    }
    if a.is_null() || b.is_null() {
        return None;
    }
    let mut fold = Some(fold);
    let mut mode = None;
    let mut i = 0;
    // SAFETY: unit reads up to the first difference, terminator or n; word reads only of 4
    // units before n that stay in the page of their first byte.
    unsafe {
        while i < n {
            let (pa, pb) = (a.add(i), b.add(i));
            if n - i >= 4 && same_page8(pa.cast()) && same_page8(pb.cast()) {
                let (x, y) = (
                    core::ptr::read_unaligned(pa.cast::<u64>()),
                    core::ptr::read_unaligned(pb.cast::<u64>()),
                );
                if zbits16(x) == 0 && (x == y || fold4(x) == fold4(y)) {
                    i += 4;
                    continue;
                }
            }
            let (x, y) = (core::ptr::read_unaligned(pa), core::ptr::read_unaligned(pb));
            if x != y {
                let (p, q) = if (x | y) < 0x80 {
                    (lo_ascii16(x), lo_ascii16(y))
                } else {
                    if mode.is_none() {
                        mode = Some(fold.take().and_then(|f| f())?);
                    }
                    match mode {
                        Some(WFold::Nls) => (crate::casemap::lower(x), crate::casemap::lower(y)),
                        _ => (lo_ascii16(x), lo_ascii16(y)),
                    }
                };
                if p != q {
                    return Some(i32::from(p) - i32::from(q));
                }
            } else if x == 0 {
                return Some(0);
            }
            i += 1;
        }
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    /// msvcrt_string.c's non-_WIN64 expectations (i386 msvcrt.dll returns the byte difference).
    #[test]
    #[allow(
        clippy::manual_c_str_literals,
        reason = "byte strings with high bytes, as the C tests"
    )]
    fn strncmp_diff_is_the_unsigned_byte_difference() {
        // SAFETY: NUL-terminated literals.
        unsafe {
            let d = |a: &[u8], b: &[u8], n| strncmp_diff(a.as_ptr(), b.as_ptr(), n);
            assert_eq!(d(b"abc\0", b"abd\0", 3), -1);
            assert_eq!(d(b"abd\0", b"abc\0", 3), 1);
            assert_eq!(d(b"ab\xff\0", b"ab\x01\0", 3), 0xfe);
            assert_eq!(d(b"ab\0", b"abc\0", 5), -i32::from(b'c'));
            assert_eq!(d(b"abc\0", b"abd\0", 2), 0);
            assert_eq!(strncmp(b"ab\xff\0".as_ptr(), b"ab\x01\0".as_ptr(), 3), 1);
        }
    }

    use super::*;

    fn rnd(seed: &mut u32) -> u32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        *seed
    }

    /// WX-2e fuzz finding: a wide string at an odd address (a narrow buffer read as wide, packed
    /// data) hung `wcslen` in the release build.
    #[test]
    fn wide_at_odd_addresses() {
        let mut raw = vec![0x41u8; 300];
        for start in [1usize, 3, 5, 7, 9] {
            for len in 0..40 {
                raw.fill(0x41);
                raw[start + 2 * len] = 0;
                raw[start + 2 * len + 1] = 0;
                let p = raw.as_ptr().wrapping_add(start).cast::<u16>();
                // SAFETY: a terminated wide string at an odd address in raw.
                unsafe {
                    assert_eq!(wcslen(core::hint::black_box(p)), len);
                    let r = wcschr(core::hint::black_box(p), 0);
                    assert_eq!((r as usize - p as usize) / 2, len);
                    let r = wcsrchr(core::hint::black_box(p), 0x4141);
                    assert_eq!(r.is_null(), len == 0);
                    assert_eq!(wcsncmp(p, p, usize::MAX, false), 0);
                    assert_eq!(wcsnicmp(p, p, usize::MAX, || None), Some(0));
                }
            }
        }
    }

    #[test]
    fn lengths_at_every_alignment() {
        let mut buf = vec![b'x'; 256];
        let mut wbuf = vec![0x4141u16; 256];
        for start in 0..16 {
            for len in 0..80 {
                buf.fill(b'x');
                buf[start + len] = 0;
                // SAFETY: a terminated string in buf.
                assert_eq!(unsafe { strlen(buf.as_ptr().add(start)) }, len);
                wbuf.fill(0x4141);
                wbuf[start + len] = 0;
                // SAFETY: as above.
                assert_eq!(unsafe { wcslen(wbuf.as_ptr().add(start)) }, len);
                // SAFETY: as above.
                let r = unsafe { wcschr(wbuf.as_ptr().add(start), 0) };
                assert_eq!(r, wbuf[start + len..].as_ptr());
                if len > 3 {
                    wbuf[start + 3] = 0x0042;
                    // SAFETY: as above.
                    let r = unsafe { wcschr(wbuf.as_ptr().add(start), 0x42) };
                    assert_eq!(r, wbuf[start + 3..].as_ptr());
                    // SAFETY: as above.
                    assert!(unsafe { wcschr(wbuf.as_ptr().add(start), 0x43) }.is_null());
                }
            }
        }
    }

    #[test]
    fn searches_like_wine() {
        // Wine's loops (dlls/msvcrt/string.c strchr/strrchr, wcs.c wcsrchr)
        fn chr(s: &[u8], c: u8) -> Option<usize> {
            let mut i = 0;
            loop {
                if s[i] == c {
                    return Some(i);
                }
                if s[i] == 0 {
                    return None;
                }
                i += 1;
            }
        }
        fn rchr<T: Copy + PartialEq + Default>(s: &[T], c: T) -> Option<usize> {
            let mut r = None;
            let mut i = 0;
            loop {
                if s[i] == c {
                    r = Some(i);
                }
                if s[i] == T::default() {
                    return r;
                }
                i += 1;
            }
        }
        let alpha = b"ab\\/.\x80\xff";
        let mut seed = 0x1234_5679u32;
        let mut buf = [0u8; 160];
        for k in 0..20000u32 {
            let start = (k % 16) as usize;
            let len = (rnd(&mut seed) % 120) as usize;
            for b in buf.iter_mut().skip(start).take(len) {
                *b = alpha[rnd(&mut seed) as usize % alpha.len()];
            }
            buf[start + len] = 0;
            let s = &buf[start..];
            let w: Vec<u16> = s
                .iter()
                .map(|&b| u16::from(b) | if b == 0x80 { 0x4100 } else { 0 })
                .collect();
            for c in [0u8, b'a', b'\\', b'.', 0x80, 0xff, b'z'] {
                let wc = u16::from(c) | if c == 0x80 { 0x4100 } else { 0 };
                // SAFETY: terminated strings in buf / w.
                unsafe {
                    let at =
                        |p: *const u8| (!p.is_null()).then(|| p.offset_from(s.as_ptr()) as usize);
                    assert_eq!(at(strchr(s.as_ptr(), c)), chr(s, c), "{k} {c}");
                    assert_eq!(at(strrchr(s.as_ptr(), c)), rchr(s, c), "{k} {c}");
                    let r = wcsrchr(w.as_ptr(), wc);
                    assert_eq!(
                        (!r.is_null()).then(|| r.offset_from(w.as_ptr()) as usize),
                        rchr(&w, wc)
                    );
                }
            }
        }
    }

    /// The "C" locale's answers, None where another locale could answer differently.
    fn ref_nicmp(a: &[u16], b: &[u16], n: usize) -> Option<i32> {
        for i in 0..n {
            let (x, y) = (a[i], b[i]);
            if x != y && (x >= 0x80 || y >= 0x80) {
                return None;
            }
            let lo = |u: u16| {
                if (0x41..=0x5a).contains(&u) {
                    u + 0x20
                } else {
                    u
                }
            };
            let (p, q) = (lo(x), lo(y));
            if p != q || p == 0 {
                return Some(i32::from(p) - i32::from(q));
            }
        }
        Some(0)
    }

    #[test]
    fn compares_against_reference() {
        let alpha = b"aAbBzZ[_`@{0\x80\xc0\xe0";
        let mut seed = 0x9e37_79b9u32;
        for k in 0..30000u32 {
            let len = (rnd(&mut seed) % 24) as usize;
            let mut x: Vec<u8> = (0..len)
                .map(|_| alpha[rnd(&mut seed) as usize % alpha.len()])
                .collect();
            let mut y = x.clone();
            for c in y.iter_mut() {
                match rnd(&mut seed) % 8 {
                    0 => *c ^= 0x20,
                    1 => *c = alpha[rnd(&mut seed) as usize % alpha.len()],
                    _ => {}
                }
            }
            if rnd(&mut seed).is_multiple_of(4) {
                y.truncate(rnd(&mut seed) as usize % (len + 1));
            }
            x.resize(len + 40, 0);
            y.resize(len + 40, 0);
            let n = (rnd(&mut seed) % 30) as usize;
            let off = (k % 8) as usize;
            let xs = [&vec![0u8; off][..], &x].concat();
            let (pa, pb) = (xs[off..].as_ptr(), y.as_ptr());
            let wx: Vec<u16> = x.iter().map(|&c| u16::from(c)).collect();
            let wy: Vec<u16> = y.iter().map(|&c| u16::from(c)).collect();
            let want = ref_nicmp(&wx, &wy, n);
            // SAFETY: terminated buffers longer than n.
            unsafe {
                assert_eq!(strnicmp(pa, pb, n), want, "{x:?} {y:?} {n}");
                assert_eq!(wcsnicmp(wx.as_ptr(), wy.as_ptr(), n, || None), want);
                let c = x[..n]
                    .iter()
                    .zip(&y[..n])
                    .position(|(p, q)| p != q || *p == 0);
                let d = c.map_or(0, |i| i32::from(x[i]) - i32::from(y[i]));
                assert_eq!(strncmp(pa, pb, n), d.signum());
                assert_eq!(wcsncmp(wx.as_ptr(), wy.as_ptr(), n, true), d);
                assert_eq!(wcsncmp(wx.as_ptr(), wy.as_ptr(), n, false), d.signum());
                let lx = x.iter().position(|&c| c == 0).unwrap();
                let ly = y.iter().position(|&c| c == 0).unwrap();
                assert_eq!(strcmp(pa, pb), x[..=lx].cmp(&y[..=ly]) as i32);
            }
        }
        // SAFETY: NULL and count checks only.
        unsafe {
            assert_eq!(strnicmp(core::ptr::null(), c"a".as_ptr().cast(), 1), None);
            assert_eq!(
                strnicmp(c"a".as_ptr().cast(), c"A".as_ptr().cast(), 1 << 31),
                None
            );
            assert_eq!(
                strnicmp(
                    c"a".as_ptr().cast(),
                    c"A".as_ptr().cast(),
                    i32::MAX as usize
                ),
                Some(0)
            );
            assert_eq!(
                wcsnicmp(core::ptr::null(), core::ptr::null(), 0, || None),
                Some(0)
            );
        }
    }

    /// Wine's `_wcsnicmp_l` loop with a `_towlower_l`.
    fn wine_nicmp(a: &[u16], b: &[u16], n: usize, low: impl Fn(u16) -> u16) -> i32 {
        if n == 0 {
            return 0;
        }
        let (mut i, mut n) = (0, n);
        loop {
            let (c1, c2) = (low(a[i]), low(b[i]));
            i += 1;
            n -= 1;
            if n == 0 || c1 == 0 || c1 != c2 {
                return i32::from(c1) - i32::from(c2);
            }
        }
    }

    #[test]
    fn nls_table_matches_wine_samples() {
        use crate::casemap::lower;
        // from the reference engine's sortdefault.nls (scripts/gen-crt-casemap.py)
        for (c, l) in [
            (0x41, 0x61),
            (0x5a, 0x7a),
            (0x61, 0x61),
            (0xc0, 0xe0),
            (0xd7, 0xd7),
            (0x130, 0x130),
            (0x178, 0xff),
            (0x391, 0x3b1),
            (0x410, 0x430),
            (0xff21, 0xff41),
            (0x212a, 0x212a),
            (0xd800, 0xd800),
            (0, 0),
        ] {
            assert_eq!(lower(c), l, "{c:#x}");
        }
        // only 'A'..'Z' below 0x80, and nothing outside it folds into ASCII
        for c in 0..=0xffffu16 {
            let l = lower(c);
            assert_eq!(c < 0x80, l < 0x80, "{c:#x}");
            if c < 0x80 {
                assert_eq!(l, lo_ascii16(c));
            }
        }
    }

    #[test]
    fn wide_folds_by_locale_like_wine() {
        let walpha: [u16; 24] = [
            0x61, 0x41, 0x62, 0x49, 0x69, 0x7a, 0x5a, 0x30, 0x40, 0x5b, 0x60, 0xc0, 0xe0, 0xc9,
            0xe9, 0xff, 0x178, 0x130, 0x391, 0x3b1, 0x410, 0x430, 0xff21, 0x8041,
        ];
        let mut seed = 0x1234_5679u32;
        for k in 0..40000u32 {
            let len = (rnd(&mut seed) % 40) as usize;
            let mut x: Vec<u16> = (0..len)
                .map(|_| walpha[rnd(&mut seed) as usize % walpha.len()])
                .collect();
            let mut y = x.clone();
            for c in y.iter_mut() {
                match rnd(&mut seed) % 10 {
                    0 if *c < 0x80 => *c ^= 0x20,
                    0 => *c = crate::casemap::lower(*c),
                    1 => *c = walpha[rnd(&mut seed) as usize % walpha.len()],
                    _ => {}
                }
            }
            if rnd(&mut seed).is_multiple_of(5) {
                y.truncate(rnd(&mut seed) as usize % (len + 1));
            }
            x.resize(len + 8, 0);
            y.resize(len + 8, 0);
            let n = if k % 3 == 0 {
                usize::MAX
            } else {
                (rnd(&mut seed) % 44) as usize
            };
            let m = n.min(len + 8);
            let off = (k % 4) as usize;
            let xs = [&vec![0u16; off][..], &x].concat();
            for (mode, low) in [
                (WFold::Ascii, lo_ascii16 as fn(u16) -> u16),
                (WFold::Nls, crate::casemap::lower as fn(u16) -> u16),
            ] {
                let want = wine_nicmp(&x, &y, m, low);
                let asked = core::cell::Cell::new(0);
                // SAFETY: terminated buffers; reads stop at the terminator or n.
                let got = unsafe {
                    wcsnicmp(xs[off..].as_ptr(), y.as_ptr(), n, || {
                        asked.set(asked.get() + 1);
                        Some(mode)
                    })
                };
                assert_eq!(got, Some(want), "{mode:?} {x:x?} {y:x?} {n}");
                assert!(asked.get() <= 1);
            }
        }
    }
}
