// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//
// The parser, padding and integer conversion below follow Wine's dlls/msvcrt/printf.h
// (Copyright 2011 Piotr Caban for CodeWeavers) and the string-buffer front ends follow Wine's
// dlls/msvcrt/wcs.c (Copyright 1999 Alexandre Julliard, Copyright 2000 Jon Griffiths and
// others), both under the GNU Lesser General Public License version 2.1 or later. This library
// is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY; without even the
// implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the GNU Lesser
// General Public License (crates/vmmate-crt/LICENSE) for more details.

//! The printf family's string formatters, narrow (`__stdio_common_vsprintf`,
//! `__stdio_common_vsprintf_s`, msvcrt's `_vsnprintf`/`vsprintf`/`_vscprintf`) and wide
//! (`__stdio_common_vswprintf`, msvcrt's `_vsnwprintf`): Wine's `pf_printf_a`/`pf_printf_w`
//! (`dlls/msvcrt/printf.h`) step for step, so every answer, unit written and argument consumed is
//! the same, without the per-character output callbacks.
//!
//! Served: literal text, `%%`, `%[flags][width][.precision][size]` with `d i o u x X p s c`
//! where the string or character has the API's own width (no locale conversion), any width and
//! precision (Wine's `int` arithmetic, wrapping; integer precision zeros are streamed, not
//! materialised: Wine's wide path overflows its heap buffer above 21), and floating point
//! (`a A e E f F g G`, `fmt/float.rs`: exact digits, both CRTs' rounding, exponents and
//! special values) when the face supplies the locale's decimal point ([`FloatInfo`]). Declined
//! to Wine (the caller sees Wine's answer): `%n`, `%Z` (a counted ANSI_STRING/UNICODE_STRING), strings
//! and characters of the other width (narrow in a wide call, wide in a narrow one: `mbstowcs`/`wctomb` under the locale),
//! floating point without [`FloatInfo`] (an explicit `_locale_t`, a non-ASCII decimal point),
//! an invalid conversion where the export reports it, a NULL format.
//!
//! One deliberate difference from Wine: a negative precision from `.*` on a floating-point
//! conversion is "as if omitted" (C99 7.19.6.1; Microsoft's printf precision documentation);
//! Wine uses it as is (wrong digits and an out-of-bounds `p10s` read in `pf_output_fp`).
//!
//! A decline is decided by [`prescan`] before anything is written: Wine's run then starts on the
//! caller's untouched buffer, so `sprintf(buf, "%s ... %f", buf)` (the source in the
//! destination) gets Wine's answer, not one built from our partial output.
//!
//! `__stdio_common_vsprintf_s` is served whole with the UCRT's semantics ([`SafeEnv`]): Wine's
//! own copy writes one byte past `count` on an exact fit and on every error.
//!
//! The variable arguments are a Windows `va_list`, on aarch64 and on x64 (ARM64EC) alike a
//! pointer to 8-byte slots; `int` arguments are a slot's low 32 bits.

/// `_CRT_INTERNAL_PRINTF_*` bits Wine's ucrtbase honours (`UCRTBASE_PRINTF_MASK`).
pub const UCRT_MASK: u64 = 0x3f;
const LEGACY_VSPRINTF_NULL_TERMINATION: u64 = 1;
const STANDARD_SNPRINTF_BEHAVIOR: u64 = 2;
const LEGACY_WIDE_SPECIFIERS: u64 = 4;
const LEGACY_MSVCRT_COMPATIBILITY: u64 = 8;
const LEGACY_THREE_DIGIT_EXPONENTS: u64 = 0x10;
const STANDARD_ROUNDING: u64 = 0x20;

mod float;
pub use float::FloatInfo;

/// The face's float state for one call ([`FloatInfo`]), asked only when the format has a
/// floating-point conversion; None declines the call to Wine.
pub type FloatSrc<'a> = &'a dyn Fn() -> Option<FloatInfo>;

/// A [`FloatSrc`] without float state: floating point declines to Wine.
pub fn no_float() -> Option<FloatInfo> {
    None
}

/// `errno` values the UCRT's parameter validation sets.
pub const EINVAL: i32 = 22;
pub const ERANGE: i32 = 34;
pub const EILSEQ: i32 = 42;

/// A code unit of the API: `u8` (narrow) or `u16` (wide).
pub trait Unit: Copy + 'static {
    const WIDE: bool;
    fn of(b: u8) -> Self;
    /// The low unit of an argument slot.
    fn trunc(v: u64) -> Self;
    fn code(self) -> u32;
    /// # Safety
    /// A NUL-terminated string.
    unsafe fn len(s: *const Self) -> usize;
    /// # Safety
    /// Readable up to its NUL or `n` units.
    unsafe fn nlen(s: *const Self, n: usize) -> usize {
        let mut i = 0;
        // SAFETY: up to the terminator or n.
        while i < n && unsafe { *s.add(i) }.code() != 0 {
            i += 1;
        }
        i
    }
    /// `n` units of `ch` at `d`.
    ///
    /// # Safety
    /// `[d, d+n)` writable.
    unsafe fn fill(d: *mut Self, ch: Self, n: usize);
}

impl Unit for u8 {
    const WIDE: bool = false;
    fn of(b: u8) -> Self {
        b
    }
    fn trunc(v: u64) -> Self {
        v as u8
    }
    fn code(self) -> u32 {
        u32::from(self)
    }
    unsafe fn len(s: *const Self) -> usize {
        // SAFETY: the caller's string.
        unsafe { crate::str::strlen(s) }
    }
    unsafe fn fill(d: *mut Self, ch: Self, n: usize) {
        // SAFETY: the caller's range.
        unsafe { crate::mem::fill(d, ch, n) }
    }
}

