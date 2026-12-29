//! N4: native CRT memory, string and formatting functions for i386 guests (msvcrt, the
//! msvcr* family, ucrtbase, ntdll; docs/designs/native-dlls.md section 4, bound by
//! [`crate::ndll`]).
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the C standard's definitions of `memcpy`, `memmove`, `memset`, `memcmp`, `memchr`,
//!   `strlen`, `strcmp`, `strncmp`, `strchr`, `strrchr`, `strcpy`, `strcat`;
//! - Microsoft Learn: "Format specification syntax: printf and wprintf functions" (flags
//!   `- + space # 0`, width and precision with `*`, the size prefixes `h l I I32 I64`, the types
//!   `d i u o x X c s p %`), `sprintf`, `_snprintf`/`_vsnprintf` (count semantics), and the
//!   observable results of each CRT DLL as a black box (`strcmp`/`memcmp` return -1/0/1;
//!   `strncmp` returns the byte difference in msvcrt.dll, msvcr80-100 and ntdll and -1/0/1
//!   elsewhere; `%p` prints 8 uppercase hex digits on i386).
//!
//! Wine's tests (msvcrt:string, msvcrt:printf, ucrtbase:string,
//! ucrtbase:printf, ntdll:string) and a differential corpus in the probe check this.
//!
//! **Decline.** Anything outside the well-defined subset returns None and Wine's x86 code runs:
//! pointers below [`MIN_PTR`] (so the access violation is Wine's, raised at an x86 instruction),
//! floating-point conversions, `%n`, wide strings and characters (`%S %C %Z %ls %lc %ws`), the
//! size prefixes whose meaning differs between CRT versions (`hh ll j z t L w`), `0` together
//! with a precision on integers, a NULL `%s`, `%p` with flags, width or precision, an output
//! that does not fit a `_snprintf` count. A host fault inside these functions is a decline too
//! (hook H3) as long as nothing was written, which is why formatting builds the whole result
//! before writing it.
//!
//! The bulk operations call the host C library (`memmove`, `memset`, `memcmp`, `memchr`,
//! `strlen`, `strchr`, ...), which on Apple silicon are NEON implementations that never read
//! across a page boundary they do not need.

use crate::guest::{MIN_PTR, gp, rd8, rd32};

#[inline(always)]
fn ok_ptr(p: u32) -> bool {
    p >= MIN_PTR
}

/// `[p, p+n)` is a plausible guest range (no wrap past 4 GiB, not in the first 64 KiB).
#[inline(always)]
fn ok_range(p: u32, n: u32) -> bool {
    p >= MIN_PTR && p.checked_add(n).is_some()
}

#[inline(always)]
fn c(p: u32) -> *const libc::c_char {
    gp(p) as *const libc::c_char
}

#[inline(always)]
fn sign(v: i32) -> u32 {
    v.signum() as u32
}

/// `memcpy` and `memmove` (Windows CRTs' `memcpy` tolerates overlap: memmove semantics).
#[inline]
pub fn memmove(d: u32, s: u32, n: u32) -> Option<u32> {
    if n == 0 {
        return Some(d);
    }
    if !ok_range(d, n) || !ok_range(s, n) {
        return None;
    }
    // SAFETY: guest ranges the caller handed the export.
    unsafe { std::ptr::copy(gp(s), gp(d), n as usize) };
    Some(d)
}

#[inline]
pub fn memset(d: u32, v: u32, n: u32) -> Option<u32> {
    if n == 0 {
        return Some(d);
    }
    if !ok_range(d, n) {
        return None;
    }
    // SAFETY: as memmove.
    unsafe { std::ptr::write_bytes(gp(d), v as u8, n as usize) };
    Some(d)
}

#[inline]
pub fn memcmp(a: u32, b: u32, n: u32) -> Option<u32> {
    if n == 0 {
        return Some(0);
    }
    if !ok_range(a, n) || !ok_range(b, n) {
        return None;
    }
    // SAFETY: as memmove.
    Some(sign(unsafe {
        libc::memcmp(gp(a) as _, gp(b) as _, n as usize)
    }))
}

#[inline]
pub fn memchr(s: u32, v: u32, n: u32) -> Option<u32> {
    if n == 0 {
        return Some(0);
    }
    if !ok_range(s, n) {
        return None;
    }
    // SAFETY: as memmove.
    let r = unsafe { libc::memchr(gp(s) as _, (v & 0xff) as i32, n as usize) };
    Some(guest_of(r as *const u8, s))
}

// ---- short strings: the first 8 bytes in registers (a T1 call must not lose to emulation
// on 0-7 byte strings, native-dlls.md 4.2) ----

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGHS: u64 = 0x8080_8080_8080_8080;

/// Bytes of `x` that are zero, as their high bits. Exact for the lowest zero byte (a borrow
/// only runs upwards from a true zero), so `trailing_zeros() / 8` is the first zero's index.
#[inline(always)]
fn zbits(x: u64) -> u64 {
    x.wrapping_sub(ONES) & !x & HIGHS
}

/// The 8 bytes at `p` when they do not cross a page (and so are as readable as `p`).
#[inline(always)]
fn word(p: u32) -> Option<u64> {
    // SAFETY: 8 bytes inside the page of p, which the x86 code would read from.
    (p & 0xfff <= 0xff8).then(|| unsafe { std::ptr::read_unaligned(gp(p) as *const u64) })
}

/// Length of the string at `p` if it ends within its first 8 bytes (page permitting).
#[inline(always)]
fn short_len(p: u32) -> Option<u32> {
    let z = zbits(word(p)?);
    (z != 0).then(|| z.trailing_zeros() / 8)
}

/// The guest address of a host pointer into the range starting at guest `base`, or 0.
#[inline(always)]
fn guest_of(r: *const u8, base: u32) -> u32 {
    if r.is_null() {
        0
    } else {
        base + (r as usize - gp(base) as usize) as u32
    }
}

#[inline]
pub fn strlen(s: u32) -> Option<u32> {
    if !ok_ptr(s) {
        return None;
    }
    // SAFETY: a NUL-terminated guest string, as the x86 code would read it.
    Some(unsafe { libc::strlen(c(s)) } as u32)
}

