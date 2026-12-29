// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! A cross-process cache of Wine's time zone result (patch 0023).
//!
//! Every Wine process asks for the dynamic time zone once while kernelbase attaches
//! (`init_locale` -> `GetDynamicTimeZoneInformation`). Wine's ntdll answers it by loading the
//! host's zone rules (the first `localtime`, ~1.5 ms under Rosetta), binary-searching the
//! year's daylight-saving changes, then scanning `HKLM\...\Time Zones` (~800 wineserver round
//! trips) for the entry that matches; kernelbase then loads `tzres.dll` twice for the display
//! names. 6.6-7.3 ms per process, the same answer in every one of them.
//!
//! The answer depends only on: the host zone (the `TZ` variable and the zone file libc
//! loads), the local year and Wine's "bias" at the time of the call, and the content of the
//! `Time Zones` subtree; the display names also on the thread/user/system languages and
//! `tzres.dll`. A *record* holds the answer together with all of these:
//! - [`host_id`]: `TZ` plus the link target and the stat (device, inode, size, times) of
//!   every file libc may load for it (`/etc/localtime`, or the named zone file): a tzdata
//!   update or a zone change on the Mac gives another identity;
//! - the subtree's content hash, computed by wineserver (patch 0023, a private `enum_key`
//!   class), so any change under `Time Zones` (a value, a key, a volatile key) invalidates;
//! - a validity window `[from, until)` in UTC seconds within which libc's local year, UTC
//!   offset, daylight flag and zone abbreviation are those of the recording time, ending one
//!   day before the next offset change ([`window`]): Wine's bias formula
//!   (`mktime(gmtime(t)) - t`) can only move within ~15 h of a change, so a hit needs only
//!   `time()`, not the zone rules;
//! - display names per (machine, 5 language ids, `tzres.dll` size and write time).
//!
//! The C side (ntdll's `system.c`) reads and writes the record as a registry value and does
//! all registry access; this module only builds, validates and searches records. Anything
//! malformed is a miss, and a miss runs Wine's code unchanged.

/// Record layout version; bump when Wine's time zone code or this layout changes.
pub const VERSION: u32 = 1;
const MAGIC: u32 = u32::from_le_bytes(*b"MVTZ");
/// `sizeof(RTL_DYNAMIC_TIME_ZONE_INFORMATION)`.
pub const TZI_LEN: usize = 432;
const HEADER: usize = 48;
/// Bytes of a record without names.
pub const RECORD_BASE: usize = HEADER + TZI_LEN;
/// One names entry: machine u32, 5 language ids u32, tzres size u64, tzres mtime i64,
/// standard name [u16; 32], daylight name [u16; 32].
pub const NAMES_ENTRY: usize = 4 + 20 + 16 + 128;
/// Bytes of an entry that identify it (everything before the names).
const NAMES_KEY: usize = 40;
pub const MAX_NAMES: usize = 8;
/// Largest record.
pub const RECORD_MAX: usize = RECORD_BASE + MAX_NAMES * NAMES_ENTRY;
const DAY: i64 = 86_400;
/// Wine's bias can differ from the steady one within `|offset| + 1 h` (<= 15 h) of an offset
/// change; the window keeps a full day away from any.
const MARGIN: i64 = DAY;
/// How far ahead the window may reach (the year ends within it anyway).
const HORIZON: i64 = 400 * DAY;

fn mix(h: u64, v: u64) -> u64 {
    let h = (h ^ v
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(h << 6)
        .wrapping_add(h >> 2))
    .wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^ (h >> 33)
}

fn mix_bytes(mut h: u64, b: &[u8]) -> u64 {
    h = mix(h, b.len() as u64);
    for c in b.chunks(8) {
        let mut w = [0u8; 8];
        w[..c.len()].copy_from_slice(c);
        h = mix(h, u64::from_le_bytes(w));
    }
    h
}

/// A NUL-terminated path in a stack buffer.
struct Path {
    buf: [u8; 1024],
    len: usize,
}