impl Unit for u16 {
    const WIDE: bool = true;
    fn of(b: u8) -> Self {
        u16::from(b)
    }
    fn trunc(v: u64) -> Self {
        v as u16
    }
    fn code(self) -> u32 {
        u32::from(self)
    }
    unsafe fn len(s: *const Self) -> usize {
        // SAFETY: the caller's string.
        unsafe { crate::str::wcslen(s) }
    }
    unsafe fn fill(d: *mut Self, ch: Self, n: usize) {
        for k in 0..n {
            // SAFETY: the caller's range.
            unsafe { d.add(k).write_unaligned(ch) };
        }
    }
}

/// Which CRT's parser: ucrtbase (`_MSVCR_VER` 140), msvcrt.dll (`_MSVCR_VER` 0) or msvcr80..120.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    /// ucrtbase: `options` are the masked `_CRT_INTERNAL_PRINTF_*` bits.
    Ucrt(u64),
    /// msvcrt.dll: the legacy behaviours always on.
    Msvcrt,
    /// msvcr80..msvcr120: msvcrt.dll's, without the `z`, `t` and `j` sizes
    /// (printf.h: `_MSVCR_VER == 0 || _MSVCR_VER >= 140`).
    Msvcr,
}

impl Dialect {
    /// The legacy dialect of a pre-UCRT face of version `v`.
    pub const fn legacy(v: crate::vcrt::Ver) -> Self {
        if v.printf_c99_sizes() {
            Dialect::Msvcrt
        } else {
            Dialect::Msvcr
        }
    }
}

/// Output: Wine's `_str_ctx` with the c99 callback (`legacy` false: truncate silently and count
/// on) or `puts_clbk_str_a/w` (`legacy` true: fill what fits, then fail).
pub struct Out<C: Unit> {
    buf: *mut C,
    rem: usize,
    legacy: bool,
    /// a put did not fit (both kinds)
    pub overflowed: bool,
}

impl<C: Unit> Out<C> {
    pub fn new(buf: *mut C, len: usize, legacy: bool) -> Self {
        Out {
            buf,
            rem: len,
            legacy,
            overflowed: false,
        }
    }

    /// Wine's `pf_puts`: false when a legacy put failed.
    #[inline]
    unsafe fn put(&mut self, s: *const C, n: usize) -> bool {
        if self.buf.is_null() {
            return true;
        }
        let k = n.min(self.rem);
        // SAFETY: k units of the caller's buffer remain; s holds n >= k units (memmove: an
        // argument string may lie in the buffer).
        unsafe { crate::mem::copy(self.buf.cast(), s.cast(), k * size_of::<C>()) };
        // SAFETY: inside the caller's buffer.
        self.buf = unsafe { self.buf.add(k) };
        self.rem -= k;
        if k < n {
            self.overflowed = true;
            return !self.legacy;
        }
        true
    }

    /// `n` single-unit puts of `ch` (Wine's padding loop).
    #[inline]
    unsafe fn pad(&mut self, ch: C, n: usize) -> bool {
        if self.buf.is_null() {
            return true;
        }
        let k = n.min(self.rem);
        // SAFETY: k units of the caller's buffer remain.
        unsafe { C::fill(self.buf, ch, k) };
        // SAFETY: inside the caller's buffer.
        self.buf = unsafe { self.buf.add(k) };
        self.rem -= k;
        if k < n {
            self.overflowed = true;
            return !self.legacy;
        }
        true
    }

    /// The terminating NUL through the legacy callback (written when a unit remains).
    ///
    /// # Safety
    /// The buffer given to [`Out::new`] is still the caller's.
    #[inline]
    pub unsafe fn nul(&mut self) {
        if self.buf.is_null() {
            return;
        }
        if self.rem >= 1 {
            // SAFETY: a unit of the caller's buffer remains.
            unsafe {
                self.buf.write_unaligned(C::of(0));
                self.buf = self.buf.add(1);
            }
            self.rem -= 1;
        } else {
            self.overflowed = true;
        }
    }
}

/// How a format run ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// pf_printf's return value
    Ret(i32),
    /// hand the call to Wine (decided before any output)
    Decline,
}

const LEN_LONG: u8 = 1;
const LEN_SHORT: u8 = 2;
/// `hh` (ucrtbase only: the UCRT converts to `char`; Wine and msvcrt.dll read it as `h`)
const LEN_CHAR: u8 = 3;

/// Wine's `pf_flags` (`sign` and `format` as code points; `int` width and precision).
#[derive(Default)]
struct Flags {
    sign: u32,
    left_align: bool,
    pad_zero: bool,
    alternate: bool,
    width: i32,
    prec: i32,
    int_len: u8,
    int_double: bool,
    int_native: bool,
    wide: bool,
    natural: bool,
    format: u32,
}

/// Err: a legacy put failed (pf_printf returns -1).
type R = Result<i32, ()>;

fn is_one_of(c: u32, set: &[u8]) -> bool {
    c != 0 && c < 0x80 && set.contains(&(c as u8))
}

/// `pf_fill` (Wine's `int` arithmetic: wrapping).
unsafe fn fill<C: Unit>(out: &mut Out<C>, len: i32, f: &mut Flags, left: bool) -> R {
    if f.sign != 0 && !is_one_of(f.format, b"diaAeEfFgG") {
        f.sign = 0;
    }
    let sign = C::of(f.sign as u8);
    let mut written = 0i32;
    if left && f.sign != 0 {
        f.width = f.width.wrapping_sub(1);
        if f.pad_zero {
            // SAFETY: one unit.
            if !unsafe { out.put(&sign, 1) } {
                return Err(());
            }
            written = 1;
        }
    }
    if left != f.left_align {
        let ch = C::of(if left && f.pad_zero { b'0' } else { b' ' });
        let n = f.width.wrapping_sub(len);
        if n > 0 {
            // SAFETY: Out checks the room.
            if !unsafe { out.pad(ch, n as usize) } {
                return Err(());
            }
            written = written.wrapping_add(n);
        }
    }
    if left && f.sign != 0 && !f.pad_zero {
        // SAFETY: one unit.
        if !unsafe { out.put(&sign, 1) } {
            return Err(());
        }
        written = written.wrapping_add(1);
    }
    Ok(written)
}