#[inline]
pub fn strcmp(a: u32, b: u32) -> Option<u32> {
    if !ok_ptr(a) || !ok_ptr(b) {
        return None;
    }
    if let (Some(x), Some(y)) = (word(a), word(b)) {
        let z = zbits(x);
        let d = x ^ y;
        if z != 0 || d != 0 {
            let iz = if z == 0 { 8 } else { z.trailing_zeros() / 8 };
            let id = if d == 0 { 8 } else { d.trailing_zeros() / 8 };
            if id <= iz && id < 8 {
                let (p, q) = ((x >> (8 * id)) as u8, (y >> (8 * id)) as u8);
                return Some(sign(p as i32 - q as i32));
            }
            if iz < 8 {
                return Some(0);
            }
        }
    }
    // SAFETY: as strlen.
    Some(sign(unsafe { libc::strcmp(c(a), c(b)) }))
}

/// ASCII lower case of the 8 bytes of `x`, all of which are below 0x80 (no carry crosses a
/// byte): 'A'..='Z' get 0x20.
#[inline(always)]
fn fold8(x: u64) -> u64 {
    // per byte b < 0x80: b + 0x3f has its high bit iff b >= 'A', b + 0x25 iff b > 'Z'
    let upper =
        (x.wrapping_add(0x3f3f_3f3f_3f3f_3f3f) & !x.wrapping_add(0x2525_2525_2525_2525)) & HIGHS;
    x | upper >> 2
}

/// `_strnicmp(a, b, n)` / `_stricmp` (n = INT_MAX) / their `_l` forms, every CRT DLL
/// (wine-exit.md §9; SRB2 spent 63 % of its CPU in the emulated Wine `_strnicmp`): the
/// difference of the first differing bytes after ASCII lower-casing, as unsigned chars.
///
/// Locale-independent by construction: in the "C" locale only 'A'..='Z' fold, and every other
/// single- or multi-byte locale folds 'A'..='Z' the same way; bytes >= 0x80 fold per locale, so
/// two *different* bytes of which one is >= 0x80 decline (identical bytes compare equal in any
/// locale). NULL, a count above INT_MAX (msvcr80+ report it through the invalid-parameter
/// handler) decline too.
pub fn strnicmp(a: u32, b: u32, n: u32) -> Option<u32> {
    if n == 0 {
        return Some(0);
    }
    if !ok_ptr(a) || !ok_ptr(b) || n > i32::MAX as u32 {
        return None;
    }
    let mut i = 0u32;
    while i < n {
        let (pa, pb) = (a.wrapping_add(i), b.wrapping_add(i));
        if n - i >= 8
            && let (Some(x), Some(y)) = (word(pa), word(pb))
            && zbits(x) == 0
            && (x == y || ((x | y) & HIGHS == 0 && fold8(x) == fold8(y)))
        {
            i += 8;
            continue;
        }
        let (x, y) = (rd8(pa), rd8(pb));
        if x != y {
            if x >= 0x80 || y >= 0x80 {
                return None;
            }
            let (p, q) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
            if p != q {
                return Some((p as i32 - q as i32) as u32);
            }
        } else if x == 0 {
            return Some(0);
        }
        i += 1;
    }
    Some(0)
}

/// `strncmp`: -1/0/1 (`diff` false) or the difference of the first differing bytes as
/// unsigned chars (`diff` true).
#[inline]
pub fn strncmp(a: u32, b: u32, n: u32, diff: bool) -> Option<u32> {
    if n == 0 {
        return Some(0);
    }
    if !ok_ptr(a) || !ok_ptr(b) {
        return None;
    }
    if !diff {
        // SAFETY: as strlen.
        return Some(sign(unsafe { libc::strncmp(c(a), c(b), n as usize) }));
    }
    let mut i = 0u32;
    while i < n {
        // 8 bytes at a time while neither side crosses a page and no NUL is in them
        let (pa, pb) = (a.wrapping_add(i), b.wrapping_add(i));
        if n - i >= 8 && pa & 0xfff <= 0xff8 && pb & 0xfff <= 0xff8 {
            // SAFETY: within one page of each string, which holds its next byte.
            let (x, y) = unsafe {
                (
                    std::ptr::read_unaligned(gp(pa) as *const u64),
                    std::ptr::read_unaligned(gp(pb) as *const u64),
                )
            };
            let zero = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
            if x == y && zero == 0 {
                i += 8;
                continue;
            }
        }
        let (x, y) = (rd8(pa), rd8(pb));
        if x != y {
            return Some((x as i32 - y as i32) as u32);
        }
        if x == 0 {
            return Some(0);
        }
        i += 1;
    }
    Some(0)
}

#[inline]
pub fn strchr(s: u32, v: u32) -> Option<u32> {
    if !ok_ptr(s) {
        return None;
    }
    if let Some(x) = word(s) {
        let ch = v as u8;
        let hits = zbits(x) | zbits(x ^ (ONES * ch as u64));
        if hits != 0 {
            let i = hits.trailing_zeros() / 8;
            return Some(if (x >> (8 * i)) as u8 == ch { s + i } else { 0 });
        }
    }
    // SAFETY: as strlen.
    let r = unsafe { libc::strchr(c(s), (v & 0xff) as i32) };
    Some(guest_of(r as *const u8, s))
}

#[inline]
pub fn strrchr(s: u32, v: u32) -> Option<u32> {
    if !ok_ptr(s) {
        return None;
    }
    let n = match short_len(s) {
        Some(n) => n,
        // SAFETY: as strlen.
        None => unsafe { libc::strlen(c(s)) as u32 },
    };
    let ch = v as u8;
    if ch == 0 {
        return Some(s + n);
    }
    // backwards, 8 bytes at a time inside [s, s+n) (the host libc's strrchr scans bytewise)
    let pat = 0x0101_0101_0101_0101u64 * ch as u64;
    let mut end = n;
    while end >= 8 {
        // SAFETY: [s+end-8, s+end) lies inside the string.
        let x = unsafe { std::ptr::read_unaligned(gp(s + end - 8) as *const u64) } ^ pat;
        let hit = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if hit != 0 {
            // the highest matching byte (bytes above a true match cannot be false positives
            // of the borrow chain, which only runs upwards from a true zero byte: check them)
            for k in (0..8).rev() {
                if rd8(s + end - 8 + k) == ch {
                    return Some(s + end - 8 + k);
                }
            }
        }
        end -= 8;
    }
    while end > 0 {
        end -= 1;
        if rd8(s + end) == ch {
            return Some(s + end);
        }
    }
    Some(0)
}

