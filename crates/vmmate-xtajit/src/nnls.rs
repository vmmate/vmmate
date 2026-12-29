//! N8: kernelbase's locale-aware string comparison for i386 guests (docs/designs/native-dlls.md
//! section 4.8): `CompareStringA`/`CompareStringW`/`CompareStringEx` and `lstrcmp(i)A/W` for
//! ASCII text in the locales whose default sort orders ASCII alike, with Wine's x86 code for
//! everything else.
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the Win32 API reference: `CompareString*` return `CSTR_LESS_THAN` (1), `CSTR_EQUAL` (2) or
//!   `CSTR_GREATER_THAN` (3); a negative count means a null-terminated string; the comparison
//!   flags (`NORM_IGNORECASE`, `NORM_IGNORESYMBOLS`, `SORT_STRINGSORT`...); `lstrcmp`/
//!   `lstrcmpi` return negative, zero or positive; "word sort" treats the hyphen and the
//!   apostrophe specially;
//! - Microsoft's documented model of sorting weights (alphanumeric, diacritic, case and special
//!   weights compared level by level);
//! - black-box observation of the engine's x86 code with bindings off (`cmpobs.c`/`lsobs.c` in
//!   the lane tools; 127 x 127 single characters and "a<c>b" against "ab<d>" for 13 flag sets,
//!   900,000 random strings over 37 locales): the order of the 127 ASCII characters; which of
//!   them are special in word sort (the controls 0x01-0x08, 0x0e-0x1f, 0x7f, the apostrophe and
//!   the hyphen); special weights compare after the case level, an earlier position weighing
//!   more; `lstrcmp(i)` is `CompareString(<the thread locale>, 0 or NORM_IGNORECASE) - 2` (the
//!   32-bit TEB's `CurrentLocale` at +0xc4, which `SetThreadLocale` sets: winternl.h's TEB);
//!   `LOCALE_USER_DEFAULT` does not follow the thread locale; the last error is untouched on
//!   success.
//!
//! Wine's tests (kernel32:locale) and the probe's corpus,
//! in both modes, are the oracles.
//!
//! Declined (Wine's code runs): any character outside 0x01-0x7f, an embedded NUL inside an
//! explicit count, more than [`MAX_CHARS`] characters, NULL or low pointers, unknown flags or
//! `SORT_DIGITSASNUMBERS`, a locale outside [`locale_ok`], a sort other than the default,
//! `CompareStringEx` with version information or a reserved argument.

use std::cmp::Ordering;
use std::sync::atomic::{AtomicU32, Ordering as AO};

use crate::guest::{MIN_PTR, rd8, rd16, rd32};

pub const NORM_IGNORECASE: u32 = 0x1;
pub const NORM_IGNORENONSPACE: u32 = 0x2;
pub const NORM_IGNORESYMBOLS: u32 = 0x4;
pub const LINGUISTIC_IGNORECASE: u32 = 0x10;
pub const LINGUISTIC_IGNOREDIACRITIC: u32 = 0x20;
pub const SORT_STRINGSORT: u32 = 0x1000;
pub const NORM_IGNOREKANATYPE: u32 = 0x10000;
pub const NORM_IGNOREWIDTH: u32 = 0x20000;
pub const NORM_LINGUISTIC_CASING: u32 = 0x800_0000;

/// The flags served: the rest (and SORT_DIGITSASNUMBERS, LOCALE_USE_CP_ACP...) decline. The
/// diacritic, kana and width flags change nothing for ASCII (observed).
const FLAGS_OK: u32 = NORM_IGNORECASE
    | NORM_IGNORENONSPACE
    | NORM_IGNORESYMBOLS
    | LINGUISTIC_IGNORECASE
    | LINGUISTIC_IGNOREDIACRITIC
    | SORT_STRINGSORT
    | NORM_IGNOREKANATYPE
    | NORM_IGNOREWIDTH
    | NORM_LINGUISTIC_CASING;

/// Longest string compared natively (characters).
pub const MAX_CHARS: usize = 1024;