/// `pf_output_format_str`/`_wstr` of a string of the API's width: `len` < 0 measures (up to
/// the precision).
unsafe fn format_str<C: Unit>(out: &mut Out<C>, s: *const C, len: i32, f: &mut Flags) -> R {
    let mut len = if len < 0 {
        // SAFETY: a NUL-terminated string, or one of at least `prec` units.
        unsafe {
            if f.prec >= 0 {
                C::nlen(s, f.prec as usize) as i32
            } else {
                C::len(s) as i32
            }
        }
    } else {
        len
    };
    if f.prec >= 0 && f.prec < len {
        len = f.prec;
    }
    // SAFETY: Out checks the room; s holds len units.
    unsafe {
        let a = fill(out, len, f, true)?;
        if !out.put(s, len as usize) {
            return Err(());
        }
        let b = fill(out, len, f, false)?;
        Ok(a.wrapping_add(len).wrapping_add(b))
    }
}

/// `pf_integer_conv`'s text as three parts: the alternate prefix, the precision zeros and the
/// digits (Wine builds them in one buffer of `max(width, precision) + 10` units; the zeros are
/// streamed here, so any precision is served without a buffer of its size).
struct IntParts<C: Unit> {
    /// the digits in `digits[start..]` (a 64-bit octal value has 22)
    digits: [C; 24],
    start: usize,
    prefix: [C; 2],
    plen: usize,
    zeros: i64,
}

impl<C: Unit> IntParts<C> {
    fn len(&self) -> i64 {
        self.plen as i64 + self.zeros + (24 - self.start) as i64
    }
}

/// `pf_integer_conv`: also sets the sign, clears `alternate` for 0 and sets the precision to the
/// text's length, as Wine does.
fn integer_conv<C: Unit>(f: &mut Flags, x: i64) -> IntParts<C> {
    let fmt = f.format as u8;
    let digits: &[u8; 17] = if fmt == b'X' {
        b"0123456789ABCDEFX"
    } else {
        b"0123456789abcdefx"
    };
    let mut v = x as u64;
    if x < 0 && (fmt == b'd' || fmt == b'i') {
        v = (x as u64).wrapping_neg();
        f.sign = u32::from(b'-');
    }
    let mut p = IntParts {
        digits: [C::of(0); 24],
        start: 24,
        prefix: [C::of(b'0'), C::of(digits[16])],
        plen: 0,
        zeros: 0,
    };
    if v == 0 {
        f.alternate = false;
        if f.prec != 0 {
            p.start -= 1;
            p.digits[p.start] = C::of(b'0');
        }
    } else if fmt == b'x' || fmt == b'X' || fmt == b'o' {
        let (shift, mask) = if fmt == b'o' { (3, 7) } else { (4, 15) };
        while v != 0 {
            p.start -= 1;
            p.digits[p.start] = C::of(digits[(v & mask) as usize]);
            v >>= shift;
        }
    } else {
        // a constant divisor: a multiply and a shift per digit
        while v != 0 {
            p.start -= 1;
            p.digits[p.start] = C::of(b'0' + (v % 10) as u8);
            v /= 10;
        }
    }
    let ndig = (24 - p.start) as i64;
    p.zeros = (i64::from(f.prec) - ndig).max(0);
    if f.alternate {
        if fmt == b'x' || fmt == b'X' {
            p.plen = 2;
        } else if fmt == b'o' {
            // Wine: a '0' unless the text already starts with one
            let top_zero = p.zeros > 0 || p.digits[p.start].code() == u32::from(b'0');
            if !top_zero {
                p.plen = 1;
            }
        }
    }
    f.prec = p.len() as i32;
    p
}

/// An integer conversion's output: `pf_output_format_str` of `pf_integer_conv`'s text.
unsafe fn format_int<C: Unit>(out: &mut Out<C>, f: &mut Flags, x: i64) -> R {
    let p = integer_conv::<C>(f, x);
    let len = p.len() as i32;
    // SAFETY: Out checks the room; the parts are local.
    unsafe {
        let a = fill(out, len, f, true)?;
        if !out.put(p.prefix.as_ptr(), p.plen) {
            return Err(());
        }
        if !out.pad(C::of(b'0'), p.zeros as usize) {
            return Err(());
        }
        if !out.put(p.digits.as_ptr().add(p.start), 24 - p.start) {
            return Err(());
        }
        let b = fill(out, len, f, false)?;
        Ok(a.wrapping_add(len).wrapping_add(b))
    }
}

/// `%p`: `pf_integer_conv` with `X`, zero padding and precision 16, then the text cut to the
/// caller's precision.
unsafe fn format_ptr<C: Unit>(out: &mut Out<C>, f: &mut Flags, x: i64) -> R {
    f.format = u32::from(b'X');
    f.pad_zero = true;
    let user_prec = f.prec;
    f.prec = 2 * size_of::<usize>() as i32;
    let p = integer_conv::<C>(f, x);
    f.pad_zero = false;
    f.prec = user_prec;
    // at most 2 + 16 + 16 units
    let mut text = [C::of(0); 40];
    let mut n = 0;
    for &c in &p.prefix[..p.plen] {
        text[n] = c;
        n += 1;
    }
    for _ in 0..p.zeros {
        text[n] = C::of(b'0');
        n += 1;
    }
    for &c in &p.digits[p.start..] {
        text[n] = c;
        n += 1;
    }
    let len = if f.prec >= 0 {
        n.min(f.prec as usize)
    } else {
        n
    };
    // SAFETY: a local text of len units.
    unsafe { format_str(out, text.as_ptr(), len as i32, f) }
}