#[inline]
pub fn strcpy(d: u32, s: u32) -> Option<u32> {
    if !ok_ptr(s) {
        return None;
    }
    let n = match short_len(s) {
        Some(n) => n,
        // SAFETY: as strlen.
        None => unsafe { libc::strlen(c(s)) as u32 },
    } + 1;
    // the CRTs copy forward byte by byte: a destination inside the source past its start
    // repeats bytes, which a memmove would not; Wine's code does that case
    if d > s && d < s.wrapping_add(n) {
        return None;
    }
    memmove(d, s, n)
}

#[inline]
pub fn strcat(d: u32, s: u32) -> Option<u32> {
    if !ok_ptr(d) || !ok_ptr(s) {
        return None;
    }
    let len = |p: u32| match short_len(p) {
        Some(n) => n,
        // SAFETY: as strlen.
        None => unsafe { libc::strlen(c(p)) as u32 },
    };
    let end = d.checked_add(len(d))?;
    let n = len(s) + 1;
    if end > s && end < s.wrapping_add(n) {
        return None;
    }
    memmove(end, s, n)?;
    Some(d)
}

// ---- the printf family ----

/// Formatting stops (declines) beyond this many output units or this width/precision.
const MAX_OUT: usize = 1 << 20;
const MAX_FIELD: u32 = 1 << 16;

/// Floating-point conversions are left to the x86 code for the rest of the process: the app
/// changed CRT state this code does not see (a numeric locale other than "C", which changes
/// the decimal point, or `_set_output_format`'s exponent digits).
static FLOAT_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called when the app changes the CRT's numeric formatting state (see [`FLOAT_OFF`]).
pub fn floats_off() {
    FLOAT_OFF.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// `setlocale(category, locale)` / `_wsetlocale`: LC_ALL (0) or LC_NUMERIC (4) set to
/// anything but "C" turns the float conversions off (a query, NULL, changes nothing).
pub fn observe_setlocale(category: u32, locale: u32, wide: bool) {
    if category != 0 && category != 4 || locale == 0 {
        return;
    }
    let is_c = if wide {
        crate::guest::rd16(locale) == b'C' as u16 && crate::guest::rd16(locale + 2) == 0
    } else {
        rd8(locale) == b'C' && rd8(locale + 1) == 0
    };
    if !is_c {
        floats_off();
    }
}

/// Successive 32-bit argument slots in guest memory (cdecl varargs on the stack, or a
/// `va_list`, which on i386 points at the same layout), and the CRT's conventions for them.
pub struct Args {
    at: u32,
    /// exponents with at least three digits (msvcrt-era CRTs; ucrtbase's legacy option)
    exp3: bool,
    /// floating-point conversions may be served (no locale argument, nothing changed)
    floats: bool,
    /// in wide formats `%s`/`%c` take wide strings/characters (Microsoft's legacy meaning;
    /// ucrtbase's option 4), else narrow ones
    wide_s: bool,
}

impl Args {
    /// The msvcrt family's conventions.
    pub fn new(at: u32) -> Self {
        Args {
            at,
            exp3: true,
            floats: true,
            wide_s: true,
        }
    }
    /// ucrtbase's `__stdio_common_*printf` options (corecrt_stdio_config.h) and locale.
    pub fn ucrt(at: u32, options: u64, locale: u32) -> Self {
        Args {
            at,
            exp3: options & 0x10 != 0,
            // standard rounding (0x20) rounds exact ties to even: left to the x86 code
            floats: locale == 0 && options & 0x20 == 0,
            wide_s: options & 4 != 0,
        }
    }
    #[inline]
    fn u32(&mut self) -> u32 {
        let v = rd32(self.at);
        self.at = self.at.wrapping_add(4);
        v
    }
    #[inline]
    fn u64(&mut self) -> u64 {
        let lo = self.u32() as u64;
        lo | (self.u32() as u64) << 32
    }
}

const F_MINUS: u8 = 1;
const F_PLUS: u8 = 2;
const F_SPACE: u8 = 4;
const F_ALT: u8 = 8;
const F_ZERO: u8 = 16;

/// The text a format reads and writes: bytes (`sprintf`) or UTF-16 units (`swprintf`).
pub trait Text {
    type U: Copy + From<u8> + 'static;
    const W: bool;
    /// bytes per unit
    const SZ: u32;
    /// the unit at `a`
    fn unit(a: u32) -> u32;
    /// a character value as this text's unit (truncated)
    fn from_unit(u: u32) -> Self::U;
    /// units before the next '%' or NUL at `p`, appended to `out`
    fn literal(p: u32, out: &mut Vec<Self::U>) -> u32;
    /// `n` units of a guest string of this text at `s`, appended to `out`
    fn copy(s: u32, n: usize, out: &mut Vec<Self::U>);
    fn buf() -> &'static std::thread::LocalKey<std::cell::RefCell<Vec<Self::U>>>;
}

pub struct Narrow;
pub struct Wide;

thread_local! {
    /// The output of the thread's last format (reused: no allocation per call).
    static OUT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    static WOUT: std::cell::RefCell<Vec<u16>> = const { std::cell::RefCell::new(Vec::new()) };
}

impl Text for Narrow {
    type U = u8;
    const W: bool = false;
    const SZ: u32 = 1;
    #[inline(always)]
    fn unit(a: u32) -> u32 {
        rd8(a) as u32
    }
    #[inline(always)]
    fn from_unit(u: u32) -> u8 {
        u as u8
    }
    #[inline(always)]
    fn literal(p: u32, out: &mut Vec<u8>) -> u32 {
        // SAFETY: the format string is NUL-terminated guest memory.
        let lit = unsafe { libc::strcspn(c(p), c"%".as_ptr()) };
        // SAFETY: lit bytes of the format string.
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(gp(p), lit) });
        lit as u32
    }
    #[inline(always)]
    fn copy(s: u32, n: usize, out: &mut Vec<u8>) {
        // SAFETY: n bytes of the guest string (measured by the caller).
        out.extend_from_slice(unsafe { std::slice::from_raw_parts(gp(s), n) });
    }
    fn buf() -> &'static std::thread::LocalKey<std::cell::RefCell<Vec<u8>>> {
        &OUT
    }
}

