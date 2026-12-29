//! N9: wide-string comparison for i386 guests (docs/designs/native-dlls.md section 4.10): the
//! CRTs' and ntdll's `wcslen`, `wcscmp`, `wcsncmp`, `_wcsicmp`, `_wcsnicmp`, kernelbase's
//! `CompareStringOrdinal` and ntdll's `RtlCompareUnicodeStrings`.
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the C standard (`wcslen`, `wcscmp`, `wcsncmp`) and Microsoft Learn (`_wcsicmp`,
//!   `_wcsnicmp`: case-insensitive comparison; `CompareStringOrdinal`: code-unit comparison,
//!   `CSTR_*` results, -1 meaning null-terminated; `RtlCompareUnicodeStrings`);
//! - black-box observation of the engine's x86 code with bindings off (`wobs.c` in the lane
//!   tools: 6,000 random pairs over 12 DLLs and 25 characters, ASCII and not): `wcscmp` returns
//!   -1/0/1 in the CRTs and the code-unit difference in ntdll; `wcsncmp`, `_wcsicmp` and
//!   `_wcsnicmp` return the difference of the (lowered) code units everywhere; the case-folding
//!   functions fold A-Z to a-z (lowering) and `CompareStringOrdinal`/`RtlCompareUnicodeStrings`
//!   fold a-z to A-Z (upper-casing); `RtlCompareUnicodeStrings` returns the difference of the
//!   first differing (folded) units, else the length difference; `CompareStringOrdinal` leaves
//!   the last error alone.
//!
//! Wine's tests (ntdll:string, msvcrt:string, ucrtbase:string,
//! kernel32:locale) and the probe's corpus, in both modes, are the oracles.
//!
//! Declined (Wine's code runs): pointers below [`MIN_PTR`]; for the case-folding comparisons, a
//! unit at or above 0x80 reached before the result is known (folding beyond ASCII needs the
//! case tables). `CompareStringOrdinal` compares a count's units NULs included and takes any
//! nonzero ignore-case argument as TRUE (observed over 3,000 cases, `ordobs.c`).

use crate::guest::{MIN_PTR, rd16};

#[inline(always)]
fn ok_ptr(p: u32) -> bool {
    p >= MIN_PTR
}

#[inline(always)]
fn unit(p: u32, i: u32) -> u32 {
    rd16(p.wrapping_add(i.wrapping_mul(2))) as u32
}

#[inline(always)]
fn lower(c: u32) -> u32 {
    if (0x41..=0x5a).contains(&c) {
        c + 32
    } else {
        c
    }
}

#[inline(always)]
fn upper(c: u32) -> u32 {
    if (0x61..=0x7a).contains(&c) {
        c - 32
    } else {
        c
    }
}

fn sign(d: i32) -> u32 {
    d.signum() as u32
}

/// `wcslen(s)`.
pub fn wcslen(s: u32) -> Option<u32> {
    if !ok_ptr(s) {
        return None;
    }
    let mut n = 0u32;
    while unit(s, n) != 0 {
        n += 1;
    }
    Some(n)
}

/// `wcscmp(a, b)`: -1/0/1 (`diff` false: the CRTs) or the code-unit difference (ntdll).
pub fn wcscmp(a: u32, b: u32, diff: bool) -> Option<u32> {
    if !ok_ptr(a) || !ok_ptr(b) {
        return None;
    }
    let mut i = 0;
    loop {
        let (x, y) = (unit(a, i), unit(b, i));
        if x != y || x == 0 {
            let d = x as i32 - y as i32;
            return Some(if diff { d as u32 } else { sign(d) });
        }
        i += 1;
    }
}

/// `wcsncmp(a, b, n)`, `_wcsicmp(a, b)` (n = u32::MAX), `_wcsnicmp(a, b, n)`: the difference of
/// the first differing (lowered, `fold`) units, 0 when the strings or the count end equal.
pub fn wcsncmp(a: u32, b: u32, n: u32, fold: bool) -> Option<u32> {
    if n == 0 {
        return Some(0);
    }
    if !ok_ptr(a) || !ok_ptr(b) {
        return None;
    }
    let mut i = 0;
    while i < n {
        let (x, y) = (unit(a, i), unit(b, i));
        let (p, q) = if fold {
            if (x >= 0x80 || y >= 0x80) && x != y {
                return None;
            }
            (lower(x), lower(y))
        } else {
            (x, y)
        };
        if p != q || p == 0 {
            return Some((p as i32 - q as i32) as u32);
        }
        i += 1;
    }
    Some(0)
}

/// `CompareStringOrdinal(s1, n1, s2, n2, ignore_case)`: `CSTR_LESS_THAN` (1), `CSTR_EQUAL` (2)
/// or `CSTR_GREATER_THAN` (3); a negative count means null-terminated.
pub fn compare_string_ordinal(s1: u32, n1: u32, s2: u32, n2: u32, ic: u32) -> Option<u32> {
    if !ok_ptr(s1) || !ok_ptr(s2) {
        return None;
    }
    // a count is that many units, NULs included (observed); negative: up to the NUL
    // (counts below -1 are not documented: Wine's code)
    let len = |s: u32, n: u32| match n as i32 {
        -1 => wcslen(s),
        c if c < 0 => None,
        _ => Some(n),
    };
    let (l1, l2) = (len(s1, n1)?, len(s2, n2)?);
    for i in 0..l1.min(l2) {
        let (x, y) = (unit(s1, i), unit(s2, i));
        // any nonzero BOOL ignores case (observed)
        let (p, q) = if ic != 0 {
            if (x >= 0x80 || y >= 0x80) && x != y {
                return None;
            }
            (upper(x), upper(y))
        } else {
            (x, y)
        };
        if p != q {
            return Some(if p < q { 1 } else { 3 });
        }
    }
    Some(match l1.cmp(&l2) {
        std::cmp::Ordering::Less => 1,
        std::cmp::Ordering::Equal => 2,
        std::cmp::Ordering::Greater => 3,
    })
}

/// `RtlCompareUnicodeStrings(s1, len1, s2, len2, case_insensitive)` (lengths in units): the
/// difference of the first differing (upper-cased) units, else `len1 - len2`.
pub fn rtl_compare_unicode_strings(s1: u32, l1: u32, s2: u32, l2: u32, ci: u32) -> Option<u32> {
    let ci = ci & 0xff != 0;
    let n = l1.min(l2);
    if n != 0 && (!ok_ptr(s1) || !ok_ptr(s2)) {
        return None;
    }
    for i in 0..n {
        let (x, y) = (unit(s1, i), unit(s2, i));
        let (p, q) = if ci {
            if (x >= 0x80 || y >= 0x80) && x != y {
                return None;
            }
            (upper(x), upper(y))
        } else {
            (x, y)
        };
        if p != q {
            return Some((p as i32 - q as i32) as u32);
        }
    }
    Some(l1.wrapping_sub(l2))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(a: u32, s: &[u16]) {
        crate::guest::test_base();
        for (i, &u) in s.iter().chain(&[0]).enumerate() {
            // SAFETY: the test reservation.
            unsafe { std::ptr::write_unaligned(crate::guest::gp(a + 2 * i as u32) as *mut u16, u) };
        }
    }

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn observed_semantics() {
        put(0x30000, &w("TreeView"));
        put(0x30100, &w("treeview"));
        put(0x30200, &w("Tree"));
        put(0x30300, &[0x54, 0xe4, 0x41]);
        put(0x30400, &[0x54, 0xc4, 0x41]);
        assert_eq!(wcslen(0x30000), Some(8));
        assert_eq!(wcscmp(0x30000, 0x30100, false), Some(u32::MAX));
        assert_eq!(
            wcscmp(0x30000, 0x30100, true),
            Some((0x54 - 0x74i32) as u32)
        );
        assert_eq!(wcsncmp(0x30000, 0x30100, u32::MAX, true), Some(0));
        assert_eq!(wcsncmp(0x30000, 0x30200, u32::MAX, true), Some(b'v' as u32));
        assert_eq!(wcsncmp(0x30000, 0x30200, 4, true), Some(0));
        assert_eq!(
            wcsncmp(0x30000, 0x30100, 3, false),
            Some((0x54 - 0x74i32) as u32)
        );
        // non-ASCII reached before the result: declines when folding, served otherwise
        assert_eq!(wcsncmp(0x30300, 0x30400, u32::MAX, true), None);
        assert_eq!(wcsncmp(0x30300, 0x30400, u32::MAX, false), Some(0x20));
        assert_eq!(
            compare_string_ordinal(0x30000, u32::MAX, 0x30100, u32::MAX, 1),
            Some(2)
        );
        assert_eq!(compare_string_ordinal(0x30000, 8, 0x30100, 8, 0), Some(1));
        assert_eq!(
            compare_string_ordinal(0x30200, u32::MAX, 0x30100, 4, 1),
            Some(2)
        );
        // a count past the NUL compares the NUL too; any nonzero BOOL ignores case
        assert_eq!(compare_string_ordinal(0x30200, 5, 0x30100, 4, 1), Some(3));
        assert_eq!(compare_string_ordinal(0x30200, 5, 0x30200, 5, 1), Some(2));
        assert_eq!(compare_string_ordinal(0x30000, 8, 0x30100, 8, 7), Some(2));
        assert_eq!(
            rtl_compare_unicode_strings(0x30000, 8, 0x30100, 8, 1),
            Some(0)
        );
        assert_eq!(
            rtl_compare_unicode_strings(0x30000, 8, 0x30200, 4, 1),
            Some(4)
        );
        assert_eq!(
            rtl_compare_unicode_strings(0x30100, 8, 0x30000, 8, 0),
            Some(0x20)
        );
        assert_eq!(rtl_compare_unicode_strings(0, 0, 0, 0, 0), Some(0));
    }
}