/// The observed order of the ASCII characters (1 = first); an upper-case letter's primary
/// weight is its lower-case letter's (the case level tells them apart).
const RANK: [u8; 128] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 31, 32, 33, 34, 35, 9, 10, //
    11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, //
    30, 36, 37, 38, 39, 40, 41, 28, 42, 43, 44, 62, 45, 29, 46, 47, //
    66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 48, 49, 63, 64, 65, 50, //
    51, 77, 79, 81, 83, 85, 87, 89, 91, 93, 95, 97, 99, 101, 103, 105, //
    107, 109, 111, 113, 115, 117, 119, 121, 123, 125, 127, 52, 53, 54, 55, 56, //
    57, 76, 78, 80, 82, 84, 86, 88, 90, 92, 94, 96, 98, 100, 102, 104, //
    106, 108, 110, 112, 114, 116, 118, 120, 122, 124, 126, 58, 59, 60, 61, 27, //
];

/// Special in word sort (no primary weight; compared last): the controls but TAB-CR, the
/// apostrophe and the hyphen.
#[inline]
fn special(c: u8) -> bool {
    matches!(c, 0x01..=0x08 | 0x0e..=0x1f | 0x7f | b'\'' | b'-')
}

/// A symbol for `NORM_IGNORESYMBOLS`: anything but a letter or a digit (dropped entirely).
#[inline]
fn symbol(c: u8) -> bool {
    !c.is_ascii_alphanumeric()
}

#[inline]
fn primary(c: u8) -> u8 {
    RANK[c.to_ascii_lowercase() as usize]
}

/// Per character: its primary weight (upper-case letters folded) in the low 7 bits, then
/// [`C_UPPER`], [`C_SPECIAL`] and [`C_SYMBOL`].
const C_UPPER: u16 = 0x100;
const C_SPECIAL: u16 = 0x200;
const C_SYMBOL: u16 = 0x400;
const CLASS: [u16; 128] = {
    let mut t = [0u16; 128];
    let mut c = 1;
    while c < 128 {
        let b = c as u8;
        let lower = if b.is_ascii_uppercase() { b + 32 } else { b };
        let mut v = RANK[lower as usize] as u16;
        if b.is_ascii_uppercase() {
            v |= C_UPPER;
        }
        if matches!(b, 0x01..=0x08 | 0x0e..=0x1f | 0x7f | b'\'' | b'-') {
            v |= C_SPECIAL;
        }
        if !b.is_ascii_alphanumeric() {
            v |= C_SYMBOL;
        }
        t[c] = v;
        c += 1;
    }
    t
};

/// Compare two ASCII strings (bytes 0x01-0x7f) under `flags` (within [`FLAGS_OK`]): the
/// primary weights, then the case of the letters, then the special characters (word sort)
/// by position (earlier weighs more), then by weight. Strings without characters the flags
/// drop or set aside take one pass.
pub fn compare(a: &[u8], b: &[u8], flags: u32) -> Ordering {
    let aside = if flags & NORM_IGNORESYMBOLS != 0 {
        C_SYMBOL
    } else if flags & SORT_STRINGSORT == 0 {
        C_SPECIAL
    } else {
        0
    };
    // lockstep while every character has a primary weight: the first primary difference
    // decides (nothing set aside before it), the first case difference is kept
    let ic = flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0;
    let mut case = Ordering::Equal;
    let n = a.len().min(b.len());
    for i in 0..n {
        let (cx, cy) = (CLASS[a[i] as usize & 0x7f], CLASS[b[i] as usize & 0x7f]);
        if (cx | cy) & aside != 0 {
            return compare_general(a, b, flags);
        }
        if cx & 0x7f != cy & 0x7f {
            return (cx & 0x7f).cmp(&(cy & 0x7f));
        }
        if case == Ordering::Equal && !ic {
            case = (cx & C_UPPER).cmp(&(cy & C_UPPER));
        }
    }
    let tail = if a.len() > n { &a[n..] } else { &b[n..] };
    if tail.iter().any(|&c| CLASS[c as usize & 0x7f] & aside != 0) {
        return compare_general(a, b, flags);
    }
    a.len().cmp(&b.len()).then(case)
}