impl Text for Wide {
    type U = u16;
    const W: bool = true;
    const SZ: u32 = 2;
    #[inline(always)]
    fn unit(a: u32) -> u32 {
        crate::guest::rd16(a) as u32
    }
    #[inline(always)]
    fn from_unit(u: u32) -> u16 {
        u as u16
    }
    fn literal(p: u32, out: &mut Vec<u16>) -> u32 {
        let mut n = 0;
        loop {
            let u = crate::guest::rd16(p + 2 * n);
            if u == 0 || u == b'%' as u16 {
                return n;
            }
            out.push(u);
            n += 1;
        }
    }
    fn copy(s: u32, n: usize, out: &mut Vec<u16>) {
        out.extend((0..n as u32).map(|k| crate::guest::rd16(s + 2 * k)));
    }
    fn buf() -> &'static std::thread::LocalKey<std::cell::RefCell<Vec<u16>>> {
        &WOUT
    }
}

/// The units of a NUL-terminated string of `T` at `s`, at most `max`.
fn str_len<T: Text>(s: u32, max: Option<u32>) -> usize {
    if !T::W {
        // SAFETY: a guest string, read up to max bytes or its NUL.
        return unsafe {
            match max {
                Some(m) => libc::strnlen(c(s), m as usize),
                None => libc::strlen(c(s)),
            }
        };
    }
    let lim = max.unwrap_or(u32::MAX) as usize;
    let mut n = 0;
    while n < lim && n <= MAX_OUT && crate::guest::rd16(s + 2 * n as u32) != 0 {
        n += 1;
    }
    n
}

#[inline(always)]
fn ascii<U: From<u8>>(out: &mut Vec<U>, b: &[u8]) {
    out.extend(b.iter().map(|&x| U::from(x)));
}

#[inline(always)]
fn fill<U: Copy + From<u8>>(out: &mut Vec<U>, n: usize, b: u8) {
    out.resize(out.len() + n, U::from(b));
}

/// Format `fmt` (a guest string) with `args` into the thread's buffer and hand the units
/// (without the terminating NUL) to `f`; None declines.
pub fn with_format<T: Text, R>(
    fmt: u32,
    args: &mut Args,
    f: impl FnOnce(&[T::U]) -> Option<R>,
) -> Option<R> {
    // an empty format: nothing to format (the thread's buffer and the parser cost more than the
    // emulated code's whole call: ucrtbase's sprintf_empty, 2026-10-18)
    if ok_ptr(fmt) && T::unit(fmt) == 0 {
        return f(&[]);
    }
    T::buf().with(|o| {
        let mut o = o.borrow_mut();
        o.clear();
        format_into::<T>(fmt, args, &mut o)?;
        f(&o)
    })
}

/// Format `fmt` with `args` into a new vector (the tests).
pub fn format(fmt: u32, args: &mut Args) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    format_into::<Narrow>(fmt, args, &mut out)?;
    Some(out)
}

fn format_into<T: Text>(fmt: u32, args: &mut Args, out: &mut Vec<T::U>) -> Option<()> {
    if !ok_ptr(fmt) {
        return None;
    }
    let mut p = fmt;
    loop {
        // literal run up to the next '%' or the end
        p += T::literal(p, out) * T::SZ;
        if T::unit(p) == 0 {
            break;
        }
        p = spec::<T>(p + T::SZ, args, out)?;
        if out.len() > MAX_OUT {
            return None;
        }
    }
    Some(())
}

/// The format's character at `p` as ASCII (0x80 for anything else, which no conversion uses).
#[inline(always)]
fn ch<T: Text>(p: u32) -> u8 {
    let u = T::unit(p);
    if u < 0x80 { u as u8 } else { 0x80 }
}

