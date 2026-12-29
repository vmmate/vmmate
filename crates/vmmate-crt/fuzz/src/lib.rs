// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! The fuzz targets of vmmate-crt, shared by the libFuzzer binaries (fuzz_targets/) and the
//! wine32 driver (src/bin/wine_fuzz.rs). Each target decodes a header from the input, builds a
//! call that honours the export's C contract (every pointer the function may read or write is
//! an owned buffer of the size the contract names) and checks what the contract promises:
//! guard bytes after every output buffer stay intact, returned lengths stay inside the buffer,
//! sorts keep the multiset. Everything else (a panic, an overflow under debug assertions, an
//! out-of-bounds access, a hang) is a finding.

use core::ffi::c_void;
use std::cell::RefCell;
use vmmate_crt::fmt::{self, Dialect, FloatInfo, SafeEnv, Unit};
use vmmate_crt::time::Tm;
use vmmate_crt::vcrt::Ver;
use vmmate_crt::{crt2, num, scan, time};

/// The pre-UCRT versions the msvcr faces serve, picked by two input bits.
const MSVCR: [Ver; 3] = [Ver::MSVCR100, Ver::MSVCR110, Ver::MSVCR120];

/// A version from two input bits: 0 the face the old flag names (ucrtbase or msvcrt), else msvcr100..120.
fn ver(bits: u8, ucrt: bool) -> Ver {
    match bits & 3 {
        0 => Ver::of_ucrt(ucrt),
        b => MSVCR[usize::from(b - 1)],
    }
}

/// A target: one input in, a panic on a finding.
pub type Target = fn(&[u8]);

/// Every target by name.
pub const TARGETS: &[(&str, Target)] = &[
    ("scanf", scanf),
    ("printf_s", printf_s),
    ("num", num),
    ("time", time),
    ("sort", sort),
];

/// A target by name.
pub fn target(name: &str) -> Option<Target> {
    TARGETS.iter().find(|t| t.0 == name).map(|t| t.1)
}

/// The input as a header reader (reads past the end give 0) followed by a tail.
struct R<'a> {
    d: &'a [u8],
    i: usize,
}

impl<'a> R<'a> {
    fn new(d: &'a [u8]) -> Self {
        R { d, i: 0 }
    }
    fn u8(&mut self) -> u8 {
        let v = self.d.get(self.i).copied().unwrap_or(0);
        self.i = (self.i + 1).min(self.d.len());
        v
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    fn u64(&mut self) -> u64 {
        u64::from(self.u32()) | (u64::from(self.u32()) << 32)
    }
    fn rest(&mut self) -> &'a [u8] {
        let r = &self.d[self.i..];
        self.i = self.d.len();
        r
    }
}

/// Code units from bytes: narrow one per byte; wide one per byte, except 0xfe, which takes the
/// next two bytes as one little-endian unit (so units above 0xff are reachable).
fn units<C: Unit>(b: &[u8]) -> Vec<C> {
    if !C::WIDE {
        return b.iter().map(|&c| C::of(c)).collect();
    }
    let mut v = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0xfe && i + 2 < b.len() {
            v.push(C::trunc(u64::from(u16::from_le_bytes([
                b[i + 1],
                b[i + 2],
            ]))));
            i += 3;
        } else {
            v.push(C::of(b[i]));
            i += 1;
        }
    }
    v
}

/// `units` cut at the first NUL, then NUL-terminated.
fn cstr<C: Unit>(b: &[u8]) -> Vec<C> {
    let mut v = units::<C>(b);
    if let Some(z) = v.iter().position(|c| c.code() == 0) {
        v.truncate(z);
    }
    v.push(C::of(0));
    v
}

const GUARD: usize = 64;
const GUARD_BYTE: u8 = 0xa5;

/// An output buffer of `cap` bytes followed by guard bytes; 8-byte aligned.
struct Buf {
    v: Vec<u64>,
    cap: usize,
}