/// [`compare`] with characters set aside (word-sort specials) or dropped (symbols).
fn compare_general(a: &[u8], b: &[u8], flags: u32) -> Ordering {
    let ic = flags & (NORM_IGNORECASE | LINGUISTIC_IGNORECASE) != 0;
    let strsort = flags & SORT_STRINGSORT != 0;
    let nosym = flags & NORM_IGNORESYMBOLS != 0;
    // 0: dropped, 1: special, 2: primary
    let class = |c: u8| -> u8 {
        if nosym && symbol(c) {
            0
        } else if !strsort && special(c) {
            1
        } else {
            2
        }
    };
    // level 1: the primary weights
    let mut pa = a.iter().copied().filter(|&c| class(c) == 2);
    let mut pb = b.iter().copied().filter(|&c| class(c) == 2);
    loop {
        match (pa.next(), pb.next()) {
            (None, None) => break,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match primary(x).cmp(&primary(y)) {
                Ordering::Equal => {}
                o => return o,
            },
        }
    }
    // level 3: the case of the (same number of) primary characters: lower before upper
    if !ic {
        let ca = a.iter().copied().filter(|&c| class(c) == 2);
        let cb = b.iter().copied().filter(|&c| class(c) == 2);
        for (x, y) in ca.zip(cb) {
            match x.is_ascii_uppercase().cmp(&y.is_ascii_uppercase()) {
                Ordering::Equal => {}
                o => return o,
            }
        }
    }
    // level 4: the special characters as (position, weight), an earlier position greater
    let sa = a
        .iter()
        .enumerate()
        .filter(|&(_, &c)| class(c) == 1)
        .map(|(i, &c)| (i, RANK[c as usize]));
    let sb = b
        .iter()
        .enumerate()
        .filter(|&(_, &c)| class(c) == 1)
        .map(|(i, &c)| (i, RANK[c as usize]));
    let (mut sa, mut sb) = (sa, sb);
    loop {
        match (sa.next(), sb.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some((i, x)), Some((j, y))) => match j.cmp(&i).then(x.cmp(&y)) {
                Ordering::Equal => {}
                o => return o,
            },
        }
    }
}

/// A guest string loaded for [`compare`]: bytes 0x01-0x7f, at most [`MAX_CHARS`].
pub struct Buf {
    b: [std::mem::MaybeUninit<u8>; MAX_CHARS],
    n: usize,
}

impl Buf {
    pub fn new() -> Buf {
        Buf {
            b: [std::mem::MaybeUninit::uninit(); MAX_CHARS],
            n: 0,
        }
    }

    pub fn get(&self) -> &[u8] {
        // SAFETY: the first `n` bytes were written by `load`.
        unsafe { std::slice::from_raw_parts(self.b.as_ptr() as *const u8, self.n) }
    }

    /// Load `count` characters (negative: up to the NUL) of the narrow (`wide` false) or
    /// UTF-16 string at `p`; false (decline) for anything [`compare`] does not serve.
    pub fn load(&mut self, p: u32, count: i32, wide: bool) -> bool {
        if p < MIN_PTR {
            return false;
        }
        let max = if count < 0 {
            MAX_CHARS + 1
        } else {
            count as usize
        };
        if max > MAX_CHARS + 1 {
            return false;
        }
        let mut n = 0usize;
        while n < max {
            let c = if wide {
                rd16(p.wrapping_add(2 * n as u32)) as u32
            } else {
                rd8(p.wrapping_add(n as u32)) as u32
            };
            if c == 0 {
                if count < 0 {
                    break;
                }
                // an embedded NUL inside an explicit count is compared by Wine's code
                return false;
            }
            if c >= 0x80 || n == MAX_CHARS {
                return false;
            }
            self.b[n] = std::mem::MaybeUninit::new(c as u8);
            n += 1;
        }
        self.n = n;
        true
    }
}

impl Default for Buf {
    fn default() -> Self {
        Self::new()
    }
}

/// The locales whose default sort orders ASCII as [`RANK`] does, each one compared with the
/// engine's x86 code over the random corpora (and known to have no ASCII contractions or
/// exceptions): English, German, French, Italian, Dutch, Portuguese and Spanish (modern sort;
/// the traditional sort 0x040a treats "ch" and "ll" as letters). Exact LCIDs only: an unknown
/// one fails in Wine's code (ERROR_INVALID_PARAMETER), and a sort id other than the default
/// (bits 16-19, e.g. German phone book) is not served.
const LCIDS: [(u32, &[u8]); 20] = [
    (0x0409, b"en-us"),
    (0x0809, b"en-gb"),
    (0x0c09, b"en-au"),
    (0x1009, b"en-ca"),
    (0x1409, b"en-nz"),
    (0x0407, b"de-de"),
    (0x0807, b"de-ch"),
    (0x0c07, b"de-at"),
    (0x040c, b"fr-fr"),
    (0x080c, b"fr-be"),
    (0x0c0c, b"fr-ca"),
    (0x0410, b"it-it"),
    (0x0810, b"it-ch"),
    (0x0413, b"nl-nl"),
    (0x0813, b"nl-be"),
    (0x0416, b"pt-br"),
    (0x0816, b"pt-pt"),
    (0x0c0a, b"es-es"),
    (0x080a, b"es-mx"),
    (0x2c0a, b"es-ar"),
];