/// The variable arguments: a Windows `va_list`, or none ([`Args::dry`]: every argument reads 0,
/// for [`prescan`]). 64-bit: every argument takes an 8-byte slot. i386: `va_arg` advances by the
/// type's size rounded up to 4 (`_INTSIZEOF`), so `int`, `unsigned` and pointers take 4 bytes and
/// `__int64` and `double` take 8, with no extra alignment.
pub struct Args(*const u8);

impl Args {
    pub fn new(p: *const core::ffi::c_void) -> Self {
        Args(p.cast())
    }
    fn dry() -> Self {
        Args(core::ptr::null())
    }
    /// The next `n`-byte slot (4 or 8), zero-extended.
    #[inline]
    unsafe fn slot(&mut self, n: usize) -> u64 {
        if self.0.is_null() {
            return 0;
        }
        // SAFETY: the caller passed an argument for every conversion (the C contract).
        unsafe {
            let v = if n == 8 {
                core::ptr::read_unaligned(self.0.cast::<u64>())
            } else {
                u64::from(core::ptr::read_unaligned(self.0.cast::<u32>()))
            };
            self.0 = self.0.add(n);
            v
        }
    }
    /// A `__int64` or `double` (its bits).
    #[inline]
    pub(crate) unsafe fn i64(&mut self) -> u64 {
        // SAFETY: as slot.
        unsafe { self.slot(8) }
    }
    /// An `int` or `unsigned`: a pointer-sized slot whose low 32 bits are the value.
    #[inline]
    pub(crate) unsafe fn int(&mut self) -> i32 {
        // SAFETY: as slot.
        unsafe { self.slot(size_of::<usize>()) as u32 as i32 }
    }
    /// A pointer (or `size_t`).
    #[inline]
    pub(crate) unsafe fn ptr(&mut self) -> usize {
        // SAFETY: as slot.
        unsafe { self.slot(size_of::<usize>()) as usize }
    }
}

/// The parser's per-call switches.
#[derive(Clone, Copy)]
struct Ctx {
    ucrt: bool,
    /// the `z`, `t` and `j` size prefixes
    c99_sizes: bool,
    legacy_compat: bool,
    /// pf_handle_string's `complement_is_narrow`
    complement_is_narrow: bool,
    /// the float switches (None: the format has no floating-point conversion)
    float: Option<float::FloatCtx>,
}

impl Ctx {
    fn new<C: Unit>(d: Dialect) -> Self {
        let (ucrt, legacy_compat, legacy_wide) = match d {
            Dialect::Ucrt(o) => (
                true,
                o & LEGACY_MSVCRT_COMPATIBILITY != 0,
                o & LEGACY_WIDE_SPECIFIERS != 0,
            ),
            Dialect::Msvcrt | Dialect::Msvcr => (false, true, true),
        };
        Ctx {
            ucrt,
            c99_sizes: d != Dialect::Msvcr,
            legacy_compat,
            complement_is_narrow: legacy_wide && C::WIDE,
            float: None,
        }
    }

    /// With the float switches: the options' bits (ucrtbase), or msvcrt.dll's fixed rounding
    /// and `_get_output_format` (in `fi`).
    fn with_float(mut self, d: Dialect, fi: FloatInfo) -> Self {
        let (three, standard) = match d {
            Dialect::Ucrt(o) => (
                o & LEGACY_THREE_DIGIT_EXPONENTS != 0,
                o & STANDARD_ROUNDING != 0,
            ),
            Dialect::Msvcrt | Dialect::Msvcr => (fi.three_digit_exp, false),
        };
        self.float = Some(float::FloatCtx {
            dp: fi.decimal_point,
            three_digit_exp: three,
            standard_rounding: standard,
            legacy_compat: self.legacy_compat,
            sig_cap: if matches!(d, Dialect::Ucrt(_)) { 0 } else { 17 },
        });
        self
    }
}

/// What a conversion is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Conv {
    /// `s S c C`; `own`: the argument has the API's width
    Str {
        chr: bool,
        own: bool,
    },
    Ptr,
    Int,
    /// `a A e E f F g G`
    Float,
    /// `n`
    Count,
    /// `Z`: a counted string (an ANSI_STRING or UNICODE_STRING pointer), declined to Wine
    Counted,
    /// anything else: skipped, or the invalid-parameter handler's
    Invalid,
}

fn classify<C: Unit>(f: &Flags, cx: Ctx) -> Conv {
    let fc = if f.format < 0x80 {
        f.format as u8
    } else {
        0xff
    };
    match fc {
        b's' | b'S' | b'c' | b'C' => {
            // pf_handle_string: does the argument have the API's width?
            let wide_arg = if (f.natural && C::WIDE) || f.wide || f.int_len == LEN_LONG {
                true
            } else if (f.natural && !C::WIDE) || f.int_len == LEN_SHORT || f.int_len == LEN_CHAR {
                false
            } else {
                // narrow when (S or C) == complement_is_narrow
                matches!(fc, b'S' | b'C') != cx.complement_is_narrow
            };
            Conv::Str {
                chr: matches!(fc, b'c' | b'C'),
                own: wide_arg == C::WIDE,
            }
        }
        b'p' => Conv::Ptr,
        b'd' | b'i' | b'o' | b'u' | b'x' | b'X' => Conv::Int,
        b'a' | b'A' | b'e' | b'E' | b'f' | b'F' | b'g' | b'G' => Conv::Float,
        b'n' => Conv::Count,
        b'Z' => Conv::Counted,
        _ => Conv::Invalid,
    }
}