impl Path {
    fn of(parts: &[&[u8]]) -> Option<Path> {
        let mut p = Path {
            buf: [0; 1024],
            len: 0,
        };
        for part in parts {
            if part.contains(&0) || p.len + part.len() >= p.buf.len() {
                return None;
            }
            p.buf[p.len..p.len + part.len()].copy_from_slice(part);
            p.len += part.len();
        }
        Some(p)
    }
}

/// Mix in what `path` is: its symlink target if it is a link (the zone name for
/// `/etc/localtime`) and the stat of the file it finally resolves to (device, inode, size,
/// times: a tzdata update installs new files under a new version directory). Two system
/// calls; `realpath` would walk every component (~0.3 ms under Rosetta in the sandbox).
fn mix_file(h: u64, path: &Path) -> u64 {
    let mut link = [0u8; 1024];
    // SAFETY: path is NUL-terminated; readlink writes at most link.len() bytes.
    let n = unsafe {
        libc::readlink(
            path.buf.as_ptr().cast(),
            link.as_mut_ptr().cast(),
            link.len(),
        )
    };
    let mut h = if n >= 0 {
        mix_bytes(mix(h, 3), &link[..n as usize])
    } else {
        mix(h, 4)
    };
    // SAFETY: stat is plain data; stat(2) fills it.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `path.buf` is NUL-terminated and `st` is a live stat buffer.
    if unsafe { libc::stat(path.buf.as_ptr().cast(), &mut st) } != 0 {
        return mix(h, 0x6e6f7374);
    }
    h = mix(h, st.st_dev as u64);
    for v in [
        st.st_ino,
        st.st_size as u64,
        st.st_mtime as u64,
        st.st_mtime_nsec as u64,
        st.st_ctime as u64,
        st.st_ctime_nsec as u64,
    ] {
        h = mix(h, v);
    }
    h
}

/// Identity of the host zone as libc's `localtime` sees it: `TZ` (unset, empty or its
/// value) and every zone file libc may load for it. Never 0.
pub fn host_id() -> u64 {
    let mut h = mix(0x6d76_747a, VERSION as u64);
    // SAFETY: getenv returns NULL or a NUL-terminated string owned by the environment.
    let tz = unsafe { libc::getenv(c"TZ".as_ptr()) };
    let tz: Option<&[u8]> =
        // SAFETY: `tz` is non-null here, so it is getenv's NUL-terminated string.
        (!tz.is_null()).then(|| unsafe { core::ffi::CStr::from_ptr(tz) }.to_bytes());
    h = match tz {
        None => mix(h, 1),
        Some(v) => mix_bytes(mix(h, 2), v),
    };
    if let Some(p) = Path::of(&[b"/etc/localtime"]) {
        h = mix_file(h, &p);
    }
    if let Some(v) = tz {
        let name = v.strip_prefix(b":").unwrap_or(v);
        if name.first() == Some(&b'/') {
            if let Some(p) = Path::of(&[name]) {
                h = mix_file(h, &p);
            }
        } else if !name.is_empty() {
            for dir in [&b"/var/db/timezone/zoneinfo/"[..], b"/usr/share/zoneinfo/"] {
                if let Some(p) = Path::of(&[dir, name]) {
                    h = mix_file(h, &p);
                }
            }
        }
    }
    h.max(1)
}

/// What libc's local time says at `t` that Wine's result can depend on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Local {
    year: i32,
    zone: Zone,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Zone {
    gmtoff: i64,
    isdst: i32,
    abbr: [u8; 16],
}