fn lang_ok(lcid: u32) -> bool {
    LCIDS.iter().any(|&(l, _)| l == lcid)
}

/// The user's and the system's default locale (0: unknown; [`set_defaults`]).
static USER_LCID: AtomicU32 = AtomicU32::new(0);
static SYSTEM_LCID: AtomicU32 = AtomicU32::new(0);

/// Record the process's default locales (the unix `NtQueryDefaultLocale`'s answers).
pub fn set_defaults(user: u32, system: u32) {
    USER_LCID.store(user, AO::Relaxed);
    SYSTEM_LCID.store(system, AO::Relaxed);
}

/// Is `lcid` a locale whose comparison [`compare`] reproduces? `LOCALE_INVARIANT`, an
/// accepted language, or the user's (`LOCALE_NEUTRAL`, `LOCALE_USER_DEFAULT`) / the system's
/// (`LOCALE_SYSTEM_DEFAULT`) default when that is one.
pub fn locale_ok(lcid: u32) -> bool {
    match lcid {
        0x7f => true,
        0 | 0x400 => lang_ok(USER_LCID.load(AO::Relaxed)),
        0x800 => lang_ok(SYSTEM_LCID.load(AO::Relaxed)),
        _ => lang_ok(lcid),
    }
}

/// The locale names `CompareStringEx` serves: NULL (the user's default), "" (invariant), or
/// "ll-CC" of an accepted language (no sort suffix).
pub fn locale_name_ok(p: u32) -> bool {
    if p == 0 {
        return locale_ok(0x400);
    }
    if p < MIN_PTR {
        return false;
    }
    let mut s = [0u8; 8];
    let mut n = 0;
    loop {
        let c = rd16(p.wrapping_add(2 * n as u32));
        if c == 0 {
            break;
        }
        if c >= 0x80 || n == s.len() {
            return false;
        }
        s[n] = (c as u8).to_ascii_lowercase();
        n += 1;
    }
    let s = &s[..n];
    if s.is_empty() {
        return true;
    }
    // a name of [`LCIDS`] (any case), or neutral English (observed alike); no script, no sort
    s == b"en" || LCIDS.iter().any(|&(_, n)| n == s)
}

#[inline]
fn result(o: Ordering) -> u32 {
    match o {
        Ordering::Less => 1,
        Ordering::Equal => 2,
        Ordering::Greater => 3,
    }
}

/// `CompareStringA`/`CompareStringW(lcid, flags, s1, n1, s2, n2)`: 1, 2 or 3.
pub fn compare_string(
    lcid: u32,
    flags: u32,
    s1: u32,
    n1: u32,
    s2: u32,
    n2: u32,
    wide: bool,
) -> Option<u32> {
    if flags & !FLAGS_OK != 0 || !locale_ok(lcid) {
        return None;
    }
    let (mut a, mut b) = (Buf::new(), Buf::new());
    if !a.load(s1, n1 as i32, wide) || !b.load(s2, n2 as i32, wide) {
        return None;
    }
    Some(result(compare(a.get(), b.get(), flags)))
}

/// `CompareStringEx(locale, flags, s1, n1, s2, n2, version, reserved, lparam)`.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the nine-argument Win32 API"
)]
pub fn compare_string_ex(
    locale: u32,
    flags: u32,
    s1: u32,
    n1: u32,
    s2: u32,
    n2: u32,
    version: u32,
    reserved: u32,
    lparam: u32,
) -> Option<u32> {
    if version != 0
        || reserved != 0
        || lparam != 0
        || flags & !FLAGS_OK != 0
        || !locale_name_ok(locale)
    {
        return None;
    }
    let (mut a, mut b) = (Buf::new(), Buf::new());
    if !a.load(s1, n1 as i32, true) || !b.load(s2, n2 as i32, true) {
        return None;
    }
    Some(result(compare(a.get(), b.get(), flags)))
}