/// Parses one conversion after its `%` (not `%%`): flags, width, precision, size; `*p` ends on
/// the conversion character (or the format's NUL).
///
/// # Safety
/// `*p` inside a NUL-terminated format.
unsafe fn parse_spec<C: Unit>(p: &mut *const C, args: &mut Args, cx: Ctx) -> Flags {
    // SAFETY: every read stops at the format's NUL.
    unsafe {
        let at = |q: *const C, k: usize| (*q.add(k)).code();
        let digit = |q: *const C| (u32::from(b'0')..=u32::from(b'9')).contains(&(*q).code());
        // positional parameters: never on for these exports
        let mut f = Flags::default();
        loop {
            let c = at(*p, 0);
            if is_one_of(c, b"+ ") {
                if f.sign != u32::from(b'+') {
                    f.sign = c;
                }
            } else if c == u32::from(b'-') {
                f.left_align = true;
            } else if c == u32::from(b'0') {
                f.pad_zero = true;
            } else if c == u32::from(b'#') {
                f.alternate = true;
            } else {
                break;
            }
            *p = p.add(1);
        }
        if at(*p, 0) == u32::from(b'*') {
            *p = p.add(1);
            f.width = args.int();
            if f.width < 0 {
                f.left_align = true;
                f.width = f.width.wrapping_neg();
            }
        }
        if cx.ucrt && digit(*p) {
            f.width = 0;
        }
        while digit(*p) {
            f.width = f
                .width
                .wrapping_mul(10)
                .wrapping_add((at(*p, 0) - u32::from(b'0')) as i32);
            *p = p.add(1);
        }
        f.prec = -1;
        if at(*p, 0) == u32::from(b'.') {
            f.prec = 0;
            *p = p.add(1);
            if at(*p, 0) == u32::from(b'*') {
                *p = p.add(1);
                f.prec = args.int();
            } else {
                while digit(*p) {
                    f.prec = f
                        .prec
                        .wrapping_mul(10)
                        .wrapping_add((at(*p, 0) - u32::from(b'0')) as i32);
                    *p = p.add(1);
                }
            }
        }
        // size modifiers
        while at(*p, 0) != 0 {
            let q = *p;
            let c = at(q, 0);
            let ch = |b: u8| c == u32::from(b);
            let next_int = |k: usize| is_one_of(at(q, k), b"diouxX");
            if ch(b'l') && at(q, 1) == u32::from(b'l') {
                f.int_double = true;
                *p = p.add(1);
            } else if ch(b'l') {
                f.int_len = LEN_LONG;
            } else if ch(b'h') && cx.ucrt && at(q, 1) == u32::from(b'h') {
                f.int_len = LEN_CHAR;
                *p = p.add(1);
            } else if ch(b'h') {
                f.int_len = LEN_SHORT;
            } else if ch(b'I') {
                if at(q, 1) == u32::from(b'6') && at(q, 2) == u32::from(b'4') {
                    f.int_double = true;
                    *p = p.add(2);
                } else if at(q, 1) == u32::from(b'3') && at(q, 2) == u32::from(b'2') {
                    *p = p.add(2);
                } else if next_int(1) {
                    f.int_native = true;
                } else {
                    break;
                }
            } else if ch(b'w') {
                f.wide = true;
            } else if cx.c99_sizes && (ch(b'z') || ch(b't')) && next_int(1) {
                f.int_native = true;
            } else if cx.c99_sizes && ch(b'j') {
                f.int_double = true;
            } else if cx.ucrt && ch(b'T') {
                f.natural = true;
            } else if !ch(b'L') && ((!ch(b'F') && !ch(b'N')) || !cx.legacy_compat) {
                break;
            }
            *p = p.add(1);
        }
        f.format = at(*p, 0);
        f
    }
}

/// What [`prescan`] found in a format.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Scan {
    /// a conversion only Wine serves (a non-NULL string of the other width, which is all a
    /// format tells)
    pub decline: bool,
    /// a floating-point conversion (served with the face's [`FloatInfo`])
    pub float: bool,
    /// `%n`
    pub count: bool,
    /// an invalid conversion (skipped, or the invalid-parameter handler's where reported)
    pub invalid: bool,
}

/// The format's conversions, before any output: the run that follows declines nothing.
///
/// # Safety
/// `fmt` a NUL-terminated string.
pub unsafe fn prescan<C: Unit>(fmt: *const C, d: Dialect) -> Scan {
    let cx = Ctx::new::<C>(d);
    let mut s = Scan::default();
    let mut args = Args::dry();
    let mut p = fmt;
    // SAFETY: p stays inside fmt (never past its NUL); the loop is run's.
    unsafe {
        while (*p).code() != 0 {
            if (*p).code() != u32::from(b'%') {
                p = p.add(1);
                continue;
            }
            p = p.add(1);
            if (*p).code() == u32::from(b'%') {
                p = p.add(1);
                continue;
            }
            let f = parse_spec(&mut p, &mut args, cx);
            match classify::<C>(&f, cx) {
                Conv::Str { own: false, .. } | Conv::Counted => s.decline = true,
                Conv::Float => s.float = true,
                Conv::Count => s.count = true,
                Conv::Invalid => {
                    // run skips it: the character is then literal text
                    s.invalid = true;
                    continue;
                }
                _ => {}
            }
            p = p.add(1);
        }
    }
    s
}

/// `pf_printf_a`/`_w`. `invoke_ipm`: an invalid conversion goes to the invalid-parameter
/// handler (`MSVCRT_PRINTF_INVOKE_INVALID_PARAM_HANDLER`; declined here). Declines only
/// before writing anything ([`prescan`]; floating point when `fsrc` has no [`FloatInfo`]).
///
/// # Safety
/// `fmt` a NUL-terminated string; `args` the arguments its conversions name; `out` the
/// caller's buffer.
pub unsafe fn printf<C: Unit>(
    out: &mut Out<C>,
    fmt: *const C,
    args: &mut Args,
    d: Dialect,
    invoke_ipm: bool,
    fsrc: FloatSrc<'_>,
) -> Done {
    // SAFETY: the caller's contract.
    let s = unsafe { prescan(fmt, d) };
    if s.decline || s.count || (invoke_ipm && s.invalid) {
        return Done::Decline;
    }
    let mut cx = Ctx::new::<C>(d);
    if s.float {
        match fsrc() {
            Some(fi) => cx = cx.with_float(d, fi),
            None => return Done::Decline,
        }
    }
    // SAFETY: the caller's contract; every read of `fmt` stops at its NUL.
    unsafe { run(out, fmt, args, cx) }.map_or(Done::Ret(-1), Done::Ret)
}