/// One conversion after its '%' at `p`: appends its output, returns the address after it.
fn spec<T: Text>(mut p: u32, args: &mut Args, out: &mut Vec<T::U>) -> Option<u32> {
    let sz = T::SZ;
    let mut flags = 0u8;
    loop {
        flags |= match ch::<T>(p) {
            b'-' => F_MINUS,
            b'+' => F_PLUS,
            b' ' => F_SPACE,
            b'#' => F_ALT,
            b'0' => F_ZERO,
            _ => break,
        };
        p += sz;
    }
    let mut width = 0u32;
    if ch::<T>(p) == b'*' {
        let w = args.u32() as i32;
        if w < 0 {
            flags |= F_MINUS;
        }
        width = w.unsigned_abs();
        p += sz;
    } else {
        while ch::<T>(p).is_ascii_digit() {
            width = width.checked_mul(10)? + (ch::<T>(p) - b'0') as u32;
            p += sz;
        }
    }
    let mut prec: Option<u32> = None;
    if ch::<T>(p) == b'.' {
        p += sz;
        if ch::<T>(p) == b'*' {
            let v = args.u32() as i32;
            prec = (v >= 0).then_some(v as u32);
            p += sz;
        } else {
            let mut v = 0u32;
            while ch::<T>(p).is_ascii_digit() {
                v = v.checked_mul(10)? + (ch::<T>(p) - b'0') as u32;
                p += sz;
            }
            prec = Some(v);
        }
    }
    if width > MAX_FIELD || prec.is_some_and(|v| v > MAX_FIELD) {
        return None;
    }
    // size: h, l, L (doubles only), I, I32 (32-bit) and I64; the rest declines
    #[derive(PartialEq)]
    enum Size {
        Int,
        Short,
        Long,
        LongDouble,
        I64,
    }
    let size = match ch::<T>(p) {
        b'h' if ch::<T>(p + sz) != b'h' => {
            p += sz;
            Size::Short
        }
        b'l' if ch::<T>(p + sz) != b'l' => {
            p += sz;
            Size::Long
        }
        b'L' => {
            p += sz;
            Size::LongDouble
        }
        b'I' => {
            if ch::<T>(p + sz) == b'6' && ch::<T>(p + 2 * sz) == b'4' {
                p += 3 * sz;
                Size::I64
            } else if ch::<T>(p + sz) == b'3' && ch::<T>(p + 2 * sz) == b'2' {
                p += 3 * sz;
                Size::Int
            } else {
                p += sz;
                Size::Int
            }
        }
        b'h' | b'l' | b'j' | b'z' | b't' | b'w' | b'q' => return None,
        _ => Size::Int,
    };
    let t = ch::<T>(p);
    p += sz;
    if size == Size::LongDouble && !matches!(t, b'f' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A') {
        return None;
    }
    match t {
        b'd' | b'i' | b'u' | b'o' | b'x' | b'X' => {
            if flags & F_ZERO != 0 && prec.is_some() {
                return None;
            }
            let signed = matches!(t, b'd' | b'i');
            let raw: u64 = if size == Size::I64 {
                args.u64()
            } else {
                args.u32() as u64
            };
            let (neg, mag) = match (signed, &size) {
                (true, Size::I64) => ((raw as i64) < 0, (raw as i64).unsigned_abs()),
                (true, Size::Short) => {
                    let v = raw as u16 as i16;
                    (v < 0, v.unsigned_abs() as u64)
                }
                (true, _) => {
                    let v = raw as u32 as i32;
                    (v < 0, v.unsigned_abs() as u64)
                }
                (false, Size::Short) => (false, raw as u16 as u64),
                (false, Size::I64) => (false, raw),
                (false, _) => (false, raw as u32 as u64),
            };
            int(out, t, signed, neg, mag, flags, width, prec);
        }
        b'f' | b'e' | b'E' | b'g' | b'G' | b'a' | b'A' => {
            if !args.floats
                || FLOAT_OFF.load(std::sync::atomic::Ordering::Relaxed)
                || matches!(size, Size::Short | Size::I64)
            {
                return None;
            }
            let bits = args.u64();
            let fl = crate::nfloat::Flags {
                minus: flags & F_MINUS != 0,
                plus: flags & F_PLUS != 0,
                space: flags & F_SPACE != 0,
                alt: flags & F_ALT != 0,
                zero: flags & F_ZERO != 0,
            };
            let mut tmp = Vec::with_capacity(32);
            crate::nfloat::format(&mut tmp, bits, t, fl, width, prec, args.exp3)?;
            ascii(out, &tmp);
        }
        b'c' | b'C' => {
            if size == Size::I64 || flags & F_ZERO != 0 {
                return None;
            }
            let wide_arg = wide_arg::<T>(t, size == Size::Short, size == Size::Long, args.wide_s)?;
            let v = args.u32();
            let unit = if wide_arg == T::W {
                T::from_unit(v)
            } else if T::W && (v as u8) < 0x80 {
                // a narrow character in wide output: ASCII only (the rest needs the code page)
                T::from_unit(v & 0xff)
            } else {
                return None;
            };
            let fill_n = (width as usize).saturating_sub(1);
            if flags & F_MINUS == 0 {
                fill(out, fill_n, b' ');
            }
            out.push(unit);
            if flags & F_MINUS != 0 {
                fill(out, fill_n, b' ');
            }
        }
        b's' | b'S' => {
            if size == Size::I64 || flags & F_ZERO != 0 {
                return None;
            }
            let wide_arg = wide_arg::<T>(t, size == Size::Short, size == Size::Long, args.wide_s)?;
            let s = args.u32();
            if !ok_ptr(s) {
                return None;
            }
            let start = out.len();
            let n;
            if wide_arg == T::W {
                n = str_len::<T>(s, prec);
                if n > MAX_OUT {
                    return None;
                }
                let fill_n = (width as usize).saturating_sub(n);
                if flags & F_MINUS == 0 {
                    fill(out, fill_n, b' ');
                }
                T::copy(s, n, out);
                if flags & F_MINUS != 0 {
                    fill(out, fill_n, b' ');
                }
            } else if T::W {
                // a narrow string in wide output: ASCII only (the rest needs the code page)
                n = str_len::<Narrow>(s, prec);
                if n > MAX_OUT {
                    return None;
                }
                let fill_n = (width as usize).saturating_sub(n);
                if flags & F_MINUS == 0 {
                    fill(out, fill_n, b' ');
                }
                for k in 0..n as u32 {
                    let b = rd8(s + k);
                    if b >= 0x80 {
                        out.truncate(start);
                        return None;
                    }
                    out.push(T::U::from(b));
                }
                if flags & F_MINUS != 0 {
                    fill(out, fill_n, b' ');
                }
            } else {
                // a wide string in narrow output needs the code page
                return None;
            }
        }
        b'p' => {
            if flags != 0 || width != 0 || prec.is_some() || size != Size::Int {
                return None;
            }
            let v = args.u32();
            ascii(out, format!("{v:08X}").as_bytes());
        }
        b'%' => {
            if flags != 0 || width != 0 || prec.is_some() || size != Size::Int {
                return None;
            }
            out.push(T::U::from(b'%'));
        }
        _ => return None,
    }
    Some(p)
}

