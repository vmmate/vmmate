// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! scanf over strings (docs/designs/crt-complete.md): ucrtbase's
//! `__stdio_common_vsscanf` / `__stdio_common_vswscanf` and msvcrt.dll's `sscanf`, `swscanf`,
//! `_snscanf`, `_snwscanf`, `sscanf_s`, `swscanf_s` (and their `_l` forms), ported from Wine
//! 11.0's dlls/msvcrt/scanf.h step for step (the `STRING` / `STRING_LEN` instances; msvcrt.dll is
//! `_MSVCR_VER` 0, ucrtbase 140), so the return value, every store, `%n` and Wine's quirks are
//! Wine's:
//!
//! - a NUL, or the `len`-th unit of a bounded input, ends the input (`_EOF_`); an empty input
//!   returns EOF (also from msvcrt.dll's `swscanf`, where Windows returns 0);
//! - `%p` skips no "0x"; integers wrap modulo 2^64 and are stored truncated; `%hhd` stores a
//!   char in ucrtbase, an int in msvcrt.dll; `I` alone, `z` and `j` are 64-bit; `t` is no prefix;
//! - floats use Wine's `fpnum_parse` on the stream (module `float`): a parse that backs up
//!   more than one character fails the field, and before the first assignment the whole call (EOF:
//!   "1e+" returns -1); a field cut by its width leaves the input at its end for the rest of
//!   the format; infinity, nan and hexadecimal only in ucrtbase;
//! - `%s` and `%c` copy units without conversion (narrow to wide zero-extends, wide to narrow
//!   truncates: Wine's FIXME); `%[a-z]` and `%[z-a]` are the same set; a narrow set member is a
//!   signed `char`, so a byte above 0x7f in a set (or a range touching one) adds nothing
//!   (Wine 11.0; 11.18 reads them unsigned);
//! - `%` before a character with no meaning matches that character; a whitespace character
//!   in the format skips any white space (`isspace` of the thread locale: the face passes
//!   whether its LC_CTYPE is "C"; `iswspace` is the fixed Unicode set);
//! - the secure forms read an `unsigned` size after each `%s`, `%c` and `%[` pointer and
//!   return the count so far, with the buffer emptied, when it runs out.
//!
//! The legacy option bits change nothing (Wine's scanf.c ignores them with a FIXME).
//!
//! Declined (None, nothing stored): a NULL input or format; a format that ends inside a
//! conversion or leaves a `%[` open (Wine reads past the format's NUL); a narrow byte above 0x7f
//! that reaches a white-space test outside the "C" LC_CTYPE (the locale's ctype table decides
//! it); a secure form's `%s`, `%c` or `%[` with a buffer size of 0 (Wine writes one unit, native
//! UCRT calls the handler without writing). Inputs that can reach either are run once without
//! stores first.

mod float;

use crate::fmt::Unit;
use core::ffi::c_void;

/// `_CRT_INTERNAL_SCANF_SECURECRT`
pub const SECURECRT: u64 = 1;
/// `_CRT_INTERNAL_SCANF_LEGACY_WIDE_SPECIFIERS`
pub const LEGACY_WIDE_SPECIFIERS: u64 = 2;
/// `_CRT_INTERNAL_SCANF_LEGACY_MSVCRT_COMPATIBILITY`
pub const LEGACY_MSVCRT_COMPATIBILITY: u64 = 4;

/// One call's dialect and locale.
#[derive(Clone, Copy, Debug)]
pub struct ScanOpts {
    /// ucrtbase (`_MSVCR_VER` 140), else msvcrt.dll (0)
    pub ucrt: bool,
    /// the `_s` forms (`SECURECRT`)
    pub secure: bool,
    /// `LEGACY_WIDE_SPECIFIERS` (no effect: Wine ignores it)
    pub legacy_wide: bool,
    /// `LEGACY_MSVCRT_COMPATIBILITY` (no effect: Wine ignores it)
    pub legacy_msvcrt: bool,
    /// the decimal point of the call's locale (its `_locale_t`, else the thread's), ASCII
    pub dp: u8,
    /// the thread locale's LC_CTYPE is "C" (narrow `isspace` is false above 0x7f)
    pub c_ctype: bool,
}