const NULL_STR: &[u8; 6] = b"(null)";

/// The run of a format [`prescan`] passed: `%n` and strings of the other width are not in it,
/// floating point only with `cx.float`, and an invalid conversion is skipped.
unsafe fn run<C: Unit>(out: &mut Out<C>, fmt: *const C, args: &mut Args, cx: Ctx) -> R {
    let mut p = fmt;
    let mut written: i32 = 0;
    let null_str: [C; 6] = core::array::from_fn(|k| C::of(NULL_STR[k]));
    // SAFETY: p stays inside fmt (never past its NUL).
    unsafe {
        let at = |p: *const C| (*p).code();
        while at(p) != 0 {
            // characters before '%'
            let mut q = p;
            while at(q) != 0 && at(q) != u32::from(b'%') {
                q = q.add(1);
            }
            if q != p {
                let n = q.offset_from(p) as usize;
                if !out.put(p, n) {
                    return Err(());
                }
                written = written.wrapping_add(n as i32);
                p = q;
                continue;
            }
            p = p.add(1);
            if at(p) == u32::from(b'%') {
                if !out.put(p, 1) {
                    return Err(());
                }
                p = p.add(1);
                written = written.wrapping_add(1);
                continue;
            }
            let mut f = parse_spec(&mut p, args, cx);
            let i = match classify::<C>(&f, cx) {
                Conv::Str { chr: true, .. } => {
                    // the int's first unit (little-endian); own width (prescan)
                    let ch = C::trunc(u64::from(args.int() as u32));
                    // a conversion error is ignored (a failed legacy put included)
                    format_str(out, &ch, 1, &mut f).unwrap_or(0)
                }
                Conv::Str { chr: false, .. } => {
                    // own width (prescan), or NULL: "(null)" in either width
                    let v = args.ptr();
                    if v == 0 {
                        format_str(out, null_str.as_ptr(), 6, &mut f)?
                    } else {
                        format_str(out, v as *const C, -1, &mut f)?
                    }
                }
                Conv::Ptr => format_ptr(out, &mut f, args.ptr() as u64 as i64)?,
                Conv::Int => {
                    if is_one_of(f.format, b"xX")
                        && f.pad_zero
                        && f.alternate
                        && !f.left_align
                        && f.prec < f.width.wrapping_sub(2)
                    {
                        f.prec = f.width.wrapping_sub(2);
                    }
                    let signed = is_one_of(f.format, b"di");
                    let x = if f.int_double || (f.int_native && size_of::<usize>() == 8) {
                        args.i64() as i64
                    } else if signed {
                        let v = args.int();
                        if f.int_len == LEN_SHORT {
                            i64::from(v as i16)
                        } else if f.int_len == LEN_CHAR {
                            i64::from(v as i8)
                        } else {
                            i64::from(v)
                        }
                    } else {
                        let v = args.int() as u32;
                        if f.int_len == LEN_SHORT {
                            i64::from(v as u16)
                        } else if f.int_len == LEN_CHAR {
                            i64::from(v as u8)
                        } else {
                            i64::from(v)
                        }
                    };
                    format_int(out, &mut f, x)?
                }
                Conv::Float => {
                    let Some(fx) = cx.float else {
                        unreachable!("declined by printf")
                    };
                    let mut v = f64::from_bits(args.i64());
                    // C99 and both CRTs: a negative precision is as if omitted (Wine: used as
                    // is); a precision near INT_MAX keeps Wine's int arithmetic in range
                    f.prec = f.prec.clamp(-1, i32::MAX - 4096);
                    if v.is_sign_negative() {
                        f.sign = u32::from(b'-');
                        v = -v;
                    }
                    if !v.is_finite() {
                        float::format_special(out, v, &mut f, fx)?
                    } else if is_one_of(f.format, b"aA") {
                        float::format_hex(out, v, &mut f, fx)?
                    } else {
                        float::format_fp(out, v, &mut f, fx)?
                    }
                }
                Conv::Count | Conv::Counted => unreachable!("declined by prescan"),
                Conv::Invalid => continue,
            };
            written = written.wrapping_add(i);
            p = p.add(1);
        }
    }
    Ok(written)
}

/// The UCRT's parameter-validation answer: `errno`, then the invalid-parameter handler
/// (`_VALIDATE_RETURN`'s order), provided by the face (Wine's `_errno` and
/// `_invalid_parameter_noinfo`, the handler the app installed or the non-continuable exception).
pub type Report<'a> = &'a dyn Fn(i32);

/// ucrtbase `__stdio_common_vsprintf` (`u8`) and `__stdio_common_vswprintf` (`u16`). None:
/// declined (a NULL format, or [`prescan`]'s decline: nothing written).
///
/// # Safety
/// The export's C contract.
pub unsafe fn common_vsprintf<C: Unit>(
    options: u64,
    s: *mut C,
    len: usize,
    fmt: *const C,
    ap: *const core::ffi::c_void,
    report: Report<'_>,
    fsrc: FloatSrc<'_>,
) -> Option<i32> {
    if fmt.is_null() {
        return None;
    }
    // the UCRT: a NULL buffer only to measure (count 0); Wine measures for any count
    if s.is_null() && len != 0 {
        report(EINVAL);
        return Some(-1);
    }
    let o = options & UCRT_MASK;
    let mut out = Out::new(s, len, false);
    // SAFETY: the caller's contract.
    let ret = match unsafe {
        printf(
            &mut out,
            fmt,
            &mut Args::new(ap),
            Dialect::Ucrt(o),
            false,
            fsrc,
        )
    } {
        Done::Ret(r) => r,
        Done::Decline => return None,
    };
    // SAFETY: inside the caller's buffer.
    unsafe { out.nul() };
    if s.is_null() {
        return Some(ret);
    }
    let r = ret as isize as usize; // C: int compared with size_t
    if o & LEGACY_VSPRINTF_NULL_TERMINATION != 0 {
        return Some(if r > len { -1 } else { ret });
    }
    if r >= len {
        if len != 0 {
            // SAFETY: the caller's buffer of len units.
            unsafe { s.add(len - 1).write_unaligned(C::of(0)) };
        }
        if o & STANDARD_SNPRINTF_BEHAVIOR != 0 {
            return Some(ret);
        }
        return Some(if len > 0 { -2 } else { -1 });
    }
    Some(ret)
}