/// Whether a `%s`/`%S`/`%c`/`%C` argument is wide (Microsoft's rules: `h` narrow, `l` wide;
/// otherwise the lower-case letter takes the format's own kind and the upper-case one the
/// other, with ucrtbase's ISO mode, `wide_s` false, making `%s` narrow in wide formats). None:
/// a combination left to the x86 code.
fn wide_arg<T: Text>(t: u8, short: bool, long: bool, wide_s: bool) -> Option<bool> {
    if short {
        return Some(false);
    }
    if long {
        return Some(true);
    }
    match (T::W, t.is_ascii_uppercase()) {
        (false, false) => Some(false),
        (false, true) => Some(true),
        (true, false) => Some(wide_s),
        (true, true) => wide_s.then_some(false),
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "the printf integer conversion takes every flag and width field separately"
)]
fn int<U: Copy + From<u8>>(
    out: &mut Vec<U>,
    t: u8,
    signed: bool,
    neg: bool,
    mag: u64,
    flags: u8,
    width: u32,
    prec: Option<u32>,
) {
    let mut digits = [0u8; 24];
    let mut n = 0;
    let (base, upper) = match t {
        b'o' => (8, false),
        b'x' => (16, false),
        b'X' => (16, true),
        _ => (10, false),
    };
    let mut v = mag;
    if !(v == 0 && prec == Some(0)) {
        loop {
            let d = (v % base) as u8;
            digits[n] = match d {
                0..=9 => b'0' + d,
                _ if upper => b'A' + d - 10,
                _ => b'a' + d - 10,
            };
            n += 1;
            v /= base;
            if v == 0 {
                break;
            }
        }
    }
    digits[..n].reverse();
    // body = precision zeros + digits (+ the octal '#' zero); prefix = sign and/or 0x
    let mut lead = (prec.unwrap_or(1) as usize).saturating_sub(n);
    if t == b'o' && flags & F_ALT != 0 && lead == 0 && (n == 0 || digits[0] != b'0') {
        lead = 1;
    }
    let mut prefix = [0u8; 3];
    let mut np = 0;
    if signed {
        let sg = if neg {
            b'-'
        } else if flags & F_PLUS != 0 {
            b'+'
        } else if flags & F_SPACE != 0 {
            b' '
        } else {
            0
        };
        if sg != 0 {
            prefix[np] = sg;
            np += 1;
        }
    }
    if flags & F_ALT != 0 && mag != 0 && (t == b'x' || t == b'X') {
        prefix[np] = b'0';
        prefix[np + 1] = if upper { b'X' } else { b'x' };
        np += 2;
    }
    let len = np + lead + n;
    let fill_n = (width as usize).saturating_sub(len);
    let zero_fill = flags & F_ZERO != 0 && flags & F_MINUS == 0 && prec.is_none();
    if flags & F_MINUS == 0 && !zero_fill {
        fill(out, fill_n, b' ');
    }
    ascii(out, &prefix[..np]);
    if zero_fill {
        lead += fill_n;
    }
    fill(out, lead, b'0');
    ascii(out, &digits[..n]);
    if flags & F_MINUS != 0 {
        fill(out, fill_n, b' ');
    }
}

/// Write `s` and a NUL unit at `buf` (the caller checked the room); the units written.
fn put<T: Text>(buf: u32, s: &[T::U]) -> u32 {
    let n = s.len();
    // SAFETY: the caller's buffer, as the x86 code would write it; units are plain data.
    unsafe {
        std::ptr::copy_nonoverlapping(s.as_ptr() as *const u8, gp(buf), n * T::SZ as usize);
        std::ptr::write_bytes(gp(buf + n as u32 * T::SZ), 0, T::SZ as usize);
    }
    n as u32
}

/// `sprintf(buf, fmt, args)` / `vsprintf` / `swprintf` (legacy, no count) / `vswprintf`: the
/// units written (without the NUL).
pub fn sprintf_t<T: Text>(buf: u32, fmt: u32, mut args: Args) -> Option<u32> {
    if !ok_ptr(buf) || !buf.is_multiple_of(T::SZ) {
        return None;
    }
    with_format::<T, _>(fmt, &mut args, |s| {
        if !ok_range(buf, (s.len() as u32 + 1) * T::SZ) {
            return None;
        }
        Some(put::<T>(buf, s))
    })
}

/// `sprintf(buf, fmt, args)` / `vsprintf`: the length written (without the NUL).
pub fn sprintf(buf: u32, fmt: u32, args: Args) -> Option<u32> {
    sprintf_t::<Narrow>(buf, fmt, args)
}

/// `_snprintf(buf, count, fmt, args)` / `_vsnprintf` / `_snwprintf` / `_vsnwprintf`: only
/// the case where the output and its NUL fit `count` units (the truncating cases differ
/// between CRT versions and decline).
pub fn snprintf_t<T: Text>(buf: u32, count: u32, fmt: u32, mut args: Args) -> Option<u32> {
    if !ok_ptr(buf) || !buf.is_multiple_of(T::SZ) {
        return None;
    }
    with_format::<T, _>(fmt, &mut args, |s| {
        if s.len() >= count as usize {
            return None;
        }
        Some(put::<T>(buf, s))
    })
}

pub fn snprintf(buf: u32, count: u32, fmt: u32, args: Args) -> Option<u32> {
    snprintf_t::<Narrow>(buf, count, fmt, args)
}

/// ucrtbase's `__stdio_common_vsprintf` / `__stdio_common_vswprintf(options, buf, count, fmt,
/// locale, va_list)` (behind `sprintf`, `snprintf`, `swprintf`, ... of the VS2015+ headers;
/// options from corecrt_stdio_config.h). Served when the output fits with its NUL (every
/// option agrees there), and for the counting call (NULL buffer, count 0); truncation
/// declines. A locale argument leaves the floating-point conversions to the x86 code.
pub fn ucrt_vsprintf_t<T: Text>(
    options: u64,
    buf: u32,
    count: u32,
    fmt: u32,
    locale: u32,
    va: u32,
) -> Option<u32> {
    // only the documented option bits (legacy NUL termination, standard snprintf, legacy wide
    // specifiers, msvcrt compatibility, three-digit exponents, standard rounding)
    if options & !0x3f != 0 {
        return None;
    }
    let mut args = Args::ucrt(va, options, locale);
    if buf == 0 {
        if count != 0 {
            return None;
        }
        return with_format::<T, _>(fmt, &mut args, |s| Some(s.len() as u32));
    }
    snprintf_t::<T>(buf, count, fmt, args)
}

