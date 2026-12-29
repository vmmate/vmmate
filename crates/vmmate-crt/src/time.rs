// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-crt/LICENSE)
//! Time conversion and formatting (docs/designs/crt-complete.md): the cores of
//! `_gmtime64_s` / `_gmtime32_s`, `_mkgmtime64` / `_mkgmtime32` and `strftime` / `wcsftime` /
//! `_strftime_l` / `_wcsftime_l`, ported step for step from Wine 11.0 (dlls/msvcrt/time.c; the
//! reference engine's CrossOver 26.3 is Wine 11.0; its strftime code is Wine 9.0's), so the
//! fields, the return value, the errno and the bytes left in the caller's buffer are Wine's.
//!
//! The calendar is Wine's own (`FileTimeToSystemTime` / `SystemTimeToFileTime`: ntdll's
//! `RtlTimeToTimeFields` and `RtlTimeFieldsToTime`, the ReactOS day-count formulas) in pure
//! integer arithmetic: no Windows call, no lock, no time-zone state.
//!
//! The formatter serves the "C" LC_TIME ([`C_TIME`], Wine's `cloc_time_data`): the face declines
//! any other thread or `_locale_t` LC_TIME. Declined (None: the face forwards to Wine's copy,
//! which reports it), always decided before anything is written:
//! - every check Wine answers with the invalid-parameter handler (`MSVCRT_CHECK_PMT`: a field out
//!   of range, an unknown conversion, a NULL string, a zero size);
//! - `%z` and `%Z` (the process time zone, `_tzset`);
//! - a format unit outside ASCII (narrow: Wine asks `_isleadbyte_l` of LC_CTYPE, and ucrtbase
//!   converts through LC_TIME's code page; wide: Wine also tests the low byte for a lead byte).

use crate::fmt::Unit;

pub const ERANGE: i32 = 34;

/// Windows' `struct tm` (nine `int`s on every face).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tm {
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    pub tm_mday: i32,
    pub tm_mon: i32,
    pub tm_year: i32,
    pub tm_wday: i32,
    pub tm_yday: i32,
    pub tm_isdst: i32,
}

const TICKSPERSEC: i64 = 10_000_000;
const SECSPERDAY: i64 = 86_400;
const SECS_1601_TO_1970: i64 = (369 * 365 + 89) * SECSPERDAY;
const TICKS_1601_TO_1970: i64 = SECS_1601_TO_1970 * TICKSPERSEC;
/// `_MAX__TIME64_T` (0x793406fff): 3001-01-01 07:59:59 UTC, the end of year 3000 in Pacific time.
pub const MAX_TIME64: i64 = 0x7_9340_6fff;