/// What `__stdio_common_vsprintf_s` needs from the face besides the formatter.
pub struct SafeEnv<'a> {
    pub report: Report<'a>,
    /// `errno` alone (a conversion error: the UCRT's `_wctomb_s` sets `EILSEQ`, no handler)
    pub errno: &'a dyn Fn(i32),
    /// `_get_printf_count_output()`: `%n` allowed
    pub count_output: &'a dyn Fn() -> bool,
    /// Wine's `__stdio_common_vsprintf(options, s, n, fmt, locale, ap)` for the formats only
    /// Wine serves (a bounded writer: it never writes past `n`); None when absent
    pub wine_c99: &'a dyn Fn(u64, usize) -> Option<i32>,
    /// the float state ([`FloatSrc`]; None: floating point through `wine_c99`)
    pub float: FloatSrc<'a>,
}

/// ucrtbase `__stdio_common_vsprintf_s` (`sprintf_s`), served whole with the UCRT's semantics:
/// a NULL format, a NULL buffer or `count` 0, an invalid conversion and a disabled `%n` invoke
/// the invalid-parameter handler with `EINVAL`, output that does not fit with its NUL in `count`
/// bytes empties the buffer and invokes it with `ERANGE`; each returns -1. (Wine's copy writes
/// `buffer[count]` on an exact fit and on every error, and measures for a NULL buffer.) Formats
/// with conversions only Wine serves run through Wine's bounded `__stdio_common_vsprintf`.
///
/// # Safety
/// The export's C contract.
pub unsafe fn common_vsprintf_s(
    options: u64,
    s: *mut u8,
    count: usize,
    fmt: *const u8,
    ap: *const core::ffi::c_void,
    env: &SafeEnv<'_>,
) -> Option<i32> {
    if fmt.is_null() || s.is_null() || count == 0 {
        (env.report)(EINVAL);
        return Some(-1);
    }
    let o = options & UCRT_MASK;
    // SAFETY: a NUL-terminated format.
    let scan = unsafe { prescan(fmt, Dialect::Ucrt(o)) };
    if scan.invalid || (scan.count && !(env.count_output)()) {
        // SAFETY: the caller's buffer of count >= 1 bytes.
        unsafe { s.write(0) };
        (env.report)(EINVAL);
        return Some(-1);
    }
    let mut cx = Ctx::new::<u8>(Dialect::Ucrt(o));
    let mut wine = scan.decline || scan.count;
    if scan.float && !wine {
        match (env.float)() {
            Some(fi) => cx = cx.with_float(Dialect::Ucrt(o), fi),
            None => wine = true,
        }
    }
    // Ok(length), or Err: did not fit with its NUL
    let ret: Result<i32, ()> = if wine {
        // the whole length (no -1/-2 mapping), at most count bytes written
        let o = (o & !LEGACY_VSPRINTF_NULL_TERMINATION) | STANDARD_SNPRINTF_BEHAVIOR;
        let r = (env.wine_c99)(o, count)?;
        if r >= 0 && r as usize >= count {
            Err(())
        } else if r >= 0 && {
            // SAFETY: r < count: inside the caller's buffer.
            let at = unsafe { s.add(r as usize).read() };
            at != 0
        } {
            // Wine's count and its text disagree: a `%c`/`%C` it could not convert is "ignored"
            // (pf_printf: i = 0, errno EILSEQ) after its field padding was written, so the padding
            // is in the buffer (unterminated when it reached count) but not in the count (lane
            // WX-2g fuzz seeds 25/27; the UCRT writes neither). Neither answer can be handed on
            // as a sprintf_s result: failed with the conversion's EILSEQ, as below. (Without
            // padding Wine's answer is consistent and kept: serving %C ourselves is printf phase 3.)
            // Deliberate divergence: native UCRT drops the
            // field with its padding and returns the rest's length. Wine's buffer cannot be
            // repaired into that (the text after the field follows the padding, and where the
            // padding starts is not known from Wine's answer), and no Windows oracle here can test
            // it; failing is the safe answer (never an unterminated or miscounted buffer). Matching
            // native needs %C served by our own run (printf phase 3).
            Ok(-1)
        } else {
            Ok(r)
        }
    } else {
        let mut out = Out::new(s, count, true);
        // SAFETY: the caller's contract; prescan passed (no second scan through printf).
        let r = unsafe { run(&mut out, fmt, &mut Args::new(ap), cx) };
        // SAFETY: inside the caller's buffer.
        unsafe { out.nul() };
        match r {
            _ if out.overflowed => Err(()),
            Ok(r) => Ok(r),
            Err(()) => Ok(-1),
        }
    };
    match ret {
        Ok(r) if r >= 0 => Some(r),
        Ok(_) => {
            // Wine's run failed without overflowing: a string it could not convert (`%ls` under
            // the locale; or its allocation failed). The UCRT: EILSEQ, an empty buffer, -1.
            // SAFETY: the caller's buffer of count >= 1 bytes.
            unsafe { s.write(0) };
            (env.errno)(EILSEQ);
            Some(-1)
        }
        Err(()) => {
            // SAFETY: as above.
            unsafe { s.write(0) };
            (env.report)(ERANGE);
            Some(-1)
        }
    }
}