fn local(t: i64) -> Option<Local> {
    let tt = t as libc::time_t;
    // SAFETY: tm is plain data; localtime_r fills it.
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    // SAFETY: `tt` and `tm` are live locals; localtime_r writes only into `tm`.
    if unsafe { libc::localtime_r(&tt, &mut tm) }.is_null() {
        return None;
    }
    let mut abbr = [0u8; 16];
    if !tm.tm_zone.is_null() {
        // SAFETY: tm_zone points to a NUL-terminated abbreviation owned by libc.
        let z = unsafe { core::ffi::CStr::from_ptr(tm.tm_zone) }.to_bytes();
        let n = z.len().min(15);
        abbr[..n].copy_from_slice(&z[..n]);
    }
    Some(Local {
        year: tm.tm_year,
        zone: Zone {
            gmtoff: tm.tm_gmtoff as i64,
            isdst: tm.tm_isdst,
            abbr,
        },
    })
}

/// First second in `(lo, hi]` where `differs` holds, given it does not at `lo` and does at
/// `hi`.
fn first_change(mut lo: i64, mut hi: i64, differs: impl Fn(i64) -> Option<bool>) -> Option<i64> {
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if differs(mid)? {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

/// End of the validity window of a result computed at `now`: the first second at which the
/// local year changes, or one day before the zone's offset/daylight flag/abbreviation next
/// changes, whichever is first. `None` when `now` itself is within a day after a change (no
/// record then: Wine's bias may still move) or the zone rules cannot be read. Assumes, as
/// tzdata does, that no zone changes twice within a day.
pub fn window(now: i64) -> Option<i64> {
    // SAFETY: tzset only (re)loads libc's zone state.
    unsafe { tzset() };
    let s0 = local(now)?;
    if local(now - MARGIN)?.zone != s0.zone {
        return None;
    }
    let mut year_end: Option<i64> = None;
    let mut t = now;
    while t < now + HORIZON {
        let t2 = t + DAY;
        let s = local(t2)?;
        if s.zone != s0.zone {
            let c = first_change(t, t2, |x| Some(local(x)?.zone != s0.zone))?;
            if year_end.is_none() && local(c - 1)?.year != s0.year {
                year_end = Some(first_change(t, c - 1, |x| Some(local(x)?.year != s0.year))?);
            }
            let until = (c - MARGIN).min(year_end.unwrap_or(i64::MAX));
            return (until > now).then_some(until);
        }
        if year_end.is_none() && s.year != s0.year {
            year_end = Some(first_change(t, t2, |x| Some(local(x)?.year != s0.year))?);
        }
        if let Some(y) = year_end
            && t2 >= y + MARGIN
        {
            return (y > now).then_some(y);
        }
        t = t2;
    }
    let until = year_end.unwrap_or(now + HORIZON);
    (until > now).then_some(until)
}

unsafe extern "C" {
    /// POSIX `tzset` (not in the `libc` crate for this target).
    fn tzset();
}

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// A UTF-16 string field of `units` units holds a NUL.
fn has_nul(b: &[u8], units: usize) -> bool {
    b[..units * 2].chunks(2).any(|c| c == [0, 0])
}

/// The plausibility checks Wine's own result always passes.
fn tzi_ok(t: &[u8]) -> bool {
    let bias = rd32(t, 0) as i32;
    let date_ok = |o: usize| {
        let w = |i: usize| u16::from_le_bytes([t[o + 2 * i], t[o + 2 * i + 1]]);
        w(1) <= 12 && w(2) <= 6 && w(3) <= 31 && w(4) <= 23 && w(5) <= 59 && w(6) <= 59
    };
    (-1440..=1440).contains(&bias)
        && has_nul(&t[4..68], 32)
        && date_ok(68)
        && has_nul(&t[88..152], 32)
        && date_ok(152)
        && has_nul(&t[172..428], 128)
}

/// Structure of a record (`None` if malformed): its names count.
fn parse(rec: &[u8]) -> Option<usize> {
    if rec.len() < RECORD_BASE
        || rd32(rec, 0) != MAGIC
        || rd32(rec, 4) != VERSION
        || rd32(rec, 40) as usize != TZI_LEN
    {
        return None;
    }
    let n = rd32(rec, 44) as usize;
    if n > MAX_NAMES || rec.len() != RECORD_BASE + n * NAMES_ENTRY {
        return None;
    }
    if (rd64(rec, 24) as i64) >= (rd64(rec, 32) as i64) || !tzi_ok(&rec[HEADER..RECORD_BASE]) {
        return None;
    }
    for i in 0..n {
        let e = &rec[RECORD_BASE + i * NAMES_ENTRY..][..NAMES_ENTRY];
        if !has_nul(&e[NAMES_KEY..], 32) || !has_nul(&e[NAMES_KEY + 64..], 32) {
            return None;
        }
    }
    Some(n)
}

/// Build a record (no names) into `out`; its length, or 0 if it does not fit or the result
/// is not one Wine produces.
pub fn make(out: &mut [u8], host: u64, tree: u64, from: i64, until: i64, tzi: &[u8]) -> usize {
    if out.len() < RECORD_BASE || tzi.len() != TZI_LEN || from >= until || !tzi_ok(tzi) {
        return 0;
    }
    out[0..4].copy_from_slice(&MAGIC.to_le_bytes());
    out[4..8].copy_from_slice(&VERSION.to_le_bytes());
    out[8..16].copy_from_slice(&host.to_le_bytes());
    out[16..24].copy_from_slice(&tree.to_le_bytes());
    out[24..32].copy_from_slice(&from.to_le_bytes());
    out[32..40].copy_from_slice(&until.to_le_bytes());
    out[40..44].copy_from_slice(&(TZI_LEN as u32).to_le_bytes());
    out[44..48].copy_from_slice(&0u32.to_le_bytes());
    out[HEADER..RECORD_BASE].copy_from_slice(tzi);
    RECORD_BASE
}

/// Whether `rec` is a well-formed record for this host identity and `Time Zones` content and
/// covers `now`; if so, its result and window.
pub fn check(rec: &[u8], host: u64, tree: u64, now: i64) -> Option<(&[u8], i64, i64)> {
    parse(rec)?;
    let (from, until) = (rd64(rec, 24) as i64, rd64(rec, 32) as i64);
    (rd64(rec, 8) == host && rd64(rec, 16) == tree && from <= now && now < until)
        .then(|| (&rec[HEADER..RECORD_BASE], from, until))
}

/// The display names (standard then daylight, 64 bytes each) of the entry whose identifying
/// part equals `key` (an entry's first 40 bytes).
pub fn names_get<'a>(rec: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let n = parse(rec)?;
    if key.len() != NAMES_KEY {
        return None;
    }
    (0..n)
        .map(|i| &rec[RECORD_BASE + i * NAMES_ENTRY..][..NAMES_ENTRY])
        .find(|e| &e[..NAMES_KEY] == key)
        .map(|e| &e[NAMES_KEY..])
}

/// Add or replace (same identifying part) a names entry; the oldest goes when full. New
/// record length, or 0 if `rec[..len]` is malformed or the entry is.
pub fn names_put(rec: &mut [u8], len: usize, entry: &[u8]) -> usize {
    if len > rec.len() || entry.len() != NAMES_ENTRY || rec.len() < RECORD_MAX {
        return 0;
    }
    let Some(mut n) = parse(&rec[..len]) else {
        return 0;
    };
    if !has_nul(&entry[NAMES_KEY..], 32) || !has_nul(&entry[NAMES_KEY + 64..], 32) {
        return 0;
    }
    let at = |i: usize| RECORD_BASE + i * NAMES_ENTRY;
    if let Some(i) = (0..n).find(|&i| rec[at(i)..at(i) + NAMES_KEY] == entry[..NAMES_KEY]) {
        rec.copy_within(at(i + 1)..at(n), at(i));
        n -= 1;
    } else if n == MAX_NAMES {
        rec.copy_within(at(1)..at(n), at(0));
        n -= 1;
    }
    rec[at(n)..at(n + 1)].copy_from_slice(entry);
    n += 1;
    rec[44..48].copy_from_slice(&(n as u32).to_le_bytes());
    at(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tzi() -> [u8; TZI_LEN] {
        let mut t = [0u8; TZI_LEN];
        t[0..4].copy_from_slice(&(-60i32).to_le_bytes());
        for (i, c) in "@tzres.dll,-1".encode_utf16().enumerate() {
            t[4 + 2 * i..6 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        t[70] = 10; // StandardDate.wMonth
        t[154] = 3; // DaylightDate.wMonth
        for (i, c) in "W. Europe Standard Time".encode_utf16().enumerate() {
            t[172 + 2 * i..174 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
        t
    }

    fn entry(lang: u8, name: &str) -> [u8; NAMES_ENTRY] {
        let mut e = [0u8; NAMES_ENTRY];
        e[0] = 64;
        e[4] = lang;
        for (i, c) in name.encode_utf16().enumerate() {
            e[NAMES_KEY + 2 * i..NAMES_KEY + 2 * i + 2].copy_from_slice(&c.to_le_bytes());
        }
        e
    }

    #[test]
    fn record_round_trip_and_validation() {
        let mut rec = [0u8; RECORD_MAX];
        let len = make(&mut rec, 7, 9, 100, 200, &tzi());
        assert_eq!(len, RECORD_BASE);
        let (t, from, until) = check(&rec[..len], 7, 9, 150).unwrap();
        assert_eq!((t, from, until), (&tzi()[..], 100, 200));
        assert!(check(&rec[..len], 8, 9, 150).is_none(), "other host");
        assert!(
            check(&rec[..len], 7, 10, 150).is_none(),
            "other Time Zones content"
        );
        assert!(check(&rec[..len], 7, 9, 99).is_none(), "before the window");
        assert!(check(&rec[..len], 7, 9, 200).is_none(), "after the window");
        assert!(check(&rec[..len - 1], 7, 9, 150).is_none(), "truncated");
        // every single-byte change of the header or an unterminated name is rejected or
        // still describes a valid record (never a panic)
        for i in 0..len {
            let mut r = rec;
            r[i] ^= 0x5a;
            let _ = check(&r[..len], 7, 9, 150);
            let _ = names_get(&r[..len], &[0; NAMES_KEY]);
        }
        let mut bad = tzi();
        for b in &mut bad[172..428] {
            *b = b'A';
        }
        assert_eq!(
            make(&mut rec, 7, 9, 100, 200, &bad),
            0,
            "unterminated key name"
        );
        assert_eq!(make(&mut rec, 7, 9, 200, 200, &tzi()), 0, "empty window");
    }

    #[test]
    fn names_put_get_replace_evict() {
        let mut rec = [0u8; RECORD_MAX];
        let mut len = make(&mut rec, 1, 2, 0, 10, &tzi());
        let a = entry(1, "Central European Standard Time");
        assert!(names_get(&rec[..len], &a[..NAMES_KEY]).is_none());
        len = names_put(&mut rec, len, &a);
        assert_eq!(len, RECORD_BASE + NAMES_ENTRY);
        assert_eq!(
            names_get(&rec[..len], &a[..NAMES_KEY]).unwrap(),
            &a[NAMES_KEY..]
        );
        let a2 = entry(1, "Other");
        len = names_put(&mut rec, len, &a2);
        assert_eq!(len, RECORD_BASE + NAMES_ENTRY, "same key replaces");
        assert_eq!(
            names_get(&rec[..len], &a2[..NAMES_KEY]).unwrap(),
            &a2[NAMES_KEY..]
        );
        for l in 2..=9 {
            len = names_put(&mut rec, len, &entry(l, "x"));
        }
        assert_eq!(len, RECORD_MAX);
        assert!(
            names_get(&rec[..len], &a[..NAMES_KEY]).is_none(),
            "oldest evicted"
        );
        assert!(names_get(&rec[..len], &entry(9, "x")[..NAMES_KEY]).is_some());
        assert!(check(&rec[..len], 1, 2, 5).is_some());
        let mut unterminated = entry(3, "");
        for b in &mut unterminated[NAMES_KEY..NAMES_KEY + 64] {
            *b = b'A';
        }
        assert_eq!(names_put(&mut rec, len, &unterminated), 0);
    }

    /// Runs the `#[ignore]`d test `name` of this test binary in a child process whose
    /// environment has `TZ` = `tz` (None: unset) and returns its output. Changing `TZ` in this
    /// process instead (setenv) would race other test threads' getenv (netns, vm, spare): a data
    /// race in libc, which `std::env::set_var`'s safety contract rules out.
    fn in_child(name: &str, tz: Option<&str>) -> String {
        let exe = std::env::current_exe().expect("test binary");
        let mut c = std::process::Command::new(exe);
        c.args([
            "--exact",
            &format!("tz::tests::{name}"),
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ]);
        c.env(CHILD, "1");
        match tz {
            Some(v) => c.env("TZ", v),
            None => c.env_remove("TZ"),
        };
        let out = c.output().expect("run the test binary");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{name} with TZ {tz:?}: {}\n{text}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    /// Set in the child processes of [`in_child`]; the child-only tests do nothing without it.
    const CHILD: &str = "VMM_TZ_TEST_CHILD";

    fn is_child() -> bool {
        std::env::var_os(CHILD).is_some()
    }

    /// The child's `host_id()` (printed by `child_host_id`).
    fn host_id_with(tz: Option<&str>) -> u64 {
        let out = in_child("child_host_id", tz);
        let v = out
            .lines()
            .find_map(|l| l.split("host_id=").nth(1))
            .expect("host_id line");
        v.split(|c: char| !c.is_ascii_digit())
            .next()
            .unwrap_or("")
            .parse()
            .expect("host_id value")
    }

    #[test]
    #[ignore = "run by host_id_follows_tz in a child process with its own TZ"]
    fn child_host_id() {
        if is_child() {
            let a = host_id();
            assert_eq!(a, host_id(), "stable");
            println!("host_id={a}");
        }
    }

    #[test]
    fn host_id_follows_tz() {
        let a = host_id_with(None);
        let b = host_id_with(Some("Asia/Tokyo"));
        let c = host_id_with(Some("Europe/Madrid"));
        assert_ne!(a, b);
        assert_ne!(b, c);
        assert_eq!(a, host_id_with(None));
    }

    #[test]
    #[ignore = "run by window_ends_before_changes in a child process with TZ=Europe/Madrid"]
    fn child_window_madrid() {
        if !is_child() {
            return;
        }
        // 2026-10-14 12:00 UTC: next change 2026-10-25 01:00 UTC (CEST -> CET)
        let until = window(1_791_979_200).expect("window");
        assert_eq!(
            until,
            1_792_890_000 - MARGIN,
            "a day before the October change"
        );
        // within a day before (the window would be empty) or after a change: none
        assert!(window(1_792_890_000 - 3600).is_none());
        assert!(window(1_792_890_000 + 3600).is_none());
        // spring: 2026-03-29 01:00 UTC (CET -> CEST)
        assert_eq!(window(1_774_000_000).unwrap(), 1_774_746_000 - MARGIN);
        // after the change: until the year ends (local midnight, CET)
        assert_eq!(window(1_793_500_000).unwrap(), 1_798_758_000);
    }

    #[test]
    #[ignore = "run by window_ends_before_changes in a child process with TZ=Asia/Tokyo"]
    fn child_window_tokyo() {
        if !is_child() {
            return;
        }
        // no daylight saving: until the year ends
        assert_eq!(window(1_792_000_000).unwrap(), 1_798_729_200);
    }

    #[test]
    fn window_ends_before_changes() {
        in_child("child_window_madrid", Some("Europe/Madrid"));
        in_child("child_window_tokyo", Some("Asia/Tokyo"));
    }
}