impl ScanOpts {
    /// ucrtbase's `__stdio_common_vs[w]scanf` `options`.
    pub fn ucrtbase(options: u64, dp: u8, c_ctype: bool) -> Self {
        ScanOpts {
            ucrt: true,
            secure: options & SECURECRT != 0,
            legacy_wide: options & LEGACY_WIDE_SPECIFIERS != 0,
            legacy_msvcrt: options & LEGACY_MSVCRT_COMPATIBILITY != 0,
            dp,
            c_ctype,
        }
    }

    /// msvcrt.dll's `[_sn][w]scanf` (`secure`: the `_s` forms).
    pub fn msvcrt(secure: bool, dp: u8, c_ctype: bool) -> Self {
        ScanOpts {
            ucrt: false,
            secure,
            legacy_wide: false,
            legacy_msvcrt: false,
            dp,
            c_ctype,
        }
    }
}

/// The input stream of scanf.h's `_GETC_`, and the switches of one run.
struct Scan<C> {
    s: *const C,
    file: usize,
    len: usize,
    consumed: i32,
    o: ScanOpts,
    dry: bool,
}

/// `v` as the unit type holds it (`(_CHAR_)` / `(wchar_t)`).
#[inline]
fn trunc<C: Unit>(v: i32) -> u32 {
    if C::WIDE {
        u32::from(v as u16)
    } else {
        u32::from(v as u8)
    }
}

/// `iswspace`: `MSVCRT__pwctype` below 0x100 (0x85 only from `_MSVCR_VER` 140), above it
/// `GetStringTypeW`'s C1_SPACE (Unicode Zs, Zl, Zp; every BMP unit checked under Wine 9).
#[inline]
fn iswspace(c: u32, ucrt: bool) -> bool {
    match c {
        0x09..=0x0d
        | 0x20
        | 0xa0
        | 0x1680
        | 0x2000..=0x200a
        | 0x2028
        | 0x2029
        | 0x202f
        | 0x205f
        | 0x3000 => true,
        0x85 => ucrt,
        _ => false,
    }
}

/// `char2digit` / `wchar2digit` (a narrow argument is a `char`).
#[inline]
fn digit<C: Unit>(nch: i32, base: u32) -> Option<u32> {
    let c = trunc::<C>(nch);
    let d = match c {
        0x30..=0x39 => c - 0x30,
        0x41..=0x5a => c - 0x41 + 10,
        0x61..=0x7a => c - 0x61 + 10,
        _ => return None,
    };
    (d < base).then_some(d)
}

impl<C: Unit> Scan<C> {
    /// `_GETC_`: the unit (narrow: `unsigned char`), 0 (`_EOF_`) at a NUL or past `len`.
    #[inline]
    unsafe fn getc(&mut self) -> i32 {
        self.consumed = self.consumed.wrapping_add(1);
        if self.consumed as isize as usize > self.len {
            return 0;
        }
        // SAFETY: the caller's input: below its length and not past its NUL (no path reads on
        // after a 0).
        let c = unsafe { *self.s.add(self.file) };
        self.file += 1;
        c.code() as i32
    }

    /// `_ISSPACE_(*format)`: a narrow format character is a signed `char` (above 0x7f
    /// negative, never a space).
    #[inline]
    fn fmt_space(&self, c: u32) -> bool {
        if C::WIDE {
            iswspace(c, self.o.ucrt)
        } else {
            matches!(c, 0x09..=0x0d | 0x20)
        }
    }

    /// `_ISSPACE_(nch)`: a narrow `nch` is a byte, or after a float a sign-extended `char`
    /// (negative: never a space, `_isctype_l`); None where the locale's table decides.
    #[inline]
    fn space(&self, nch: i32) -> Option<bool> {
        if C::WIDE {
            return Some(iswspace(u32::from(nch as u16), self.o.ucrt));
        }
        match nch {
            0x09..=0x0d | 0x20 => Some(true),
            0x80..=0xff if !self.o.c_ctype => None,
            _ => Some(false),
        }
    }