/// msvcrt `_vsnprintf` (= `vsnprintf`, `_vsnprintf_l`, `vsprintf` with `INT_MAX`,
/// `_vscprintf` with NULL) and `_vsnwprintf` (`_vswprintf`, `_vscwprintf`): -1 when the output
/// does not fit. A NULL buffer measures whatever the count (Wine's answer, kept).
///
/// # Safety
/// The export's C contract.
pub unsafe fn msvcrt_vsnprintf<C: Unit>(
    s: *mut C,
    len: usize,
    fmt: *const C,
    ap: *const core::ffi::c_void,
    fsrc: FloatSrc<'_>,
) -> Option<i32> {
    // SAFETY: the caller's contract.
    unsafe { legacy_vsnprintf(s, len, fmt, ap, Dialect::Msvcrt, fsrc) }
}

/// [`msvcrt_vsnprintf`] in a legacy dialect: `Dialect::Msvcrt` or `Dialect::Msvcr` (msvcr80..120's
/// `_vsnprintf` family, the same code in Wine's wcs.c for every `_MSVCR_VER < 140`).
///
/// # Safety
/// The export's C contract.
pub unsafe fn legacy_vsnprintf<C: Unit>(
    s: *mut C,
    len: usize,
    fmt: *const C,
    ap: *const core::ffi::c_void,
    d: Dialect,
    fsrc: FloatSrc<'_>,
) -> Option<i32> {
    if fmt.is_null() {
        return None;
    }
    let mut out = Out::new(s, len, true);
    // SAFETY: the caller's contract.
    let ret = match unsafe { printf(&mut out, fmt, &mut Args::new(ap), d, false, fsrc) } {
        Done::Ret(r) => r,
        Done::Decline => return None,
    };
    // SAFETY: inside the caller's buffer.
    unsafe { out.nul() };
    Some(ret)
}

/// Wine's `vsnprintf_s_l_opt` / `vsnwprintf_s_l_opt` (msvcrt `_vsnprintf_s`, `_vsnwprintf_s`
/// and their `_l` forms, ucrtbase `__stdio_common_vsnprintf_s` / `__stdio_common_vsnwprintf_s`):
/// at most `count` units (`_TRUNCATE`, `usize::MAX`: as many as fit) into a buffer of `size`.
/// Output that does not fit returns -1: truncated and terminated for `_TRUNCATE` or a `count`
/// within the buffer, else `ERANGE` through the invalid-parameter handler and an emptied buffer.
/// None: declined, nothing written (a NULL format or buffer, `size` 0 or above `INT_MAX`,
/// [`prescan`]'s declines, an invalid conversion: Wine's handler).
///
/// # Safety
/// The export's C contract: `s` writable for `size` units.
#[allow(
    clippy::too_many_arguments,
    reason = "the export's six arguments and the face's dialect and state"
)]
pub unsafe fn vsnprintf_s<C: Unit>(
    s: *mut C,
    size: usize,
    count: usize,
    fmt: *const C,
    ap: *const core::ffi::c_void,
    d: Dialect,
    report: Report<'_>,
    fsrc: FloatSrc<'_>,
) -> Option<i32> {
    if fmt.is_null() || s.is_null() || size == 0 || size > i32::MAX as usize {
        return None;
    }
    let len = if count != usize::MAX && count < size - 1 {
        count + 1
    } else {
        size
    };
    let mut out = Out::new(s, len, true);
    // SAFETY: the caller's contract.
    let ret = match unsafe { printf(&mut out, fmt, &mut Args::new(ap), d, true, fsrc) } {
        Done::Ret(r) => r,
        Done::Decline => return None,
    };
    // SAFETY: inside the caller's buffer.
    unsafe { out.nul() };
    // a %c that did not fit is an overflow too (Wine ignores its put error and returns the
    // length so far, unterminated; native CRTs fail it like any other overflow)
    if ret >= 0 && ret as usize != len && !out.overflowed {
        return Some(ret);
    }
    if count != usize::MAX && count > size {
        report(ERANGE);
        // SAFETY: the caller's buffer of size units.
        unsafe { C::fill(s, C::of(0), size) };
    } else {
        // SAFETY: len <= size.
        unsafe { s.add(len - 1).write_unaligned(C::of(0)) };
    }
    Some(-1)
}

#[cfg(test)]
mod tests;

/// Test helper: arguments given as 8-byte slots, laid out as this target's `va_list` for the
/// printf format `f` (64-bit: unchanged; i386: [`Args`]' 4-byte `int`/pointer slots and 8-byte
/// `__int64`/`double` slots, decided by each conversion's C type).
#[cfg(test)]
pub(crate) fn va(f: impl IntoIterator<Item = u32>, a: &[u64]) -> Vec<u64> {
    let f: Vec<u8> = f.into_iter().map(|c| c.min(0x7f) as u8).collect();
    let mut bytes = vapack::pack(&f, a, size_of::<usize>() == 4);
    bytes.resize(bytes.len().div_ceil(8) * 8 + 8, 0);
    bytes
        .chunks(8)
        .map(|c| u64::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

#[cfg(test)]
mod vapack;

/// Test helper: scanf arguments (pointers and `_s` sizes, all pointer-sized or `unsigned`) as
/// this target's `va_list`.
#[cfg(test)]
pub(crate) fn va_scan(a: &[u64]) -> Vec<u64> {
    if size_of::<usize>() == 8 {
        return a.to_vec();
    }
    let mut w: Vec<u32> = a.iter().map(|&v| v as u32).collect();
    w.resize(w.len().div_ceil(2) * 2 + 2, 0);
    w.chunks(2)
        .map(|c| u64::from(c[0]) | (u64::from(c[1]) << 32))
        .collect()
}