impl Buf {
    fn new(cap: usize, fill: u8) -> Self {
        let words = (cap + GUARD).div_ceil(8);
        let mut b = Buf {
            v: vec![0u64; words],
            cap,
        };
        let bytes = b.bytes_mut();
        bytes[..cap].fill(fill);
        bytes[cap..].fill(GUARD_BYTE);
        b
    }
    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the Vec's own words as bytes.
        unsafe { core::slice::from_raw_parts_mut(self.v.as_mut_ptr().cast(), self.v.len() * 8) }
    }
    fn bytes(&self) -> &[u8] {
        // SAFETY: the Vec's own words as bytes.
        unsafe { core::slice::from_raw_parts(self.v.as_ptr().cast(), self.v.len() * 8) }
    }
    fn ptr(&mut self) -> *mut u8 {
        self.v.as_mut_ptr().cast()
    }
    fn check(&self, what: &str) {
        let g = &self.bytes()[self.cap..];
        if let Some(i) = g.iter().position(|&b| b != GUARD_BYTE) {
            panic!("{what}: write past the {}-byte buffer at +{i}", self.cap);
        }
    }
}

/// One `va_list` slot kind of a scanf format.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Slot {
    Ptr,
    Size,
}

/// The arguments a scanf format consumes, in order (the walk of scan.rs `format_ok` and `run`,
/// which take them in format order and stop at the first failed conversion): a pointer for every
/// conversion that stores, and after the `%s %S %c %C %[` pointers of the secure forms an
/// `unsigned` buffer size. None: a format Wine would read past the NUL of (declined).
fn scan_slots(f: &[u32], secure: bool) -> Option<Vec<Slot>> {
    let at = |i: usize| f.get(i).copied().unwrap_or(0);
    let mut v = Vec::new();
    let mut i = 0;
    while at(i) != 0 {
        if at(i) != u32::from(b'%') {
            i += 1;
            continue;
        }
        i += 1;
        let mut suppress = false;
        if at(i) == u32::from(b'*') {
            suppress = true;
            i += 1;
        }
        loop {
            while (0x30..=0x39).contains(&at(i)) {
                i += 1;
            }
            match at(i) {
                0x68 | 0x6a | 0x77 | 0x4c | 0x7a => {}
                0x6c => {
                    if at(i + 1) == 0x6c {
                        i += 1;
                    }
                }
                0x49 => {
                    if (at(i + 1) == 0x36 && at(i + 2) == 0x34)
                        || (at(i + 1) == 0x33 && at(i + 2) == 0x32)
                    {
                        i += 2;
                    }
                }
                _ => break,
            }
            i += 1;
        }
        let ty = at(i);
        match ty {
            0 => return None,
            0x70 | 0x50 | 0x78 | 0x58 | 0x6f | 0x75 | 0x64 | 0x69 | 0x65 | 0x45 | 0x66 | 0x67
            | 0x47 | 0x6e => {
                if !suppress {
                    v.push(Slot::Ptr);
                }
            }
            0x73 | 0x53 | 0x63 | 0x43 | 0x5b => {
                if !suppress {
                    v.push(Slot::Ptr);
                    if secure {
                        v.push(Slot::Size);
                    }
                }
                if ty == 0x5b {
                    i += 1;
                    if at(i) == u32::from(b'^') {
                        i += 1;
                    }
                    if at(i) == u32::from(b']') {
                        i += 1;
                    }
                    while at(i) != 0 && at(i) != u32::from(b']') {
                        if at(i + 1) == u32::from(b'-') && at(i + 2) != 0 && at(i + 2) != 0x5d {
                            i += 2;
                        }
                        i += 1;
                    }
                    if at(i) == 0 {
                        return None;
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    Some(v)
}

/// scanf: `vmmate_crt::scan::vsscanf` with ucrtbase options (secure from the input) or the
/// msvcrt dialect, narrow or wide, a finite or -1 length.
/// Input: flags, options, len (u16), 16 bytes of size choices, then format NUL input.
pub fn scanf(data: &[u8]) {
    let mut r = R::new(data);
    let flags = r.u8();
    if flags & 1 != 0 {
        scanf_as::<u16>(flags, &mut r);
    } else {
        scanf_as::<u8>(flags, &mut r);
    }
}

fn scanf_as<C: Unit>(flags: u8, r: &mut R<'_>) {
    let options = u64::from(r.u8());
    let len16 = r.u16();
    let sizes: Vec<u8> = (0..16).map(|_| r.u8()).collect();
    let rest = r.rest();
    let (fb, ib) = match rest.iter().position(|&b| b == 0) {
        Some(z) => (&rest[..z], &rest[z + 1..]),
        None => (rest, &[][..]),
    };
    let fmt = cstr::<C>(fb);
    let input = cstr::<C>(ib);
    let dp = if flags & 2 != 0 { b',' } else { b'.' };
    let c_ctype = flags & 4 == 0;
    let opts = if flags & 8 != 0 {
        scan::ScanOpts::ucrtbase(options, dp, c_ctype)
    } else {
        scan::ScanOpts::msvcrt(options & 1 != 0, dp, c_ctype)
    };
    // a finite length may pass the NUL: the contract is "readable up to its NUL or len units"
    let len = if flags & 16 != 0 {
        usize::MAX
    } else {
        usize::from(len16)
    };
    let codes: Vec<u32> = fmt.iter().map(|c| c.code()).collect();
    let Some(slots) = scan_slots(&codes, opts.secure) else {
        // SAFETY: the format is NUL-terminated and the input readable to its NUL; no arguments
        // are read (the call must decline before any conversion).
        let r =
            unsafe { scan::vsscanf(input.as_ptr(), len, fmt.as_ptr(), core::ptr::null(), opts) };
        assert_eq!(r, None, "scanf ran a format that reads past its NUL");
        return;
    };
    // every store of an unsecured conversion is bounded by the input (one unit per input unit,
    // wide at most 2 bytes) plus its NUL; numbers store at most 8 bytes
    let cap = (input.len() + 2) * 2 + 16;
    let mut bufs: Vec<Buf> = Vec::new();
    let mut va: Vec<usize> = Vec::with_capacity(slots.len() + 4);
    for (k, s) in slots.iter().enumerate() {
        match s {
            Slot::Ptr => {
                let mut b = Buf::new(cap, 0x5a);
                va.push(b.ptr() as usize);
                bufs.push(b);
            }
            Slot::Size => {
                // in units of the widest destination (2 bytes), never above the buffer
                let units = cap / 2;
                let sel = sizes[k % sizes.len()];
                va.push(match sel & 3 {
                    0 => usize::from(sel >> 2 & 1),
                    1 => units,
                    _ => 1 + usize::from(sel >> 2) % units,
                });
            }
        }
    }
    va.extend([0, 0, 0, 0]);
    // SAFETY: format and input NUL-terminated; every argument slot the format names is an owned
    // buffer of cap bytes or a size within it.
    let ret = unsafe { scan::vsscanf(input.as_ptr(), len, fmt.as_ptr(), va.as_ptr().cast(), opts) };
    for b in &bufs {
        b.check("scanf");
    }
    if let Some(n) = ret {
        assert!(n >= -1 && n <= slots.len() as i32, "scanf returned {n}");
    }
}

const SCRATCH: usize = 8;
const SCRATCH_BYTES: usize = 64;

/// printf `_s`: `fmt::vsnprintf_s` (ucrtbase options, msvcrt, or with the count choice's top bit
/// msvcr100..120's dialect, which also runs `legacy_vsnprintf`, the faces' `_vsnprintf`) narrow and
/// wide, and ucrtbase `common_vsprintf_s`, with size and count from the input (`_TRUNCATE` included). Every
/// argument slot is the address of a NUL-terminated, zero-padded scratch buffer, so every
/// conversion (`%s %ls %p %d %n %f`, `*` widths) is memory-safe by contract.
/// Input: flags, options (u64), size (u16), count choice, count (u16), then format NUL text.
pub fn printf_s(data: &[u8]) {
    let mut r = R::new(data);
    let flags = r.u8();
    if flags & 1 != 0 {
        printf_as::<u16>(flags, &mut r);
    } else {
        printf_as::<u8>(flags, &mut r);
    }
}

fn printf_as<C: Unit>(flags: u8, r: &mut R<'_>) {
    let options = r.u64() & fmt::UCRT_MASK;
    let size = usize::from(r.u16() % 4096);
    let csel = r.u8();
    let c16 = usize::from(r.u16());
    let count = match csel % 6 {
        0 => usize::MAX,
        1 => size.wrapping_sub(1),
        2 => size,
        3 => size + 1,
        4 => 0,
        _ => c16,
    };
    let rest = r.rest();
    let (fb, tb) = match rest.iter().position(|&b| b == 0) {
        Some(z) => (&rest[..z], &rest[z + 1..]),
        None => (rest, &[][..]),
    };
    let fmt = cstr::<C>(fb);
    let mut scratch: Vec<Buf> = (0..SCRATCH)
        .map(|i| {
            let mut b = Buf::new(SCRATCH_BYTES, 0);
            let text = tb.chunks(24).nth(i).unwrap_or(b"x");
            for (d, &s) in b.bytes_mut().iter_mut().zip(text) {
                *d = if s == 0 { b'x' } else { s };
            }
            b
        })
        .collect();
    let addrs: Vec<usize> = scratch.iter_mut().map(|b| b.ptr() as usize).collect();
    // a conversion takes at most 4 slots (i386 `%*.*f`) and is at least 2 units long
    let va: Vec<usize> = (0..4 * fmt.len() + 16)
        .map(|i| addrs[i % SCRATCH])
        .collect();
    let fi = FloatInfo {
        decimal_point: if flags & 0x20 != 0 { b',' } else { b'.' },
        three_digit_exp: flags & 0x10 != 0,
    };
    let float_on = flags & 8 != 0;
    let float = move || float_on.then_some(fi);
    let report = |_e: i32| {};
    let unit = size_of::<C>();
    let api = (flags >> 1) & 3;
    if api == 2 && !C::WIDE {
        let mut out = Buf::new(size, 0x5a);
        let count_on = flags & 0x40 != 0;
        let count_output = move || count_on;
        let wine = |_o: u64, _n: usize| None;
        let env = SafeEnv {
            report: &report,
            errno: &report,
            count_output: &count_output,
            wine_c99: &wine,
            float: &float,
        };
        let s = if flags & 0x80 != 0 {
            core::ptr::null_mut()
        } else {
            out.ptr()
        };
        // SAFETY: s is NULL or writable for size bytes; the format NUL-terminated; every slot a
        // scratch address.
        let ret = unsafe {
            fmt::common_vsprintf_s(
                options,
                s,
                size,
                fmt.as_ptr().cast(),
                va.as_ptr().cast(),
                &env,
            )
        };
        out.check("common_vsprintf_s");
        if let Some(n) = ret
            && n >= 0
        {
            let n = n as usize;
            assert!(n < size, "common_vsprintf_s returned {n} for {size} bytes");
            assert_eq!(out.bytes()[n], 0, "common_vsprintf_s: no NUL at {n}");
        }
    } else {
        let legacy = csel & 0x80 != 0;
        let d = if legacy {
            Dialect::legacy(MSVCR[usize::from(csel >> 5 & 3) % 3])
        } else if api == 1 {
            Dialect::Msvcrt
        } else {
            Dialect::Ucrt(options)
        };
        if legacy {
            let mut out = Buf::new(size * unit, 0x5a);
            // SAFETY: as below, size units.
            let ret = unsafe {
                fmt::legacy_vsnprintf::<C>(
                    out.ptr().cast(),
                    size,
                    fmt.as_ptr(),
                    va.as_ptr().cast(),
                    d,
                    &float,
                )
            };
            out.check("legacy_vsnprintf");
            if let Some(n) = ret {
                assert!(n >= -1, "legacy_vsnprintf returned {n}");
                assert!(
                    n < 0 || (n as usize) <= size,
                    "legacy_vsnprintf returned {n} for {size} units"
                );
            }
        }
        let mut out = Buf::new(size * unit, 0x5a);
        // SAFETY: as above, size units.
        let ret = unsafe {
            fmt::vsnprintf_s::<C>(
                out.ptr().cast(),
                size,
                count,
                fmt.as_ptr(),
                va.as_ptr().cast(),
                d,
                &report,
                &float,
            )
        };
        out.check("vsnprintf_s");
        if let Some(n) = ret
            && n >= 0
        {
            let n = n as usize;
            assert!(n < size, "vsnprintf_s returned {n} for {size} units");
            let b = out.bytes();
            // every success is terminated, a %c that overflows included (native, not Wine:
            // decided 2026-11-05)
            assert!(
                b[n * unit..(n + 1) * unit].iter().all(|&x| x == 0),
                "vsnprintf_s: no NUL at {n}"
            );
        }
    }
    for b in &scratch {
        b.check("printf scratch (%n)");
    }
}

/// strtod / strtof / wcstod and the strtol family (`num`), random bases, both dialects.
/// Input: flags, base, then the string.
pub fn num(data: &[u8]) {
    let mut r = R::new(data);
    let flags = r.u8();
    let base = r.u8();
    let s = r.rest();
    if flags & 1 != 0 {
        num_as::<u16>(flags, base, s);
    } else {
        num_as::<u8>(flags, base, s);
    }
}

fn num_as<C: Unit + num::NumUnit>(flags: u8, base: u8, s: &[u8]) {
    let s = cstr::<C>(s);
    let len = s.len() - 1;
    let dp = if flags & 2 != 0 { b',' } else { b'.' };
    let ucrt = flags & 4 != 0;
    let cc = flags & 8 == 0;
    let c_ctype = move || cc;
    // crt2::strtoi declines every other base before the parser
    let base = match base % 36 {
        1 => 0,
        b => u32::from(b),
    };
    // SAFETY: a NUL-terminated string.
    unsafe {
        match (flags >> 4) % 6 {
            0 => {
                if let Some(p) = num::strtod(s.as_ptr(), dp, ucrt, c_ctype) {
                    assert!(p.end <= len, "strtod end {} > {len}", p.end);
                }
            }
            1 => {
                // ucrtbase's strtof, or msvcr120's (the msvcrt grammar)
                if let Some(p) = num::strtof_with(s.as_ptr(), dp, ucrt, c_ctype) {
                    assert!(p.end <= len, "strtof end {} > {len}", p.end);
                }
            }
            2 | 3 => {
                let signed = (flags >> 4) % 6 == 2;
                if let Some(p) = num::strtoi(s.as_ptr(), base, signed, c_ctype) {
                    assert!(p.end <= len, "strtoi end {} > {len}", p.end);
                    let c = num::clamp_long(p, flags & 0x80 != 0);
                    assert_eq!(c.end, p.end);
                }
            }
            4 => {
                let _ = num::atoi_wrapping(s.as_ptr(), c_ctype, flags & 0x80 != 0);
            }
            _ => {
                let a = num::strtod(s.as_ptr(), dp, true, c_ctype);
                let b = num::strtod(s.as_ptr(), dp, false, c_ctype);
                assert_eq!(
                    a.is_some(),
                    b.is_some(),
                    "strtod declines differ by dialect"
                );
            }
        }
    }
}

/// A `Tm` field: a small value near the field's range, or any i32.
fn field(r: &mut R<'_>, scale: i32) -> i32 {
    let sel = r.u8();
    if sel & 0x80 != 0 {
        r.u32() as i32
    } else {
        (i32::from(sel) - 8) * scale
    }
}

fn fuzz_tm(r: &mut R<'_>) -> Tm {
    Tm {
        tm_sec: field(r, 1),
        tm_min: field(r, 1),
        tm_hour: field(r, 1),
        tm_mday: field(r, 1),
        tm_mon: field(r, 1),
        tm_year: field(r, 9),
        tm_wday: field(r, 1),
        tm_yday: field(r, 3),
        tm_isdst: field(r, 1),
    }
}

/// strftime / wcsftime with fuzzed `Tm` fields and max, gmtime64 / mkgmtime64 on fuzzed values.
/// Input: flags, then per op its fields, then the format.
pub fn time(data: &[u8]) {
    let mut r = R::new(data);
    let flags = r.u8();
    let ucrt = flags & 2 != 0;
    let v = ver(flags >> 5, ucrt);
    match (flags >> 2) % 3 {
        0 => {
            let tm = fuzz_tm(&mut r);
            let max = usize::from(r.u16() % 2048);
            let f = r.rest();
            if flags & 1 != 0 {
                strftime_as::<u16>(&tm, max, f, v);
            } else {
                strftime_as::<u8>(&tm, max, f, v);
            }
        }
        1 => {
            let raw = r.u64() as i64;
            let secs = if flags & 0x80 != 0 {
                raw.rem_euclid(time::MAX_TIME64 + 1_700_000) - 50_000
            } else {
                raw
            };
            if let Some(tm) = time::gmtime64_v(secs, v) {
                assert!((0..60).contains(&tm.tm_sec) && (0..12).contains(&tm.tm_mon));
                assert!((1..=31).contains(&tm.tm_mday) && (0..7).contains(&tm.tm_wday));
                let mut back = tm;
                if secs >= 0 && (70..=1100).contains(&tm.tm_year) {
                    assert_eq!(
                        time::mkgmtime64(&mut back),
                        Some(secs),
                        "mkgmtime64(gmtime64({secs}))"
                    );
                    assert_eq!(back, tm, "mkgmtime64 rewrote a normalised tm");
                }
            }
        }
        _ => {
            let mut tm = fuzz_tm(&mut r);
            if let Some(t) = time::mkgmtime64(&mut tm)
                && t >= 0
                && let Some(g) = time::gmtime64(t, true)
            {
                assert_eq!(g, tm, "gmtime64(mkgmtime64(tm)) != the normalised tm");
            }
        }
    }
}

fn strftime_as<C: Unit>(tm: &Tm, max: usize, f: &[u8], v: Ver) {
    let fmt = cstr::<C>(f);
    let unit = size_of::<C>();
    let mut out = Buf::new(max * unit, 0x5a);
    // SAFETY: out writable for max units; the format NUL-terminated.
    let r = unsafe { time::strftime_v::<C>(out.ptr().cast(), max, fmt.as_ptr(), tm, v) };
    out.check("strftime");
    if let Some(r) = r {
        assert!(r.ret <= max, "strftime returned {} for {max}", r.ret);
    }
}

/// The comparator's state: the table it may be handed, and its mode.
struct CmpState {
    lo: usize,
    hi: usize,
    size: usize,
    key: usize,
    consistent: bool,
    rng: u64,
    calls: u64,
}

thread_local! {
    static CMP: RefCell<CmpState> = const {
        RefCell::new(CmpState { lo: 0, hi: 0, size: 1, key: 0, consistent: true, rng: 0, calls: 0 })
    };
}

fn compare(a: *const c_void, b: *const c_void) -> i32 {
    CMP.with(|c| {
        let mut st = c.borrow_mut();
        st.calls += 1;
        assert!(st.calls < 50_000_000, "comparator called 5e7 times");
        let el = |p: *const c_void| {
            let a = p as usize;
            let ok =
                a == st.key || (a >= st.lo && a < st.hi && (a - st.lo).is_multiple_of(st.size));
            assert!(ok, "comparator handed {a:#x}, not an element");
            // SAFETY: an element of the live table or the key (checked above), size bytes.
            unsafe { core::slice::from_raw_parts(p.cast::<u8>(), st.size) }
        };
        let (x, y) = (el(a), el(b));
        if st.consistent {
            return x.cmp(y) as i32;
        }
        st.rng ^= st.rng << 13;
        st.rng ^= st.rng >> 7;
        st.rng ^= st.rng << 17;
        match st.rng % 5 {
            0 => i32::MIN,
            1 => i32::MAX,
            2 => 0,
            _ => (st.rng >> 32) as i32,
        }
    })
}

unsafe extern "C" fn cmp_c(a: *const c_void, b: *const c_void) -> i32 {
    compare(a, b)
}

unsafe extern "C" fn cmp_s(ctx: *mut c_void, a: *const c_void, b: *const c_void) -> i32 {
    assert_eq!(ctx as usize, CTX, "qsort_s/bsearch_s context");
    compare(a, b)
}

const CTX: usize = 0x5afe;

/// qsort / qsort_s / bsearch_s with fuzzed element size, count and data, and a consistent or
/// inconsistent comparator. Input: flags, size, count (u16), rng seed (u32), key, then the data.
pub fn sort(data: &[u8]) {
    crt2::set_on(true);
    let mut r = R::new(data);
    let flags = r.u8();
    let size = usize::from(r.u8());
    let n16 = usize::from(r.u16());
    let seed = u64::from(r.u32()) | 1;
    let keyb: Vec<u8> = (0..size).map(|_| r.u8()).collect();
    let mut table = r.rest().to_vec();
    let consistent = flags & 1 == 0;
    let overflow = flags & 0x80 != 0 && size > 1;
    let n = if size == 0 {
        n16
    } else if overflow {
        // n * size overflows: Wine's qsort_s returns at once, the table untouched
        usize::MAX / size + 1
    } else {
        n16.min(table.len() / size)
    };
    let used = if size == 0 || overflow { 0 } else { n * size };
    let before = table.clone();
    let base = table.as_mut_ptr();
    CMP.with(|c| {
        *c.borrow_mut() = CmpState {
            lo: base as usize,
            hi: base as usize + used,
            size: size.max(1),
            key: keyb.as_ptr() as usize,
            consistent,
            rng: seed,
            calls: 0,
        }
    });
    let ctx = CTX as *mut c_void;
    let elems = |t: &[u8]| -> Vec<Vec<u8>> {
        let mut v: Vec<Vec<u8>> = t[..used].chunks(size).map(<[u8]>::to_vec).collect();
        v.sort();
        v
    };
    let op = (flags >> 1) % 3;
    if op < 2 {
        // SAFETY: base holds n elements of size bytes (or n * size overflows, which returns
        // before any access).
        let ret = unsafe {
            if op == 0 {
                crt2::qsort(base.cast(), n, size, Some(cmp_c))
            } else {
                crt2::qsort_s(base.cast(), n, size, Some(cmp_s), ctx)
            }
        };
        if size == 0 {
            assert_eq!(ret, None, "qsort with size 0 served");
            return;
        }
        if overflow {
            assert_eq!(table, before, "an overflowing qsort touched the table");
            return;
        }
        assert_eq!(elems(&table), elems(&before), "qsort lost elements");
        let t = &table[..used];
        if consistent {
            assert!(
                t.chunks(size)
                    .zip(t.chunks(size).skip(1))
                    .all(|(a, b)| a <= b),
                "qsort did not sort"
            );
        }
        return;
    }
    if size == 0 || overflow {
        // SAFETY: no element exists (n 0), only the size check runs.
        let ret = unsafe {
            crt2::bsearch_s(keyb.as_ptr().cast(), base.cast(), 0, size, Some(cmp_s), ctx)
        };
        assert!(size != 0 || ret.is_none(), "bsearch_s with size 0 served");
        return;
    }
    if consistent {
        let v = elems(&table);
        table[..used].copy_from_slice(&v.concat());
    }
    // SAFETY: base holds n elements of size bytes.
    let p =
        unsafe { crt2::bsearch_s(keyb.as_ptr().cast(), base.cast(), n, size, Some(cmp_s), ctx) }
            .expect("bsearch_s declined");
    if !p.is_null() {
        let a = p as usize;
        let lo = base as usize;
        assert!(
            a >= lo && a < lo + used && (a - lo).is_multiple_of(size),
            "bsearch_s returned {a:#x}, not an element"
        );
        if consistent {
            assert_eq!(
                &table[a - lo..a - lo + size],
                &keyb[..],
                "bsearch_s: not the key"
            );
        }
    } else if consistent {
        assert!(
            !table[..used].chunks(size).any(|e| e == &keyb[..]),
            "bsearch_s missed the key"
        );
    }
}

/// Seed inputs per target (`wine_fuzz --seeds` writes them; the corpus starts from these).
pub fn seeds(name: &str) -> Vec<Vec<u8>> {
    let cat = |head: &[u8], body: &[&[u8]]| {
        let mut v = head.to_vec();
        for (i, b) in body.iter().enumerate() {
            if i > 0 {
                v.push(0);
            }
            v.extend_from_slice(b);
        }
        v
    };
    let mut out = Vec::new();
    match name {
        "scanf" => {
            let fmts: &[(&[u8], &[u8])] = &[
                (b"%d %s %c", b"12 hello x"),
                (b"%5[a-z]%n%lf", b"abcdefg1.5e3"),
                (b"%I64x %hhd %ls %S", b"ffffffffff 300 wide str"),
                (b"%*d%3c%[^,],%e", b"42abc rest,1e-400"),
                (
                    b"%p %z %Iu %llu %lld",
                    b"deadbeef 5 7 18446744073709551615 -9",
                ),
                (b"%[]a-]%10S%2C", b"]]-a  longerthanten zz"),
            ];
            for (f, i) in fmts {
                for flags in [0u8, 1, 8, 9, 16, 25, 2, 6] {
                    for opt in [0u8, 1] {
                        let mut h = vec![flags, opt, 8, 0];
                        h.extend([1, 2, 3, 5, 9, 0x10, 0x20, 0x41, 0, 1, 2, 3, 4, 5, 6, 7]);
                        out.push(cat(&h, &[f, i]));
                    }
                }
            }
        }
        "printf_s" => {
            let fmts: &[&[u8]] = &[
                b"%s %d %x %p",
                b"%-10.3s|%ls|%5c|%%",
                b"%f %e %g %a %.3f",
                b"%*d %.*s %#o %+lld",
                b"%I64u %hhd %zu %n",
                b"%#.20Lg %-#30.10a %C %S",
            ];
            for f in fmts {
                for flags in [0u8, 1, 2, 3, 4, 8, 9, 0x2a, 0x58] {
                    for (size, csel) in [(16u16, 0u8), (4, 2), (64, 5), (1, 1), (0, 0), (8, 3)] {
                        let mut h = vec![flags, 0, 0, 0, 0, 0, 0, 0, 0];
                        h.extend_from_slice(&size.to_le_bytes());
                        h.extend_from_slice(&[csel, 7, 0]);
                        out.push(cat(&h, &[f, b"scratch text one", b"two"]));
                    }
                }
            }
        }
        "num" => {
            let strs: &[&[u8]] = &[
                b"  -1.5e300",
                b"0x1.fffffffffffffp1023",
                b"1e-400",
                b"inf nan(123) INFINITY",
                b"0x7fffffffffffffff",
                b"-9223372036854775809",
                b"0777 zz",
                b"1,5",
                b"\xa01234",
                b"123456789012345678901234567890e-10",
            ];
            for s in strs {
                for flags in [0u8, 1, 4, 6, 8, 0x10, 0x20, 0x31, 0xb0, 0x40, 0x50] {
                    for base in [0u8, 10, 16, 35, 2] {
                        out.push(cat(&[flags, base], &[s]));
                    }
                }
            }
        }
        "time" => {
            let fmts: &[&[u8]] = &[
                b"%a %A %b %B %c %d %H %I %j %m %M %p %S %U %w %W %x %X %y %Y %z %Z %%",
                b"%#c %#x %#d %e %F %T %D %R %g %G %V %u %h %n %t %C",
                b"%Ec %Oy %#Y",
            ];
            for f in fmts {
                for flags in [0u8, 1, 2, 3] {
                    for max in [0u16, 1, 10, 200, 2000] {
                        let mut h = vec![flags, 38, 28, 20, 28, 21, 0x80, 0xff, 0xff, 0xff, 0x7f];
                        h.extend([8 + 3, 9, 9, 9]);
                        h.extend_from_slice(&max.to_le_bytes());
                        out.push(cat(&h, &[f]));
                    }
                }
            }
            for flags in [4u8, 6, 0x84, 0x86, 8, 10] {
                for v in [0u64, 1, 0x7_9340_6fff, u64::MAX, 951_782_400, 1 << 63] {
                    let mut h = vec![flags];
                    h.extend_from_slice(&v.to_le_bytes());
                    h.extend([38, 28, 20, 28, 21, 8 + 12, 9, 9, 9]);
                    out.push(h);
                }
            }
        }
        "sort" => {
            for flags in [0u8, 1, 2, 3, 4, 5, 0x80, 0x84] {
                for size in [1u8, 3, 4, 8, 13, 0] {
                    let mut h = vec![flags, size, 200, 0, 1, 2, 3, 4];
                    h.extend((0..size).map(|i| i & 7));
                    h.extend((0..600u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8 & 7));
                    out.push(h);
                }
            }
        }
        _ => {}
    }
    out
}