pub fn ucrt_vsprintf(
    options: u64,
    buf: u32,
    count: u32,
    fmt: u32,
    locale: u32,
    va: u32,
) -> Option<u32> {
    ucrt_vsprintf_t::<Narrow>(options, buf, count, fmt, locale, va)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guest::{test_base, wr32};

    /// Guest scratch at 0x4000_0000.. (above the heap tests' range).
    fn put(at: u32, bytes: &[u8]) -> u32 {
        test_base();
        // SAFETY: test reservation
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), gp(at), bytes.len()) };
        at
    }

    fn fmt(at: u32, f: &str, args: &[u32]) -> Option<String> {
        let mut z = f.as_bytes().to_vec();
        z.push(0);
        let fa = put(at, &z);
        let aa = at + 0x1000;
        for (k, a) in args.iter().enumerate() {
            wr32(aa + 4 * k as u32, *a);
        }
        format(fa, &mut Args::new(aa)).map(|v| String::from_utf8(v).unwrap())
    }

    #[test]
    fn printf_subset() {
        let at = 0x4100_0000;
        let s = put(at + 0x2000, b"abc\0");
        assert_eq!(fmt(at, "%d %s %x", &[7, s, 0x1234]).unwrap(), "7 abc 1234");
        assert_eq!(
            fmt(
                at,
                "[%5d|%-5d|%05d|%+d|% d]",
                &[42, 42, (-42i32) as u32, 3, 3]
            )
            .unwrap(),
            "[   42|42   |-0042|+3| 3]"
        );
        assert_eq!(
            fmt(at, "%#x|%#X|%#o|%#x|%#08x", &[0, 255, 8, 255, 255]).unwrap(),
            "0|0XFF|010|0xff|0x0000ff"
        );
        assert_eq!(
            fmt(at, "%.0d|%.3d|%08.3x", &[0, 7, 12]),
            None,
            "0 flag with precision declines"
        );
        assert_eq!(
            fmt(at, "%.0d|%.3d|%8.3x", &[0, 7, 12]).unwrap(),
            "|007|     00c"
        );
        assert_eq!(
            fmt(at, "%u %x %o", &[u32::MAX, u32::MAX, 8]).unwrap(),
            "4294967295 ffffffff 10"
        );
        assert_eq!(
            fmt(at, "%hd %hu %ld %I32d %Id", &[70000, 70000, 5, 6, 7]).unwrap(),
            "4464 4464 5 6 7"
        );
        assert_eq!(
            fmt(at, "%I64d %I64x", &[0xffff_fff7, 0xffff_ffff, 0x10, 0x1]).unwrap(),
            "-9 100000010"
        );
        assert_eq!(fmt(at, "%p", &[0x1234]).unwrap(), "00001234");
        assert_eq!(
            fmt(
                at,
                "%.2s|%5.1s|%-6s|%c|%-3c|",
                &[s, s, s, b'q' as u32, b'z' as u32]
            )
            .unwrap(),
            "ab|    a|abc   |q|z  |"
        );
        assert_eq!(
            fmt(at, "%*d|%-*d|%.*d", &[4, 1, 4, 2, 3, 5]).unwrap(),
            "   1|2   |005"
        );
        assert_eq!(fmt(at, "%*d", &[(-4i32) as u32, 1]).unwrap(), "1   ");
        assert_eq!(fmt(at, "100%%", &[]).unwrap(), "100%");
        for d in [
            "%n", "%S", "%ls", "%lld", "%zd", "%hhd", "%s", "%5p", "%C", "%", "%Ld", "%hf",
        ] {
            assert_eq!(fmt(at, d, &[0, 0, 0]), None, "{d} declines");
        }
        // doubles take two slots (low word first)
        let d = |x: f64| [x.to_bits() as u32, (x.to_bits() >> 32) as u32];
        let (a, b) = (d(2.5), d(-0.1));
        assert_eq!(
            fmt(
                at,
                "%.0f|%e|%g|%Lf|%d",
                &[a[0], a[1], b[0], b[1], a[0], a[1], b[0], b[1], 7]
            )
            .unwrap(),
            "3|-1.000000e-001|2.5|-0.100000|7"
        );
        let inf = d(f64::INFINITY);
        assert_eq!(fmt(at, "%f", &inf), None, "non-finite declines");
    }

    /// Wide formats: units, `%s`/`%c` wide by default (legacy), `%hs`/`%S` narrow (ASCII),
    /// ucrtbase's ISO mode (`%s` narrow, `%S` left to the x86 code).
    #[test]
    fn wide() {
        let at = 0x4400_0000;
        let w = |s: &str| -> Vec<u8> {
            s.encode_utf16()
                .chain([0])
                .flat_map(|u| u.to_le_bytes())
                .collect()
        };
        let fmtw = |f: &str, args: &[u32], legacy: bool| -> Option<String> {
            let fa = put(at, &w(f));
            let aa = at + 0x1000;
            for (k, a) in args.iter().enumerate() {
                wr32(aa + 4 * k as u32, *a);
            }
            let mut a = Args::ucrt(aa, if legacy { 4 } else { 0 }, 0);
            a.exp3 = true;
            with_format::<Wide, _>(fa, &mut a, |u| Some(String::from_utf16(u).unwrap()))
        };
        let ws = put(at + 0x2000, &w("h\u{e9}llo"));
        let ns = put(at + 0x3000, b"abc\0");
        let hi = put(at + 0x3100, b"a\xe9\0");
        assert_eq!(
            fmtw(
                "[%s|%-7s|%.2s|%hs|%S|%c|%hc|%5d]",
                &[ws, ws, ws, ns, ns, 0xe9, b'q' as u32, 42],
                true
            )
            .unwrap(),
            "[h\u{e9}llo|h\u{e9}llo  |h\u{e9}|abc|abc|\u{e9}|q|   42]"
        );
        assert_eq!(fmtw("%hs", &[hi], true), None, "non-ASCII narrow string");
        assert_eq!(fmtw("%s|%ls", &[ns, ws], false).unwrap(), "abc|h\u{e9}llo");
        assert_eq!(fmtw("%S", &[ns], false), None);
        let x = 0.5f64.to_bits();
        assert_eq!(
            fmtw("%.1e", &[x as u32, (x >> 32) as u32], true).unwrap(),
            "5.0e-001"
        );
        // swprintf writes units and a NUL unit
        let buf = at + 0x4000;
        let fa = put(at, &w("%d\u{263a}"));
        wr32(at + 0x1000, 5);
        assert_eq!(sprintf_t::<Wide>(buf, fa, Args::new(at + 0x1000)), Some(2));
        assert_eq!(rd32(buf), 0x263a_0035);
        assert_eq!(crate::guest::rd16(buf + 4), 0);
        assert_eq!(snprintf_t::<Wide>(buf, 2, fa, Args::new(at + 0x1000)), None);
    }

    #[test]
    fn strings() {
        let at = 0x4200_0000;
        let a = put(at, b"ab\xb0\0");
        let b = put(at + 0x100, b"ab\xa0\0");
        let e = put(at + 0x200, b"\0");
        let abc = put(at + 0x300, b"abc\0");
        assert_eq!(strcmp(a, b), Some(1));
        assert_eq!(strcmp(e, abc), Some(u32::MAX));
        assert_eq!(strncmp(a, b, 3, true), Some(0x10));
        assert_eq!(strncmp(e, abc, 3, true), Some((-97i32) as u32));
        assert_eq!(strncmp(a, b, 3, false), Some(1));
        assert_eq!(strncmp(a, b, 2, true), Some(0));
        assert_eq!(strlen(abc), Some(3));
        assert_eq!(strchr(abc, b'c' as u32 + 0x100), Some(abc + 2));
        assert_eq!(strchr(abc, 0), Some(abc + 3));
        assert_eq!(strchr(abc, b'z' as u32), Some(0));
        assert_eq!(strlen(0), None);
        assert_eq!(memcmp(a, b, 3), Some(1));
        // long strings through the 8-byte path, a difference late
        let l1 = put(at + 0x1000, b"0123456789abcdefghijklmnopqrstuvwxyz!\0");
        let l2 = put(at + 0x2000, b"0123456789abcdefghijklmnopqrstuvwxyz?\0");
        assert_eq!(
            strncmp(l1, l2, 100, true),
            Some((b'!' as i32 - b'?' as i32) as u32)
        );
        assert_eq!(strncmp(l1, l2, 36, true), Some(0));
        let d = at + 0x3000;
        assert_eq!(strcpy(d, abc), Some(d));
        assert_eq!(strcat(d, abc), Some(d));
        assert_eq!(strlen(d), Some(6));
        assert_eq!(memset(d, 0x141, 4), Some(d));
        assert_eq!(rd32(d), 0x4141_4141);
        assert_eq!(memchr(l1, b'z' as u32, 40), Some(l1 + 35));
        assert_eq!(strrchr(l1, b'1' as u32), Some(l1 + 1));
        // overlapping memcpy behaves as memmove
        assert_eq!(memmove(l1 + 1, l1, 10), Some(l1 + 1));
        assert_eq!(
            strncmp(l1, put(at + 0x4000, b"00123456789\0"), 11, true),
            Some(0)
        );
    }

    /// The "C" locale's `_strnicmp` (A-Z fold, unsigned-char difference), the oracle for the
    /// served results; None where another locale could answer differently.
    fn strnicmp_ref(a: &[u8], b: &[u8], n: usize) -> Option<u32> {
        for i in 0..n {
            let (x, y) = (a[i], b[i]);
            if x != y && (x >= 0x80 || y >= 0x80) {
                return None;
            }
            let (p, q) = (x.to_ascii_lowercase(), y.to_ascii_lowercase());
            if p != q || p == 0 {
                return Some((p as i32 - q as i32) as u32);
            }
        }
        Some(0)
    }

    #[test]
    fn strnicmp_ascii_any_locale() {
        let at = 0x4280_0000;
        let s = |off: u32, v: &[u8]| put(at + off, v);
        let (a, b) = (s(0, b"TreeView\0"), s(0x100, b"treeview\0"));
        assert_eq!(strnicmp(a, b, 8), Some(0));
        assert_eq!(strnicmp(a, b, u32::MAX), None, "count > INT_MAX declines");
        assert_eq!(strnicmp(a, b, i32::MAX as u32), Some(0));
        assert_eq!(strnicmp(0, b, 3), None);
        assert_eq!(strnicmp(0, b, 0), Some(0));
        let (c, d) = (s(0x200, b"MAP01_\0"), s(0x300, b"map01[\0"));
        // '_' (0x5f) vs '[' (0x5b): no fold for either; the difference of the bytes
        assert_eq!(strnicmp(c, d, 8), Some(4));
        // high bytes: equal ones compare equal, different ones decline
        let (e, f) = (s(0x400, b"A\xc0b\0"), s(0x500, b"a\xc0B\0"));
        assert_eq!(strnicmp(e, f, 9), Some(0));
        let g = s(0x600, b"a\xe0B\0");
        assert_eq!(strnicmp(e, g, 9), None);
        assert_eq!(strnicmp(e, g, 1), Some(0));
        // random corpus against the reference, at every alignment and page offset
        let mut seed = 0x1234_5678u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let alpha = b"aAbBzZ[_`@{0\x80\xc0\xe0";
        for k in 0..20000u32 {
            let len = (rnd() % 24) as usize;
            let mut x: Vec<u8> = (0..len)
                .map(|_| alpha[rnd() as usize % alpha.len()])
                .collect();
            let mut y = x.clone();
            for c in y.iter_mut() {
                match rnd() % 8 {
                    0 => *c ^= 0x20,
                    1 => *c = alpha[rnd() as usize % alpha.len()],
                    _ => {}
                }
            }
            if rnd() % 4 == 0 {
                y.truncate(rnd() as usize % (len + 1));
            }
            x.push(0);
            y.push(0);
            let pad = vec![0u8; 32];
            let (xs, ys) = ([x.as_slice(), &pad].concat(), [y.as_slice(), &pad].concat());
            // near the end of a page too (the 8-byte path must not be taken there)
            let off = if k % 3 == 0 { 0xff0 + k % 16 } else { k % 64 };
            let pa = put(0x4290_0000 + off, &xs);
            let pb = put(0x42a0_0000 + (k * 7) % 64, &ys);
            let n = (rnd() % 30) as usize;
            assert_eq!(
                strnicmp(pa, pb, n as u32),
                strnicmp_ref(&xs, &ys, n),
                "{x:?} {y:?} {n}"
            );
        }
    }

    #[test]
    fn sprintf_snprintf() {
        let at = 0x4300_0000;
        let f = put(at, b"x=%d\0");
        let args = at + 0x100;
        wr32(args, 12345);
        let buf = at + 0x200;
        assert_eq!(sprintf(buf, f, Args::new(args)), Some(7));
        assert_eq!(strcmp(buf, put(at + 0x300, b"x=12345\0")), Some(0));
        assert_eq!(snprintf(buf, 8, f, Args::new(args)), Some(7));
        assert_eq!(
            snprintf(buf, 7, f, Args::new(args)),
            None,
            "truncation declines"
        );
    }
}