/// `CurrentLocale` in the 32-bit TEB.
pub const TEB_CURRENT_LOCALE: u32 = 0xc4;

/// `lstrcmp(i)A/W(s1, s2)` on the thread whose 32-bit TEB is `teb`: -1, 0 or 1
/// (`CompareString(<thread locale>, ...) - 2`). NULL strings decline (Wine's code orders them),
/// and so does a thread locale outside [`LCIDS`] (0 included).
pub fn lstrcmp(teb: u32, s1: u32, s2: u32, ignore_case: bool, wide: bool) -> Option<u32> {
    if teb < MIN_PTR {
        return None;
    }
    let lcid = rd32(teb.wrapping_add(TEB_CURRENT_LOCALE));
    if !lang_ok(lcid) {
        return None;
    }
    let flags = if ignore_case { NORM_IGNORECASE } else { 0 };
    compare_string(lcid, flags, s1, u32::MAX, s2, u32::MAX, wide).map(|r| r.wrapping_sub(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Observed results of the engine's x86 `CompareStringW` with bindings off (lines
    /// "r <lcid> <flags> <s1 hex> <s2 hex> <result>"; cmpobs.c in the lane tools).
    const VECTORS: &str = include_str!("../tests/data/nls_vectors.txt");

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn observed_vectors() {
        let mut n = 0;
        for l in VECTORS.lines() {
            let f: Vec<&str> = l.split(' ').collect();
            let flags = u32::from_str_radix(f[2], 16).unwrap();
            let (a, b) = (hex(f[3]), hex(f[4]));
            let want: u32 = f[5].parse().unwrap();
            assert_eq!(result(compare(&a, &b, flags)), want, "{l}");
            n += 1;
        }
        assert!(n > 1000);
    }

    #[test]
    fn one_pass_matches_the_general_comparison() {
        let mut x = 0x2545_f491u32;
        let mut rnd = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        let alpha = b"aAbBzZ09-' _.~\x01\x1f\x7f\t";
        for _ in 0..200_000 {
            let mut s = [Vec::new(), Vec::new()];
            for v in s.iter_mut() {
                for _ in 0..rnd() % 7 {
                    v.push(if rnd() % 4 == 0 {
                        alpha[rnd() as usize % alpha.len()]
                    } else {
                        b"aAbB"[rnd() as usize % 4]
                    });
                }
            }
            for f in [0, 1, 4, 5, 0x10, 0x1000, 0x1001, 0x1004] {
                assert_eq!(
                    compare(&s[0], &s[1], f),
                    compare_general(&s[0], &s[1], f),
                    "{:?} {:?} {f:#x}",
                    s[0],
                    s[1]
                );
            }
        }
    }

    #[test]
    fn single_characters_follow_the_observed_order() {
        // the order of 0x01..0x7f with bindings off (case sensitive): a total order
        let mut v: Vec<u8> = (1..128).collect();
        v.sort_by(|&x, &y| compare(&[x], &[y], 0));
        let ranks: Vec<u8> = v.iter().map(|&c| RANK[c as usize]).collect();
        assert!(ranks.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(compare(b"a", b"A", 0), Ordering::Less);
        assert_eq!(compare(b"a", b"A", NORM_IGNORECASE), Ordering::Equal);
        assert_eq!(compare(b"co-op", b"coop", 0), Ordering::Greater);
        assert_eq!(compare(b"co-op", b"coop", SORT_STRINGSORT), Ordering::Less);
        assert_eq!(compare(b"a-b", b"ab-", 0), Ordering::Greater);
        assert_eq!(compare(b"a!b", b"ab", NORM_IGNORESYMBOLS), Ordering::Equal);
    }

    /// The tests that set the process's default locales run one at a time.
    static DEFAULTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn locales() {
        let _g = DEFAULTS.lock().unwrap_or_else(|e| e.into_inner());
        set_defaults(0x409, 0x409);
        assert!(locale_ok(0x400) && locale_ok(0x800) && locale_ok(0) && locale_ok(0x7f));
        assert!(locale_ok(0x407) && locale_ok(0xc0a) && locale_ok(0x816));
        assert!(!locale_ok(0x40a) && !locale_ok(0x406) && !locale_ok(0x40407) && !locale_ok(0x41f));
        assert!(!locale_ok(0x0c00) && !locale_ok(0x0007));
        // well-formed but unknown LCIDs
        assert!(!locale_ok(0x7c09) && !locale_ok(0x1807) && !locale_ok(0xfc0c));
        set_defaults(0x406, 0x409);
        assert!(!locale_ok(0x400) && locale_ok(0x800));
        set_defaults(0, 0);
        assert!(!locale_ok(0x400));
    }

    #[test]
    fn strings_from_guest_memory() {
        let _g = DEFAULTS.lock().unwrap_or_else(|e| e.into_inner());
        crate::guest::test_base();
        // SAFETY: test_base maps the test guest window; the strings are written well inside it
        let put = |a: u32, b: &[u8]| unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr(), crate::guest::gp(a), b.len())
        };
        put(0x20000, b"Tree\0");
        put(0x20010, b"tree\0");
        put(0x20020, b"a\0b\0");
        put(0x20030, b"\xe4\0");
        set_defaults(0x409, 0x409);
        assert_eq!(
            compare_string(0x400, 1, 0x20000, u32::MAX, 0x20010, u32::MAX, false),
            Some(2)
        );
        assert_eq!(
            compare_string(0x400, 0, 0x20000, u32::MAX, 0x20010, u32::MAX, false),
            Some(3)
        );
        assert_eq!(
            compare_string(0x400, 0, 0x20000, 2, 0x20010, 2, false),
            Some(3)
        );
        // an embedded NUL with an explicit count, a non-ASCII byte, NULL, unknown flags
        assert_eq!(
            compare_string(0x400, 0, 0x20020, 3, 0x20010, 3, false),
            None
        );
        assert_eq!(
            compare_string(0x400, 0, 0x20030, u32::MAX, 0x20010, u32::MAX, false),
            None
        );
        assert_eq!(
            compare_string(0x400, 0, 0, u32::MAX, 0x20010, u32::MAX, false),
            None
        );
        assert_eq!(
            compare_string(0x400, 8, 0x20000, u32::MAX, 0x20010, u32::MAX, false),
            None
        );
        // a TEB whose CurrentLocale is en-US, then Danish (declines), then 0 (declines)
        let teb = 0x22000;
        put(teb + TEB_CURRENT_LOCALE, &0x409u32.to_le_bytes());
        assert_eq!(lstrcmp(teb, 0x20000, 0x20010, true, false), Some(0));
        assert_eq!(lstrcmp(teb, 0x20010, 0x20000, false, false), Some(u32::MAX));
        put(teb + TEB_CURRENT_LOCALE, &0x406u32.to_le_bytes());
        assert_eq!(lstrcmp(teb, 0x20000, 0x20010, true, false), None);
        put(teb + TEB_CURRENT_LOCALE, &0u32.to_le_bytes());
        assert_eq!(lstrcmp(teb, 0x20000, 0x20010, true, false), None);
        // wide: "ab" / "AB"
        put(0x20040, &[b'a', 0, b'b', 0, 0, 0]);
        put(0x20050, &[b'A', 0, b'B', 0, 0, 0]);
        put(
            0x20060,
            &[b'e', 0, b'n', 0, b'-', 0, b'U', 0, b'S', 0, 0, 0],
        );
        put(
            0x20070,
            &[b'd', 0, b'a', 0, b'-', 0, b'D', 0, b'K', 0, 0, 0],
        );
        assert_eq!(
            compare_string(0x409, 0, 0x20040, u32::MAX, 0x20050, u32::MAX, true),
            Some(1)
        );
        assert_eq!(
            compare_string_ex(0x20060, 1, 0x20040, 2, 0x20050, 2, 0, 0, 0),
            Some(2)
        );
        assert_eq!(
            compare_string_ex(0x20070, 1, 0x20040, 2, 0x20050, 2, 0, 0, 0),
            None
        );
        assert_eq!(
            compare_string_ex(0, 1, 0x20040, 2, 0x20050, 2, 0, 0, 0),
            Some(2)
        );
        assert_eq!(
            compare_string_ex(0x20060, 1, 0x20040, 2, 0x20050, 2, 0, 0, 1),
            None
        );
        put(
            0x20080,
            &[b'e', 0, b'n', 0, b'-', 0, b'Z', 0, b'Z', 0, 0, 0],
        );
        assert_eq!(
            compare_string_ex(0x20080, 1, 0x20040, 2, 0x20050, 2, 0, 0, 0),
            None
        );
        // MAX_CHARS: 1024 characters served, 1025 declined (NUL-terminated or counted), a
        // NUL inside a count of 1025 declined, a count of 0 is the empty string
        let long = 0x21000;
        put(long, &[b'a'; MAX_CHARS + 1]);
        put(long + MAX_CHARS as u32 + 1, &[0]);
        let n = MAX_CHARS as u32;
        assert_eq!(compare_string(0x409, 0, long, n, long, n, false), Some(2));
        assert_eq!(compare_string(0x409, 0, long, n + 1, long, n, false), None);
        assert_eq!(
            compare_string(0x409, 0, long, u32::MAX, long, n, false),
            None
        );
        put(long + n, &[0]);
        assert_eq!(
            compare_string(0x409, 0, long, u32::MAX, long, n, false),
            Some(2)
        );
        assert_eq!(compare_string(0x409, 0, long, n + 1, long, n, false), None);
        assert_eq!(
            compare_string(0x409, 0, long, 0, 0x20010, 0, false),
            Some(2)
        );
    }

    #[test]
    fn text_outside_ascii_declines_to_wine() {
        let _g = DEFAULTS.lock().unwrap_or_else(|e| e.into_inner());
        crate::guest::test_base();
        // SAFETY: test_base maps the test guest window; the strings are written well inside it
        let put = |a: u32, b: &[u16]| unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr() as *const u8, crate::guest::gp(a), 2 * b.len())
        };
        // SAFETY: test_base maps the test guest window; the TEB slot lies inside it
        let set_teb_locale = |teb: u32, lcid: u32| unsafe {
            std::ptr::copy_nonoverlapping(
                lcid.to_le_bytes().as_ptr(),
                crate::guest::gp(teb + TEB_CURRENT_LOCALE),
                4,
            )
        };
        put(0x24000, &[0xe9, 0]); // "é"
        put(0x24010, &[u16::from(b'f'), 0]);
        put(0x24020, &[u16::from(b'a'), 0xe4, 0]); // "aä"
        put(0x24030, &[u16::from(b'a'), u16::from(b'z'), 0]);
        put(
            0x24040,
            &[
                u16::from(b'd'),
                u16::from(b'a'),
                u16::from(b'-'),
                u16::from(b'D'),
                u16::from(b'K'),
                0,
            ],
        );
        put(
            0x24050,
            &[
                u16::from(b'e'),
                u16::from(b'n'),
                u16::from(b'-'),
                u16::from(b'U'),
                u16::from(b'S'),
                0,
            ],
        );
        put(0x24060, &[0xc9, 0]); // "É"
        put(0x24070, &[u16::from(b'a'), 0, u16::from(b'b'), 0]);
        put(0x24080, &[u16::from(b'A'), u16::from(b'b'), 0]); // "Ab"
        put(0x24090, &[u16::from(b'a'), u16::from(b'B'), 0]); // "aB"
        put(0x240a0, &[u16::from(b'a'), u16::from(b'c'), 0]); // "ac"
        set_defaults(0x409, 0x409);
        let teb = 0x26000;
        set_teb_locale(teb, 0x406);
        let declined = [
            compare_string(0x409, 0, 0x24000, u32::MAX, 0x24010, u32::MAX, true),
            compare_string(0x400, 0, 0x24000, 1, 0x24010, 1, true),
            compare_string(0x406, 0, 0x24020, u32::MAX, 0x24030, u32::MAX, true),
            compare_string(0x409, 0, 0x24020, u32::MAX, 0x24030, u32::MAX, true),
            compare_string_ex(0x24040, 0, 0x24020, u32::MAX, 0x24030, u32::MAX, 0, 0, 0),
            compare_string_ex(0x24050, 0, 0x24020, u32::MAX, 0x24030, u32::MAX, 0, 0, 0),
            compare_string_ex(0, 0, 0x24000, u32::MAX, 0x24010, u32::MAX, 0, 0, 0),
            lstrcmp(teb, 0x24020, 0x24030, false, true),
            lstrcmp(teb, 0x24020, 0x24030, true, true),
            // mixed-case accented pairs (É/é) with NORM_IGNORECASE also decline to Wine
            compare_string(
                0x409,
                NORM_IGNORECASE,
                0x24060,
                u32::MAX,
                0x24000,
                u32::MAX,
                true,
            ),
            compare_string(
                0x406,
                NORM_IGNORECASE,
                0x24060,
                u32::MAX,
                0x24000,
                u32::MAX,
                true,
            ),
            compare_string_ex(
                0x24050,
                NORM_IGNORECASE,
                0x24060,
                u32::MAX,
                0x24000,
                u32::MAX,
                0,
                0,
                0,
            ),
            compare_string_ex(
                0x24040,
                NORM_IGNORECASE,
                0x24060,
                u32::MAX,
                0x24000,
                u32::MAX,
                0,
                0,
                0,
            ),
            lstrcmp(teb, 0x24060, 0x24000, true, true),
        ];
        assert_eq!(declined, [None; 14]);
        // English thread locale still declines non-ASCII in lstrcmpW / lstrcmpiW
        set_teb_locale(teb, 0x409);
        assert_eq!(lstrcmp(teb, 0x24020, 0x24030, false, true), None);
        assert_eq!(lstrcmp(teb, 0x24020, 0x24030, true, true), None);
        assert_eq!(lstrcmp(teb, 0x24060, 0x24000, false, true), None);
        assert_eq!(lstrcmp(teb, 0x24060, 0x24000, true, true), None);
        // ASCII mixed-case pairs through the same wide entry points stay served
        assert_eq!(
            compare_string(0x409, 0, 0x24090, u32::MAX, 0x24080, u32::MAX, true),
            Some(1)
        );
        assert_eq!(
            compare_string(
                0x409,
                NORM_IGNORECASE,
                0x24080,
                u32::MAX,
                0x24090,
                u32::MAX,
                true,
            ),
            Some(2)
        );
        assert_eq!(
            compare_string(0x409, 0, 0x24080, u32::MAX, 0x24090, u32::MAX, true),
            Some(3)
        );
        assert_eq!(
            compare_string_ex(0x24050, 0, 0x24090, u32::MAX, 0x24080, u32::MAX, 0, 0, 0),
            Some(1)
        );
        assert_eq!(
            compare_string_ex(
                0x24050,
                NORM_IGNORECASE,
                0x24080,
                u32::MAX,
                0x24090,
                u32::MAX,
                0,
                0,
                0,
            ),
            Some(2)
        );
        assert_eq!(
            compare_string_ex(0x24050, 0, 0x24080, u32::MAX, 0x24090, u32::MAX, 0, 0, 0),
            Some(3)
        );
        assert_eq!(
            compare_string_ex(0, NORM_IGNORECASE, 0x24080, 2, 0x24090, 2, 0, 0, 0),
            Some(2)
        );
        assert_eq!(lstrcmp(teb, 0x24090, 0x24080, false, true), Some(u32::MAX));
        assert_eq!(lstrcmp(teb, 0x24080, 0x24080, false, true), Some(0));
        assert_eq!(lstrcmp(teb, 0x24080, 0x24090, false, true), Some(1));
        assert_eq!(lstrcmp(teb, 0x24080, 0x240a0, true, true), Some(u32::MAX));
        assert_eq!(lstrcmp(teb, 0x24080, 0x24090, true, true), Some(0));
        assert_eq!(lstrcmp(teb, 0x240a0, 0x24080, true, true), Some(1));
        // still declined: narrow text, NULL, an embedded NUL in a count, unknown flags,
        // version information, an unknown default locale, a thread locale of 0
        assert_eq!(
            compare_string(0x409, 0, 0x24000, u32::MAX, 0x24010, u32::MAX, false),
            None
        );
        assert_eq!(
            compare_string(0x409, 0, 0, u32::MAX, 0x24010, u32::MAX, true),
            None
        );
        assert_eq!(compare_string(0x409, 0, 0x24070, 3, 0x24070, 3, true), None);
        assert_eq!(
            compare_string(0x409, 0x8, 0x24000, u32::MAX, 0x24010, u32::MAX, true),
            None
        );
        assert_eq!(
            compare_string_ex(0x24050, 0, 0x24000, u32::MAX, 0x24010, u32::MAX, 1, 0, 0),
            None
        );
        set_defaults(0, 0);
        assert_eq!(
            compare_string(0x400, 0, 0x24000, u32::MAX, 0x24010, u32::MAX, true),
            None
        );
        set_teb_locale(teb, 0);
        assert_eq!(lstrcmp(teb, 0x24020, 0x24030, false, true), None);
    }
}