    #[inline]
    unsafe fn put<T>(&self, p: u64, v: T) {
        if !self.dry {
            // SAFETY: the caller's argument for this conversion.
            unsafe { (p as *mut T).write_unaligned(v) };
        }
    }

    /// Unit `i` of the caller's buffer `p` gets `v` truncated to `U`.
    #[inline]
    unsafe fn put_unit<U: Unit>(&self, p: u64, i: usize, v: i32) {
        // SAFETY: as put.
        unsafe {
            self.put(
                (p as *mut U).wrapping_add(i) as u64,
                U::trunc(v as u32 as u64),
            )
        };
    }
}

/// The format's walk, which does not depend on the input: false where Wine would read past
/// the format's NUL (a conversion cut short, an unterminated `%[`).
unsafe fn format_ok<C: Unit>(fmt: *const C) -> bool {
    // SAFETY: the caller's NUL-terminated format; every read is at or before its NUL.
    let f = |i: usize| unsafe { *fmt.add(i) }.code();
    let mut i = 0;
    while f(i) != 0 {
        if f(i) != u32::from(b'%') {
            i += 1;
            continue;
        }
        i += 1;
        if f(i) == u32::from(b'*') {
            i += 1;
        }
        loop {
            while (0x30..=0x39).contains(&f(i)) {
                i += 1;
            }
            match f(i) {
                0x68 | 0x6a | 0x77 | 0x4c | 0x7a => {}
                0x6c => {
                    if f(i + 1) == 0x6c {
                        i += 1;
                    }
                }
                0x49 => {
                    if (f(i + 1) == 0x36 && f(i + 2) == 0x34)
                        || (f(i + 1) == 0x33 && f(i + 2) == 0x32)
                    {
                        i += 2;
                    }
                }
                _ => break,
            }
            i += 1;
        }
        match f(i) {
            0 => return false,
            0x5b => {
                i += 1;
                if f(i) == u32::from(b'^') {
                    i += 1;
                }
                if f(i) == u32::from(b']') {
                    i += 1;
                }
                while f(i) != 0 && f(i) != u32::from(b']') {
                    if f(i + 1) == u32::from(b'-') && f(i + 2) != 0 && f(i + 2) != u32::from(b']') {
                        i += 2;
                    }
                    i += 1;
                }
                if f(i) == 0 {
                    return false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    true
}

/// scanf.h's `_FUNCTION_` after [`format_ok`]: the return value, None when a white-space test
/// needs the locale's tables.
unsafe fn run<C: Unit>(sc: &mut Scan<C>, fmt: *const C, ap: *const c_void) -> Option<i32> {
    // SAFETY: (whole body) the caller's format (format_ok walked it), input and arguments.
    unsafe {
        let f = |i: usize| (*fmt.add(i)).code();
        let (ucrt, secure) = (sc.o.ucrt, sc.o.secure);
        let mut args = crate::fmt::Args::new(ap);
        let mut fi = 0usize;
        if f(0) == 0 {
            return Some(0);
        }
        let mut rd = 0i32;
        let mut nch = sc.getc();
        if nch == 0 {
            return Some(-1);
        }
        while f(fi) != 0 {
            if sc.fmt_space(f(fi)) {
                while nch != 0 && sc.space(nch)? {
                    nch = sc.getc();
                }
            } else if f(fi) == u32::from(b'%') {
                let mut st = 0i32;
                let mut suppress = false;
                let mut width = 0i32;
                let (mut h, mut l, mut big_l, mut w, mut i64p) = (0, false, false, false, false);
                fi += 1;
                if f(fi) == u32::from(b'*') {
                    fi += 1;
                    suppress = true;
                }
                loop {
                    while (0x30..=0x39).contains(&f(fi)) {
                        width = width.wrapping_mul(10).wrapping_add((f(fi) - 0x30) as i32);
                        fi += 1;
                    }
                    match f(fi) {
                        0x68 => h += 1,
                        0x6c => {
                            if f(fi + 1) == 0x6c {
                                i64p = true;
                                fi += 1;
                            }
                            l = true;
                        }
                        0x6a => i64p = true,
                        0x77 => w = true,
                        0x4c => big_l = true,
                        0x49 => {
                            if f(fi + 1) == 0x36 && f(fi + 2) == 0x34 {
                                i64p = true;
                                fi += 2;
                            } else if f(fi + 1) == 0x33 && f(fi + 2) == 0x32 {
                                fi += 2;
                            } else {
                                i64p = size_of::<usize>() == 8;
                            }
                        }
                        0x7a => i64p = size_of::<usize>() == 8,
                        _ => break,
                    }
                    fi += 1;
                }
                if width == 0 {
                    width = -1;
                }
                let ty = f(fi);
                let wide_dest = |upper: bool| {
                    if w || l {
                        true
                    } else if h != 0 {
                        false
                    } else {
                        C::WIDE != upper
                    }
                };
                match ty {
                    0x70 | 0x50 | 0x78 | 0x58 | 0x6f | 0x75 | 0x64 | 0x69 => 'number: {
                        let ptr = ty == 0x70 || ty == 0x50;
                        if ptr && size_of::<usize>() == 8 {
                            i64p = true;
                        }
                        let mut base = match ty {
                            0x6f => 8,
                            0x75 | 0x64 => 10,
                            0x69 => 0,
                            _ => 16,
                        };
                        let mut cur = 0u64;
                        let mut neg = false;
                        let mut seen = false;
                        while nch != 0 && sc.space(nch)? {
                            nch = sc.getc();
                        }
                        if nch == i32::from(b'-') || nch == i32::from(b'+') {
                            neg = nch == i32::from(b'-');
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                        }
                        if width != 0 && nch == i32::from(b'0') && !ptr {
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                            seen = true;
                            if width != 0 && (nch == i32::from(b'x') || nch == i32::from(b'X')) {
                                if base == 0 {
                                    base = 16;
                                }
                                if base == 16 {
                                    nch = sc.getc();
                                    if width > 0 {
                                        width -= 1;
                                    }
                                    seen = false;
                                }
                            } else if base == 0 {
                                base = 8;
                            }
                        }
                        if base == 0 {
                            base = 10;
                        }
                        while width != 0 && nch == i32::from(b'0') {
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                            seen = true;
                        }
                        while width != 0 && nch != 0 {
                            let Some(d) = digit::<C>(nch, base) else {
                                break;
                            };
                            cur = cur.wrapping_mul(u64::from(base)).wrapping_add(u64::from(d));
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                            seen = true;
                        }
                        if !seen {
                            break 'number;
                        }
                        st = 1;
                        if !suppress {
                            let v = if neg { cur.wrapping_neg() } else { cur };
                            let p = args.ptr() as u64;
                            if i64p {
                                sc.put(p, v);
                            } else if l {
                                sc.put(p, v as u32);
                            } else if h == 1 {
                                sc.put(p, v as u16);
                            } else if h == 2 && ucrt {
                                sc.put(p, v as u8);
                            } else {
                                sc.put(p, v as u32);
                            }
                        }
                    }
                    0x65 | 0x45 | 0x66 | 0x67 | 0x47 => 'float: {
                        while nch != 0 && sc.space(nch)? {
                            nch = sc.getc();
                        }
                        if nch == 0 {
                            break 'float;
                        }
                        let mut ctx = float::Stream {
                            s: sc.s,
                            file: sc.file,
                            length: width,
                            read: 0,
                            cur: 0,
                            unget: nch,
                            err: false,
                        };
                        let rem = sc
                            .len
                            .wrapping_sub(sc.consumed as isize as usize)
                            .wrapping_add(1);
                        if ctx.length as isize as usize > rem {
                            ctx.length = rem as i32;
                        }
                        let v = float::parse(&mut ctx, sc.o.dp, ucrt);
                        if rd == 0 && ctx.err {
                            return Some(-1);
                        }
                        if ctx.err || ctx.read == 0 {
                            break 'float;
                        }
                        sc.consumed = sc.consumed.wrapping_add(ctx.read);
                        sc.file = ctx.file;
                        nch = ctx.cur;
                        st = 1;
                        if !suppress {
                            let p = args.ptr() as u64;
                            if big_l || l {
                                sc.put(p, v);
                            } else {
                                sc.put(p, v as f32);
                            }
                        }
                    }
                    0x73 | 0x53 => {
                        let wd = wide_dest(ty == 0x53);
                        let beg = if suppress { 0 } else { args.ptr() as u64 };
                        let mut size = if secure && !suppress {
                            args.int() as u32
                        } else {
                            u32::MAX
                        };
                        if size == 0 {
                            return None;
                        }
                        let mut n = 0usize;
                        while nch != 0 && sc.space(nch)? {
                            nch = sc.getc();
                        }
                        while width != 0 && nch != 0 && !sc.space(nch)? {
                            if !suppress {
                                if wd {
                                    sc.put_unit::<u16>(beg, n, nch);
                                } else {
                                    sc.put_unit::<u8>(beg, n, nch);
                                }
                                n += 1;
                                if size > 1 {
                                    size -= 1;
                                } else {
                                    if wd {
                                        sc.put_unit::<u16>(beg, 0, 0);
                                    } else {
                                        sc.put_unit::<u8>(beg, 0, 0);
                                    }
                                    return Some(rd);
                                }
                            }
                            st += 1;
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                        }
                        if nch == 0 && rd == 0 && st == 0 && (!wd || ucrt) {
                            return Some(-1);
                        }
                        if st != 0 && !suppress {
                            if wd {
                                sc.put_unit::<u16>(beg, n, 0);
                            } else {
                                sc.put_unit::<u8>(beg, n, 0);
                            }
                        }
                    }
                    0x63 | 0x43 => {
                        let wd = wide_dest(ty == 0x43);
                        let beg = if suppress { 0 } else { args.ptr() as u64 };
                        let mut size = if secure && !suppress {
                            args.int() as u32
                        } else {
                            u32::MAX
                        };
                        if size == 0 {
                            return None;
                        }
                        let mut n = 0usize;
                        if width == -1 {
                            width = 1;
                        }
                        while width != 0 && nch != 0 {
                            if !suppress {
                                if size != 0 {
                                    size -= 1;
                                } else {
                                    if wd {
                                        sc.put_unit::<u16>(beg, 0, 0);
                                    } else {
                                        sc.put_unit::<u8>(beg, 0, 0);
                                    }
                                    return Some(rd);
                                }
                                if wd {
                                    sc.put_unit::<u16>(beg, n, nch);
                                } else {
                                    sc.put_unit::<u8>(beg, n, nch);
                                }
                                n += 1;
                            }
                            st += 1;
                            width = width.wrapping_sub(1);
                            nch = sc.getc();
                        }
                    }
                    0x6e => {
                        if !suppress {
                            let p = args.ptr() as u64;
                            sc.put(p, sc.consumed.wrapping_sub(1));
                        }
                        suppress = true;
                        st = 1;
                    }
                    0x5b => {
                        let beg = if suppress { 0 } else { args.ptr() as u64 };
                        let mut size = if secure && !suppress {
                            args.int() as u32
                        } else {
                            u32::MAX
                        };
                        if size == 0 {
                            return None;
                        }
                        let bits: u32 = if C::WIDE { 0x10000 } else { 0x100 };
                        let mut wide_mask;
                        let mut narrow_mask = [0u64; 4];
                        let mask: &mut [u64] = if C::WIDE {
                            wide_mask = [0u64; 1024];
                            &mut wide_mask
                        } else {
                            &mut narrow_mask
                        };
                        let mut set = |start: u32, count: u32| {
                            if count == 0 || start >= bits || count > bits - start {
                                return;
                            }
                            for c in start..start + count {
                                mask[(c / 64) as usize] |= 1 << (c % 64);
                            }
                        };
                        let member = |c: u32| {
                            if C::WIDE {
                                c as i32
                            } else {
                                i32::from(c as u8 as i8)
                            }
                        };
                        let mut invert = false;
                        fi += 1;
                        if f(fi) == u32::from(b'^') {
                            invert = true;
                            fi += 1;
                        }
                        if f(fi) == u32::from(b']') {
                            set(0x5d, 1);
                            fi += 1;
                        }
                        while f(fi) != 0 && f(fi) != u32::from(b']') {
                            if f(fi + 1) == u32::from(b'-')
                                && f(fi + 2) != 0
                                && f(fi + 2) != u32::from(b']')
                            {
                                let (a, b) = (member(f(fi)), member(f(fi + 2)));
                                if a < b {
                                    set(a as u32, (b - a + 1) as u32);
                                } else {
                                    set(b as u32, (a - b + 1) as u32);
                                }
                                fi += 2;
                            } else {
                                set(member(f(fi)) as u32, 1);
                            }
                            fi += 1;
                        }
                        let mut n = 0usize;
                        while width != 0 && nch != 0 {
                            let c = nch as u32;
                            let inside = c < bits;
                            let bit = inside && mask[(c / 64) as usize] & (1 << (c % 64)) != 0;
                            if !(if invert { inside && !bit } else { bit }) {
                                break;
                            }
                            if !suppress {
                                sc.put_unit::<C>(beg, n, nch);
                                n += 1;
                            }
                            st += 1;
                            nch = sc.getc();
                            if width > 0 {
                                width -= 1;
                            }
                            if size > 1 {
                                size -= 1;
                            } else {
                                if !suppress {
                                    sc.put_unit::<C>(beg, 0, 0);
                                }
                                return Some(rd);
                            }
                        }
                        if !suppress {
                            sc.put_unit::<C>(beg, n, 0);
                        }
                    }
                    _ => {
                        while nch != 0 && sc.space(nch)? {
                            nch = sc.getc();
                        }
                        if trunc::<C>(nch) == f(fi) {
                            suppress = true;
                            st = 1;
                            nch = sc.getc();
                        }
                    }
                }
                if st != 0 && !suppress {
                    rd += 1;
                } else if st == 0 {
                    break;
                }
            } else if trunc::<C>(nch) == f(fi) {
                nch = sc.getc();
            } else {
                break;
            }
            fi += 1;
        }
        Some(rd)
    }
}

/// scanf over `input` (`len`: `usize::MAX` for a NUL-terminated input, as msvcrt.dll's
/// unbounded forms and ucrtbase's `(size_t)-1`; otherwise at most `len` units) with the format
/// `fmt` and the `va_list` `args`. None: declined, nothing stored.
///
/// # Safety
/// The export's C contract: `input` readable up to its NUL or `len` units, `fmt`
/// NUL-terminated, `args` a `va_list` with an argument for every conversion.
pub unsafe fn vsscanf<C: Unit>(
    input: *const C,
    len: usize,
    fmt: *const C,
    args: *const c_void,
    opts: ScanOpts,
) -> Option<i32> {
    // SAFETY: the caller's format.
    if input.is_null() || fmt.is_null() || !unsafe { format_ok(fmt) } {
        return None;
    }
    let mut sc = Scan {
        s: input,
        file: 0,
        len,
        consumed: 0,
        o: opts,
        dry: false,
    };
    // SAFETY: the caller's input, up to its NUL or len.
    let high = || unsafe {
        (0..len)
            .map(|i| (*input.add(i)).code())
            .take_while(|&c| c != 0)
            .any(|c| c > 0x7f)
    };
    // a secure form with a buffer size of 0 is declined (Wine writes one unit there, native UCRT
    // calls the handler without writing): only a run can see the sizes, so one without stores goes
    // first when the format has a sized conversion
    // SAFETY: the caller's format (format_ok walked it to its NUL).
    let sized = || unsafe {
        (0..)
            .map(|i| (*fmt.add(i)).code())
            .take_while(|&c| c != 0)
            .any(|c| matches!(c, 0x73 | 0x53 | 0x63 | 0x43 | 0x5b))
    };
    if (!C::WIDE && !opts.c_ctype && high()) || (opts.secure && sized()) {
        sc.dry = true;
        // SAFETY: the caller's contract; a dry run stores nothing.
        unsafe { run(&mut sc, fmt, args)? };
        sc.dry = false;
        sc.file = 0;
        sc.consumed = 0;
    }
    // SAFETY: the caller's contract.
    unsafe { run(&mut sc, fmt, args) }
}

#[cfg(test)]
mod tests;