const MONTH_LENGTHS: [[i32; 12]; 2] = [
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
    [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
];

fn is_leap(y: i32) -> bool {
    y % 4 == 0 && (y % 100 != 0 || y % 400 == 0)
}

/// Kernelbase's `SYSTEMTIME` as `FileTimeToSystemTime` fills it.
struct SysTime {
    year: i32,
    month: i32,
    day: i32,
    hour: i32,
    minute: i32,
    second: i32,
    weekday: i32,
}

/// ntdll's `RtlTimeToTimeFields` for a non-negative time (`FileTimeToSystemTime` refuses a
/// negative one): the ReactOS formulas, March-based years. Its `long` intermediates are 32-bit
/// on Windows and never overflow for a 63-bit tick count (at most 10 675 199 days).
fn time_fields(ticks: i64) -> SysTime {
    debug_assert!(ticks >= 0);
    let time = ticks / TICKSPERSEC;
    let mut days = time / SECSPERDAY;
    let mut sid = time % SECSPERDAY;
    let hour = sid / 3600;
    sid %= 3600;
    let weekday = (1 + days) % 7;
    let cleaps = (3 * ((4 * days + 1227) / (365 * 400 + 97)) + 3) / 4;
    days += 28188 + cleaps;
    let years = (20 * days - 2442) / (5 * (365 * 4 + 1));
    let yearday = days - (years * (365 * 4 + 1)) / 4;
    let months = (64 * yearday) / 1959;
    let (month, year) = if months < 14 {
        (months - 1, years + 1524)
    } else {
        (months - 13, years + 1525)
    };
    SysTime {
        year: year as i32,
        month: month as i32,
        day: (yearday - (1959 * months) / 64) as i32,
        hour: hour as i32,
        minute: (sid / 60) as i32,
        second: (sid % 60) as i32,
        weekday: weekday as i32,
    }
}

/// ntdll's `RtlTimeFieldsToTime` for midnight of the first of `month` (1..12) in `year`
/// (>= 1601): the only call Wine's `mktime_helper` makes, always with valid fields.
fn first_of_month_ticks(year: i32, month: i32) -> i64 {
    let (month, year) = if month < 3 {
        (month + 13, year - 1)
    } else {
        (month + 1, year)
    };
    let cleaps = (3 * (year / 100) + 3) / 4;
    let day = (36525 * year) / 100 - cleaps + (1959 * month) / 64 + 1 - 584_817;
    i64::from(day) * SECSPERDAY * TICKSPERSEC
}

fn fill_tm(tm: &mut Tm, st: &SysTime) {
    tm.tm_sec = st.second;
    tm.tm_min = st.minute;
    tm.tm_hour = st.hour;
    tm.tm_mday = st.day;
    tm.tm_mon = st.month - 1;
    tm.tm_year = st.year - 1900;
    tm.tm_wday = st.weekday;
    let lengths = &MONTH_LENGTHS[usize::from(is_leap(st.year))];
    tm.tm_yday = lengths[..(st.month - 1) as usize].iter().sum::<i32>() + st.day - 1;
    tm.tm_isdst = 0;
}

/// The `_gmtime64_s` result for `secs`; None (the face forwards: Wine writes every field -1 and
/// returns EINVAL) outside the DLL's range. Wine 11 (dlls/msvcrt/time.c `MIN_GMTIME64_TIME` /
/// `MAX_GMTIME64_TIME`): msvcrt.dll accepts 0..=`_MAX__TIME64_T`, ucrtbase.dll
/// -43200..=`_MAX__TIME64_T` + 1605600 (Wine 9 had msvcrt's range in every DLL). `_gmtime32_s` is
/// Wine's widening call of `_gmtime64_s`: `gmtime64(i64::from(t), ucrt)`.
pub fn gmtime64(secs: i64, ucrt: bool) -> Option<Tm> {
    gmtime64_v(secs, crate::vcrt::Ver::of_ucrt(ucrt))
}

/// [`gmtime64`] for the DLL of version `v` (msvcr100..120: -43200..=`_MAX__TIME64_T` + 46800;
/// [`crate::vcrt::Ver::gmtime64_range`]).
pub fn gmtime64_v(secs: i64, v: crate::vcrt::Ver) -> Option<Tm> {
    let (lo, hi) = v.gmtime64_range();
    if secs < lo || secs > hi {
        return None;
    }
    let mut tm = Tm::default();
    fill_tm(
        &mut tm,
        &time_fields(secs * TICKSPERSEC + TICKS_1601_TO_1970),
    );
    Some(tm)
}

/// `_mkgmtime64(tm)`: Wine's `mktime_helper(tm, FALSE)`, every path matched. `tm` is normalised as
/// Wine does it: the month folded into the year first, then the seconds, minutes, hours and days
/// added as FILETIME ticks to the first of that month, every field read back from the sum and
/// `tm_isdst` 0. -1 means Wine's EINVAL (the face sets errno): a year (after the month fold)
/// outside 1970..=3000 (only `tm_mon` is rewritten then), or a sum before the epoch (all fields
/// already rewritten); every success is >= 0. The tick sum wraps as Wine's 64-bit arithmetic does
/// in practice. `_mkgmtime32` is `_mkgmtime64` narrowed, -1 when it does not fit (errno untouched).
///
/// Declined (None, `tm` untouched): a sum before 1601 (Wine's `FileTimeToSystemTime` fails and sets the thread's
/// last error), and `tm_mday` `INT_MIN` (`tm_mday - 1` overflows `int` in Wine).
pub fn mkgmtime64(tm: &mut Tm) -> Option<i64> {
    let mut year = i64::from(tm.tm_year) + i64::from(tm.tm_mon / 12);
    let mut mon = tm.tm_mon % 12;
    if mon < 0 {
        mon += 12;
        year -= 1;
    }
    if !(70..=1100).contains(&year) {
        tm.tm_mon = mon;
        return Some(-1);
    }
    let mday = tm.tm_mday.checked_sub(1)?;
    let t = first_of_month_ticks(year as i32 + 1900, mon + 1)
        .wrapping_add(i64::from(tm.tm_sec).wrapping_mul(TICKSPERSEC))
        .wrapping_add(i64::from(tm.tm_min).wrapping_mul(60 * TICKSPERSEC))
        .wrapping_add(i64::from(tm.tm_hour).wrapping_mul(3600 * TICKSPERSEC))
        .wrapping_add(i64::from(mday).wrapping_mul(SECSPERDAY * TICKSPERSEC));
    if t < 0 {
        return None;
    }
    fill_tm(tm, &time_fields(t));
    if t < TICKS_1601_TO_1970 {
        return Some(-1);
    }
    Some((t - TICKS_1601_TO_1970) / TICKSPERSEC)
}

/// An LC_TIME's `__lc_time_data` as the formatter reads it (ASCII strings).
pub struct TimeData<'a> {
    pub short_wday: [&'a [u8]; 7],
    pub wday: [&'a [u8]; 7],
    pub short_mon: [&'a [u8]; 12],
    pub mon: [&'a [u8]; 12],
    pub am: &'a [u8],
    pub pm: &'a [u8],
    pub short_date: &'a [u8],
    pub date: &'a [u8],
    pub time: &'a [u8],
    /// Wine's `time_data == &cloc_time_data` (ucrtbase's fixed `%c` and `%r`).
    pub cloc: bool,
}

/// Wine's `cloc_time_data` (dlls/msvcrt/locale.c), the "C" LC_TIME.
pub const C_TIME: TimeData<'static> = TimeData {
    short_wday: [b"Sun", b"Mon", b"Tue", b"Wed", b"Thu", b"Fri", b"Sat"],
    wday: [
        b"Sunday",
        b"Monday",
        b"Tuesday",
        b"Wednesday",
        b"Thursday",
        b"Friday",
        b"Saturday",
    ],
    short_mon: [
        b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov",
        b"Dec",
    ],
    mon: [
        b"January",
        b"February",
        b"March",
        b"April",
        b"May",
        b"June",
        b"July",
        b"August",
        b"September",
        b"October",
        b"November",
        b"December",
    ],
    am: b"AM",
    pm: b"PM",
    short_date: b"MM/dd/yy",
    date: b"dddd, MMMM dd, yyyy",
    time: b"HH:mm:ss",
    cloc: true,
};

/// A served `strftime` call: what it returns, and the errno to set (0: none).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StrftimeResult {
    pub ret: usize,
    pub errno: i32,
}

enum Fail {
    Range,
    Decline,
}

type Step = Result<(), Fail>;

/// One `strftime_impl` output buffer: `str` and `max` (`cap`). Writes land only below `wlim`: 0 for
/// the dry run that decides the outcome, `max` for the real pass, and the caller's size when
/// msvcrt's `wcsftime` formats `4 * max` and keeps the first `max` units.
struct Out<U> {
    p: *mut U,
    cap: usize,
    wlim: usize,
    ucrt: bool,
}

impl<U: Unit> Out<U> {
    fn w(&mut self, i: usize, c: u8) {
        if i < self.wlim {
            // SAFETY: `wlim` is at most the caller's writable size.
            unsafe { *self.p.add(i) = U::of(c) };
        }
    }

    /// `*str = 0; *_errno() = ERANGE`.
    fn range(&mut self) -> Fail {
        self.w(0, 0);
        Fail::Range
    }

    /// `strftime_nstr`: up to `len` units of `src`, ERANGE at the end of the buffer.
    fn nstr(&mut self, pos: &mut usize, src: &[u8], len: usize) -> Step {
        for &c in src.iter().take(len) {
            if *pos >= self.cap {
                return Err(self.range());
            }
            self.w(*pos, c);
            *pos += 1;
        }
        Ok(())
    }

    /// `strftime_int`: `_snprintf(str + pos, max - pos, "%0*d", prec, v)` after the range check
    /// (declined), with `_snprintf`'s legacy truncation: the leading part that fits is written,
    /// the terminator only when there is room, and -1 (ERANGE) when the number does not fit.
    fn int(&mut self, pos: &mut usize, v: i32, prec: usize, lo: i32, hi: i32) -> Step {
        if v < lo || v > hi {
            return Err(Fail::Decline);
        }
        let mut d = [0u8; 10];
        let (mut n, mut x) = (0, v as u32);
        loop {
            d[n] = b'0' + (x % 10) as u8;
            n += 1;
            x /= 10;
            if x == 0 {
                break;
            }
        }
        let len = n.max(prec);
        let room = self.cap - *pos;
        for i in 0..len.min(room) {
            self.w(*pos + i, if i < len - n { b'0' } else { d[len - 1 - i] });
        }
        if len < room {
            self.w(*pos + len, 0);
        }
        if len > room {
            return Err(self.range());
        }
        *pos += len;
        Ok(())
    }

    /// `if(ret < max) str[ret++] = c;`
    fn sep(&mut self, pos: &mut usize, c: u8) {
        if *pos < self.cap {
            self.w(*pos, c);
            *pos += 1;
        }
    }

    /// `str[ret++] = c` where Wine's loop guarantees `ret < max`.
    fn put(&mut self, pos: &mut usize, c: u8) {
        self.w(*pos, c);
        *pos += 1;
    }

    fn max_seconds(&self) -> i32 {
        if self.ucrt { 60 } else { 59 }
    }

    /// `strftime_format`: an LC_TIME picture (`short_date`, `date`, `time`: runs of d, M, y, h,
    /// H, m, s, t/a/A and quoted text).
    fn picture(&mut self, pos: &mut usize, tm: &Tm, td: &TimeData<'_>, f: &[u8]) -> Step {
        let mut i = 0;
        while i < f.len() {
            let c = f[i];
            let mut count = 1;
            while i + count < f.len() && f[i + count] == c {
                count += 1;
            }
            let rest = &f[i..];
            let p = if count == 1 { 0 } else { 2 };
            match c {
                b'\'' => {
                    if count % 2 != 0 {
                        i += count;
                        let mut k = 0;
                        while i + k < f.len() && f[i + k] != b'\'' {
                            k += 1;
                        }
                        self.nstr(pos, &f[i..], k)?;
                        if i + k < f.len() {
                            k += 1;
                        }
                        count = k;
                    }
                }
                b'd' => {
                    if count > 2 && !(0..=6).contains(&tm.tm_wday) {
                        return Err(Fail::Decline);
                    }
                    match count {
                        1 | 2 => self.int(pos, tm.tm_mday, p, 1, 31)?,
                        3 => self.nstr(pos, td.short_wday[tm.tm_wday as usize], usize::MAX)?,
                        _ => {
                            self.nstr(pos, rest, count - 4)?;
                            self.nstr(pos, td.wday[tm.tm_wday as usize], usize::MAX)?;
                        }
                    }
                }
                b'M' => {
                    if count > 2 && !(0..=11).contains(&tm.tm_mon) {
                        return Err(Fail::Decline);
                    }
                    match count {
                        1 | 2 => self.int(pos, tm.tm_mon.wrapping_add(1), p, 1, 12)?,
                        3 => self.nstr(pos, td.short_mon[tm.tm_mon as usize], usize::MAX)?,
                        _ => {
                            self.nstr(pos, rest, count - 4)?;
                            self.nstr(pos, td.mon[tm.tm_mon as usize], usize::MAX)?;
                        }
                    }
                }
                b'y' => {
                    let ok = if self.ucrt {
                        (-1900..=8099).contains(&tm.tm_year)
                    } else {
                        tm.tm_year >= 0
                    };
                    if count > 1 && !ok {
                        return Err(Fail::Decline);
                    }
                    let year = tm.tm_year.wrapping_add(1900);
                    match count {
                        1 => self.nstr(pos, rest, 1)?,
                        2 | 3 => {
                            self.nstr(pos, rest, count - 2)?;
                            self.int(pos, year % 100, 2, 0, 99)?;
                        }
                        _ => {
                            self.nstr(pos, rest, count - 4)?;
                            self.int(pos, year, 4, 0, 9999)?;
                        }
                    }
                }
                b'h' => {
                    if !(0..=23).contains(&tm.tm_hour) {
                        return Err(Fail::Decline);
                    }
                    if count > 2 {
                        self.nstr(pos, rest, count - 2)?;
                    }
                    self.int(pos, (tm.tm_hour + 11) % 12 + 1, p, 1, 12)?;
                }
                b'H' | b'm' | b's' => {
                    if count > 2 {
                        self.nstr(pos, rest, count - 2)?;
                    }
                    let (v, hi) = match c {
                        b'H' => (tm.tm_hour, 23),
                        b'm' => (tm.tm_min, 59),
                        _ => (tm.tm_sec, self.max_seconds()),
                    };
                    self.int(pos, v, p, 0, hi)?;
                }
                b'a' | b'A' | b't' => {
                    if !(0..=23).contains(&tm.tm_hour) {
                        return Err(Fail::Decline);
                    }
                    let s = if tm.tm_hour < 12 { td.am } else { td.pm };
                    let n = if c == b't' && count == 1 {
                        1
                    } else {
                        usize::MAX
                    };
                    self.nstr(pos, s, n)?;
                }
                _ => self.nstr(pos, rest, count)?,
            }
            i += count;
        }
        Ok(())
    }

    fn hour_ok(tm: &Tm) -> Step {
        if (0..=23).contains(&tm.tm_hour) {
            Ok(())
        } else {
            Err(Fail::Decline)
        }
    }

    fn wday_ok(tm: &Tm) -> Step {
        if (0..=6).contains(&tm.tm_wday) {
            Ok(())
        } else {
            Err(Fail::Decline)
        }
    }

    fn mon_ok(tm: &Tm) -> Step {
        if (0..=11).contains(&tm.tm_mon) {
            Ok(())
        } else {
            Err(Fail::Decline)
        }
    }

    /// `strftime_impl` over `fmt` (the units before its terminator).
    fn run<F: Unit>(&mut self, fmt: &[F], tm: &Tm, td: &TimeData<'_>) -> Result<usize, Fail> {
        let year = tm.tm_year.wrapping_add(1900);
        let year_ok = || {
            if (0..=9999).contains(&year) {
                Ok(())
            } else {
                Err(Fail::Decline)
            }
        };
        let max = self.cap;
        let ucrt = self.ucrt;
        let (mut ret, mut i) = (0, 0);
        while i < fmt.len() && ret < max {
            let c = fmt[i].code();
            if c >= 0x80 {
                return Err(Fail::Decline);
            }
            if c != u32::from(b'%') {
                self.put(&mut ret, c as u8);
                i += 1;
                continue;
            }
            i += 1;
            let alt = fmt.get(i).is_some_and(|u| u.code() == u32::from(b'#'));
            if alt {
                i += 1;
            }
            let p2 = if alt { 0 } else { 2 };
            let f = match fmt.get(i).map(|u| u.code()) {
                Some(f) if f < 0x80 => f as u8,
                _ => return Err(Fail::Decline),
            };
            match f {
                b'c' if ucrt && td.cloc && !alt => {
                    let mut sub = Out {
                        p: self.p.wrapping_add(ret),
                        cap: max - ret,
                        wlim: self.wlim.saturating_sub(ret),
                        ucrt,
                    };
                    ret += sub.run(b"%a %b %e %T %Y".as_slice(), tm, td)?;
                }
                b'c' => {
                    self.picture(&mut ret, tm, td, if alt { td.date } else { td.short_date })?;
                    self.sep(&mut ret, b' ');
                    self.picture(&mut ret, tm, td, td.time)?;
                }
                b'x' => {
                    self.picture(&mut ret, tm, td, if alt { td.date } else { td.short_date })?
                }
                b'X' => self.picture(&mut ret, tm, td, td.time)?,
                b'a' | b'A' => {
                    Self::wday_ok(tm)?;
                    let w = tm.tm_wday as usize;
                    self.nstr(
                        &mut ret,
                        if f == b'a' {
                            td.short_wday[w]
                        } else {
                            td.wday[w]
                        },
                        usize::MAX,
                    )?;
                }
                b'b' | b'B' => {
                    Self::mon_ok(tm)?;
                    let m = tm.tm_mon as usize;
                    self.nstr(
                        &mut ret,
                        if f == b'b' {
                            td.short_mon[m]
                        } else {
                            td.mon[m]
                        },
                        usize::MAX,
                    )?;
                }
                b'h' if ucrt => {
                    Self::mon_ok(tm)?;
                    self.nstr(&mut ret, td.short_mon[tm.tm_mon as usize], usize::MAX)?;
                }
                b'C' if ucrt => {
                    year_ok()?;
                    self.int(&mut ret, year / 100, p2, 0, 99)?;
                }
                b'd' => self.int(&mut ret, tm.tm_mday, p2, 1, 31)?,
                b'D' if ucrt => {
                    year_ok()?;
                    self.int(&mut ret, tm.tm_mon.wrapping_add(1), p2, 1, 12)?;
                    self.sep(&mut ret, b'/');
                    self.int(&mut ret, tm.tm_mday, p2, 1, 31)?;
                    self.sep(&mut ret, b'/');
                    self.int(&mut ret, year % 100, p2, 0, 99)?;
                }
                b'e' if ucrt => {
                    self.int(&mut ret, tm.tm_mday, p2, 1, 31)?;
                    // Wine reads back str[ret-2]: the tens digit, '0' below 10
                    if !alt && tm.tm_mday < 10 {
                        self.w(ret - 2, b' ');
                    }
                }
                b'F' if ucrt => {
                    self.int(&mut ret, year, if alt { 0 } else { 4 }, 0, 9999)?;
                    self.sep(&mut ret, b'-');
                    self.int(&mut ret, tm.tm_mon.wrapping_add(1), p2, 1, 12)?;
                    self.sep(&mut ret, b'-');
                    self.int(&mut ret, tm.tm_mday, p2, 1, 31)?;
                }
                b'g' | b'G' | b'V' if ucrt => {
                    if f != b'V' {
                        year_ok()?;
                    }
                    let mut iso_year = year;
                    let wd = if tm.tm_wday != 0 { tm.tm_wday } else { 7 };
                    let mut iso_days = tm.tm_yday.wrapping_sub(wd).wrapping_add(4);
                    if iso_days < 0 {
                        iso_year = iso_year.wrapping_sub(1);
                        iso_days = iso_days.wrapping_add(365 + i32::from(is_leap(iso_year)));
                    } else if iso_days >= 365 + i32::from(is_leap(iso_year)) {
                        iso_days -= 365 + i32::from(is_leap(iso_year));
                        iso_year = iso_year.wrapping_add(1);
                    }
                    match f {
                        b'G' => self.int(&mut ret, iso_year, 4, 0, 9999)?,
                        b'g' => self.int(&mut ret, iso_year % 100, 2, 0, 99)?,
                        _ => self.int(&mut ret, iso_days / 7 + 1, p2, 0, 53)?,
                    }
                }
                b'H' => self.int(&mut ret, tm.tm_hour, p2, 0, 23)?,
                b'I' => {
                    Self::hour_ok(tm)?;
                    self.int(&mut ret, (tm.tm_hour + 11) % 12 + 1, p2, 1, 12)?;
                }
                b'j' => self.int(
                    &mut ret,
                    tm.tm_yday.wrapping_add(1),
                    if alt { 0 } else { 3 },
                    1,
                    366,
                )?,
                b'm' => self.int(&mut ret, tm.tm_mon.wrapping_add(1), p2, 1, 12)?,
                b'M' => self.int(&mut ret, tm.tm_min, p2, 0, 59)?,
                b'n' if ucrt => self.put(&mut ret, b'\n'),
                b'p' => {
                    Self::hour_ok(tm)?;
                    self.nstr(
                        &mut ret,
                        if tm.tm_hour < 12 { td.am } else { td.pm },
                        usize::MAX,
                    )?;
                }
                b'r' if ucrt && td.cloc => {
                    Self::hour_ok(tm)?;
                    self.int(&mut ret, (tm.tm_hour + 11) % 12 + 1, p2, 1, 12)?;
                    self.sep(&mut ret, b':');
                    self.int(&mut ret, tm.tm_min, p2, 0, 59)?;
                    self.sep(&mut ret, b':');
                    self.int(&mut ret, tm.tm_sec, p2, 0, self.max_seconds())?;
                    self.sep(&mut ret, b' ');
                    self.nstr(
                        &mut ret,
                        if tm.tm_hour < 12 { td.am } else { td.pm },
                        usize::MAX,
                    )?;
                }
                b'r' if ucrt => self.picture(&mut ret, tm, td, td.time)?,
                b'R' if ucrt => {
                    self.int(&mut ret, tm.tm_hour, p2, 0, 23)?;
                    self.sep(&mut ret, b':');
                    self.int(&mut ret, tm.tm_min, p2, 0, 59)?;
                }
                b'S' => self.int(&mut ret, tm.tm_sec, p2, 0, self.max_seconds())?,
                b't' if ucrt => self.put(&mut ret, b'\t'),
                b'T' if ucrt => {
                    self.int(&mut ret, tm.tm_hour, p2, 0, 23)?;
                    self.sep(&mut ret, b':');
                    self.int(&mut ret, tm.tm_min, p2, 0, 59)?;
                    self.sep(&mut ret, b':');
                    self.int(&mut ret, tm.tm_sec, p2, 0, self.max_seconds())?;
                }
                b'u' if ucrt => {
                    Self::wday_ok(tm)?;
                    self.int(
                        &mut ret,
                        if tm.tm_wday != 0 { tm.tm_wday } else { 7 },
                        0,
                        1,
                        7,
                    )?;
                }
                b'w' => self.int(&mut ret, tm.tm_wday, 0, 0, 6)?,
                b'y' => {
                    if ucrt {
                        year_ok()?;
                    } else if year < 1900 {
                        return Err(Fail::Decline);
                    }
                    self.int(&mut ret, year % 100, p2, 0, 99)?;
                }
                b'Y' => self.int(&mut ret, year, if alt { 0 } else { 4 }, 0, 9999)?,
                b'U' | b'W' => {
                    Self::wday_ok(tm)?;
                    if !(0..=365).contains(&tm.tm_yday) {
                        return Err(Fail::Decline);
                    }
                    let first = if f == b'U' {
                        tm.tm_wday
                    } else if tm.tm_wday == 0 {
                        6
                    } else {
                        tm.tm_wday - 1
                    };
                    let w = tm.tm_yday / 7 + i32::from(first <= tm.tm_yday % 7);
                    self.int(&mut ret, w, p2, 0, 53)?;
                }
                b'%' => self.put(&mut ret, b'%'),
                _ => return Err(Fail::Decline),
            }
            i += 1;
        }
        if ret == max {
            return Err(self.range());
        }
        self.w(ret, 0);
        Ok(ret)
    }
}

/// `strftime` / `_strftime_l` (`C` = `u8`) and `wcsftime` / `_wcsftime_l` (`u16`) of the face
/// (`ucrt`: ucrtbase.dll, `_MSVCR_VER` 140, else msvcrt.dll, 0) in the "C" LC_TIME. None
/// (decline) for a NULL pointer, a zero `max` and every case in the module notes, before
/// anything is written.
///
/// # Safety
/// `out` is NULL or writable for `max` units; `fmt` is NULL or a NUL-terminated string.
pub unsafe fn strftime<C: Unit>(
    out: *mut C,
    max: usize,
    fmt: *const C,
    tm: &Tm,
    ucrt: bool,
) -> Option<StrftimeResult> {
    // SAFETY: the caller's contract.
    unsafe { strftime_v(out, max, fmt, tm, crate::vcrt::Ver::of_ucrt(ucrt)) }
}

/// [`strftime`] of the DLL of version `v` (msvcr100..120: msvcrt.dll's conversions, the UCRT's
/// wide paths; crt-complete.md §7.2).
///
/// # Safety
/// As [`strftime`].
pub unsafe fn strftime_v<C: Unit>(
    out: *mut C,
    max: usize,
    fmt: *const C,
    tm: &Tm,
    v: crate::vcrt::Ver,
) -> Option<StrftimeResult> {
    if fmt.is_null() {
        return None;
    }
    // SAFETY: the caller's string.
    let fmt = unsafe { core::slice::from_raw_parts(fmt, C::len(fmt)) };
    // SAFETY: the caller's buffer.
    unsafe { strftime_with_v(out, max, fmt, tm, &C_TIME, v) }
}

/// [`strftime`] with an explicit LC_TIME (Wine's `_Strftime` / `_Wcsftime` `time_data`) and the
/// format as a slice. What Wine leaves in `out`, per DLL and width:
/// - msvcrt `strftime`, ucrtbase `wcsftime`: `strftime_impl` formats straight into `out`, so an
///   ERANGE leaves the leading part that fit with `out[0]` = 0 (in ucrtbase's C-locale `%c` the
///   inner call's terminator lands at its own start instead: Wine recurses with `str + ret`);
/// - ucrtbase `strftime`: `strftime_helper` sets `out[0]` = 0, formats into a wide temporary of
///   `max` units and converts back, so a failure leaves only `out[0]` = 0;
/// - msvcrt `wcsftime`: `wcsftime_helper` runs the narrow formatter into `4 * max` bytes (an empty
///   string when it fails) and `_mbstowcs_l`s it into `max` units: at most `max` units, the
///   terminator only when it fits, that count returned.
///
/// # Safety
/// As [`strftime`].
pub unsafe fn strftime_with<C: Unit>(
    out: *mut C,
    max: usize,
    fmt: &[C],
    tm: &Tm,
    td: &TimeData<'_>,
    ucrt: bool,
) -> Option<StrftimeResult> {
    // SAFETY: the caller's contract.
    unsafe { strftime_with_v(out, max, fmt, tm, td, crate::vcrt::Ver::of_ucrt(ucrt)) }
}

/// [`strftime_with`] of the DLL of version `v`: the UCRT's paths (narrow through a wide
/// temporary, wide direct) from `_MSVCR_VER` 100 on, its C99 conversions only from 140.
///
/// # Safety
/// As [`strftime`].
pub unsafe fn strftime_with_v<C: Unit>(
    out: *mut C,
    max: usize,
    fmt: &[C],
    tm: &Tm,
    td: &TimeData<'_>,
    v: crate::vcrt::Ver,
) -> Option<StrftimeResult> {
    if out.is_null() || max == 0 {
        return None;
    }
    let (ucrt, wide_paths) = (v.ucrt(), v.strftime_wide());
    let mbstowcs = C::WIDE && !wide_paths;
    let cap = if mbstowcs { max.checked_mul(4)? } else { max };
    let pass = |wlim| {
        Out {
            p: out,
            cap,
            wlim,
            ucrt,
        }
        .run(fmt, tm, td)
    };
    match pass(0) {
        Err(Fail::Decline) => None,
        Err(Fail::Range) => {
            if mbstowcs || (wide_paths && !C::WIDE) {
                // SAFETY: max >= 1 units of the caller's buffer.
                unsafe { *out = C::of(0) };
            } else {
                let _ = pass(max);
            }
            Some(StrftimeResult {
                ret: 0,
                errno: ERANGE,
            })
        }
        Ok(n) => {
            let _ = pass(max);
            Some(StrftimeResult {
                ret: n.min(max),
                errno: 0,
            })
        }
    }
}

#[cfg(test)]
mod tests;
