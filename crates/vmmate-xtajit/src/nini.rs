//! N10: kernel32's INI ("private profile") reads for i386 guests (docs/designs/native-dlls.md
//! section 4.11): `GetPrivateProfileStringA/W` and `GetPrivateProfileIntA/W` from a native cache
//! of parsed files, validated against the file on every call, with Wine's x86 code for the rest.
//!
//! Our own code (native-dlls.md section 7). Sources:
//! - the Win32 reference: the functions' arguments, the default string, NULL section (section
//!   names) and NULL key (key names) as double-NUL lists, the return values;
//! - black-box observation of the engine's x86 code with bindings off (`iniobs.c` in the lane
//!   tools: 13 files × 22 sections × 32 keys × buffer sizes × defaults, A and W, 150,000
//!   queries; `wthru.c` for writes and outside changes). The reference model those observations
//!   were checked against is [`model`]:
//!   - a line is trimmed (space, tab, CR, LF, VT, FF); empty lines and `;` lines are skipped
//!     (`#` lines are not comments); `[name]` (up to the last `]`, trimmed) starts a section, a
//!     `[` line without `]` is an ordinary line; `key=value` splits at the first `=`, both
//!     trimmed, a value enclosed in a pair of `"` or `'` loses the pair; a line without `=` is an
//!     entry without a value (listed by nothing this module serves, never a key);
//!   - lookups are case-insensitive and the first match wins; a value lookup trims the section
//!     and key names it is given, a key enumeration does not trim the section name; lines before
//!     the first section form an unnamed section reached by `""` while it has entries with `=`;
//!   - a missing value (or a key enumeration of a missing section) returns the default with its
//!     trailing white space removed; the result is cut to `size - 1` units and NUL-terminated;
//!   - a list is the names each followed by a NUL, then one more NUL; the return value is its
//!     length without that last NUL;
//!   - the last error is 0 after a read of an existing file (2 for a missing file);
//!   - `GetPrivateProfileInt`: an empty or missing value is the default; else an optional sign,
//!     `0x` for hexadecimal, digits up to the first other character (none: 0), 32-bit result;
//!   - writes reach the file at once, and outside changes to the file are seen by the next read.
//!
//! Wine's kernel32:profile tests and the probe's corpus check these semantics, in both modes.
//! One decline rule came from Wine's profile code: which
//! registry key and name the engine consults for IniFileMapping ([`mapping`]: the documented
//! key, in the 64-bit view, by the file's base name), so that every file it would map is left
//! to it.
//!
//! Known limit: a cached file's unix name is resolved again only when the file's stamp changes,
//! so a new file that the same DOS name would now resolve to (another case on a case-sensitive
//! volume, a retargeted drive link) is seen only after the cached file changes.
//!
//! Declined (Wine's code runs): a file name that is not an absolute `X:\` path in ASCII, a file
//! in the Windows directory, named win.ini/system.ini or with any IniFileMapping entry
//! ([`mapping`]), a missing or unreadable file, a file over [`MAX_FILE`] or [`MAX_COST`] or with
//! any character outside ASCII (after its UTF-8 or UTF-16LE byte-order mark, if any), a
//! non-ASCII section, key or default, a quoted value, a buffer of one unit, a key or section
//! enumeration into fewer than 3 units, a key enumeration of `""` or (W) of a missing section
//! without a default, a list that does not fit, a number of more than 9 digits.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::guest::{MIN_PTR, gp, rd8, rd16, wr32};

/// Largest file served (bytes).
pub const MAX_FILE: u64 = 1 << 20;
/// Longest string argument served (characters).
const MAX_ARG: usize = 1024;
/// `LastErrorValue` in the 32-bit TEB.
const TEB_LAST_ERROR: u32 = 0x34;

fn ws(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0b' | '\x0c')
}

/// One line's entry: the key (or the whole line), its value (None: a line without `=`), and
/// whether the value was enclosed in quotes (Wine's code serves those: its quoted values differ
/// in truncation and in the W form's terminators, observed).
pub type IniEntry = (String, Option<String>, bool);
/// A section: its name (None: the unnamed part before any `[...]`) and its entries.
pub type IniSection = (Option<String>, Vec<IniEntry>);

/// One parsed file: sections in order; the first is the unnamed part before any `[...]`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Parsed {
    pub secs: Vec<IniSection>,
}

/// The reference semantics (also what the bindings run).
pub mod model {
    use super::*;

    /// Parse ASCII text (CRLF or LF lines).
    pub fn parse(text: &str) -> Parsed {
        let mut secs: Vec<IniSection> = vec![(None, Vec::new())];
        for raw in text.split('\n') {
            let line = raw.trim_matches(ws);
            if line.is_empty() || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[')
                && let Some(end) = line.rfind(']')
                && end > 0
            {
                secs.push((Some(line[1..end].trim_matches(ws).to_string()), Vec::new()));
                continue;
            }
            let ents = &mut secs.last_mut().expect("the unnamed part").1;
            // a line without `=` is no key: nothing served reads it, so it is not kept
            if let Some((k, v)) = line.split_once('=') {
                let mut v = v.trim_matches(ws);
                let b = v.as_bytes();
                let quoted =
                    b.len() >= 2 && b[0] == b[b.len() - 1] && (b[0] == b'"' || b[0] == b'\'');
                if quoted {
                    v = &v[1..v.len() - 1];
                }
                ents.push((k.trim_matches(ws).to_string(), Some(v.to_string()), quoted));
            }
        }
        for s in secs.iter_mut() {
            s.1.shrink_to_fit();
        }
        secs.shrink_to_fit();
        Parsed { secs }
    }

    /// The index of section `name` in `p.secs` (`trim`: the name is trimmed first).
    pub fn find_sec(p: &Parsed, name: &str, trim: bool) -> Option<usize> {
        let n = if trim { name.trim_matches(ws) } else { name };
        p.secs.iter().position(|(s, ents)| match s {
            None => n.is_empty() && ents.iter().any(|e| e.1.is_some()),
            Some(s) => s.eq_ignore_ascii_case(n),
        })
    }

    /// The value of `key` (Some(None): found but quoted, declined), or None: not found.
    fn lookup<'a>(p: &'a Parsed, sec: &str, key: &str) -> Option<Option<&'a str>> {
        let k = key.trim_matches(ws);
        p.secs[find_sec(p, sec, true)?]
            .1
            .iter()
            .find(|(e, v, _)| v.is_some() && e.eq_ignore_ascii_case(k))
            .map(|(_, v, q)| if *q { None } else { v.as_deref() })
    }

    /// What `GetPrivateProfileString` writes: (return value, units including the terminating
    /// NUL(s)), or None: declined.
    pub fn get_string(
        p: &Parsed,
        sec: Option<&str>,
        key: Option<&str>,
        dflt: Option<&str>,
        size: u32,
        wide: bool,
    ) -> Option<(u32, Vec<u8>)> {
        if size == 0 {
            return Some((0, Vec::new()));
        }
        if size == 1 {
            return None;
        }
        let raw_dflt = dflt;
        let dflt = dflt.unwrap_or("").trim_end_matches(ws);
        let value = |v: &str| {
            let n = v.len().min(size as usize - 1);
            let mut out = v.as_bytes()[..n].to_vec();
            out.push(0);
            Some((n as u32, out))
        };
        let Some(sec) = sec else {
            if key.is_some() {
                // (a NULL section with a key was not observed)
                return None;
            }
            let names: Vec<&str> = p
                .secs
                .iter()
                .filter_map(|(s, _)| s.as_deref())
                .filter(|s| !s.is_empty())
                .collect();
            if names.is_empty() {
                return Some((0, vec![0]));
            }
            return list(&names, size);
        };
        let Some(key) = key else {
            if size < 3 || sec.is_empty() {
                // (a missing "" section's W result ends with one NUL, a missing named one's
                // with two: observed; "" is left to Wine's code)
                return None;
            }
            let Some(i) = find_sec(p, sec, false) else {
                // a key enumeration of a missing section: the default as given (not trimmed);
                // no default: an empty list. The W form's second unit was observed both written
                // (NUL) and untouched, varying between runs of the engine's code: declined
                return match raw_dflt {
                    Some(d) => value(d),
                    None if wide => None,
                    None => Some((0, vec![0])),
                };
            };
            let keys: Vec<&str> = p.secs[i]
                .1
                .iter()
                .filter(|e| e.1.is_some())
                .map(|e| e.0.as_str())
                .collect();
            if keys.is_empty() {
                // (find_sec gives the unnamed part only when it has keys) a named section
                // without keys was not observed
                return None;
            }
            return list(&keys, size);
        };
        match lookup(p, sec, key) {
            Some(Some(v)) => value(v),
            Some(None) => None,
            None => value(dflt),
        }
    }

    fn list(items: &[&str], size: u32) -> Option<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        for it in items {
            out.extend_from_slice(it.as_bytes());
            out.push(0);
        }
        out.push(0);
        if out.len() >= size as usize {
            return None;
        }
        Some((out.len() as u32 - 1, out))
    }

    /// `GetPrivateProfileInt`, or None: declined.
    pub fn get_int(p: &Parsed, sec: &str, key: &str, dflt: u32) -> Option<u32> {
        let v = match lookup(p, sec, key) {
            None | Some(Some("")) => return Some(dflt),
            Some(None) => return None,
            Some(Some(v)) => v.as_bytes(),
        };
        if v.iter().filter(|c| c.is_ascii_digit()).count() > 9 {
            return None;
        }
        let (mut i, mut neg, mut base, mut r) = (0usize, false, 10u32, 0u32);
        if v[0] == b'+' || v[0] == b'-' {
            neg = v[0] == b'-';
            i = 1;
        }
        if v.len() >= i + 2 && v[i] == b'0' && (v[i + 1] | 0x20) == b'x' {
            // (observed: unsigned 0x with up to 8 digits; a sign before it or more digits: Wine's)
            if i > 0
                || v[i + 2..]
                    .iter()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .count()
                    > 8
            {
                return None;
            }
            base = 16;
            i += 2;
        }
        while i < v.len() {
            let d = match (v[i] as char).to_digit(base) {
                Some(d) => d,
                None => break,
            };
            r = r.wrapping_mul(base).wrapping_add(d);
            i += 1;
        }
        Some(if neg { r.wrapping_neg() } else { r })
    }
}

// ---- the files ----

/// (device, inode, size, mtime ns, ctime ns): a file changed when any of these did.
type Stamp = (u64, u64, u64, i128, i128);

struct Entry {
    unix: std::ffi::CString,
    stamp: Stamp,
    /// None: not served (non-ASCII, too large)
    parsed: Option<std::sync::Arc<Parsed>>,
    /// [`cost`], plus `src` if kept
    cost: usize,
    /// A racy file (changed less than [`RACY_NS`] ago when read): the bytes it was parsed from.
    /// Its stamp cannot be trusted yet, so every call reads the file again and reuses `parsed`
    /// only when the bytes are the same (N11, native-dlls.md 4.12).
    src: Option<std::sync::Arc<Vec<u8>>>,
}

static CACHE: Mutex<Option<HashMap<String, Entry>>> = Mutex::new(None);
/// The engine's `ntdll_get_unix_file_name` (0: none, every call declines).
static NT_UNIX_NAME: AtomicU64 = AtomicU64::new(0);

/// Install the unix side's name conversion (ntdll.so's `ntdll_get_unix_file_name`).
pub fn set_unix_name_fn(f: u64) {
    NT_UNIX_NAME.store(f, Ordering::Relaxed);
}

/// `FILE_OPEN`: the file must exist.
const FILE_OPEN: u32 = 1;

/// The engine's `NTSTATUS ntdll_get_unix_file_name(const WCHAR *dos, char **unix_name, UINT
/// disposition)` (ntdll.so's helper for unix libraries; the name is malloc'd).
type UnixNameFn = unsafe extern "C" fn(*const u16, *mut *mut libc::c_char, u32) -> u32;

/// The unix name of the DOS path `dos` (ASCII, `X:\...`), through the engine's own conversion.
fn unix_name(dos: &str) -> Option<std::ffi::CString> {
    let f = NT_UNIX_NAME.load(Ordering::Relaxed);
    if f == 0 {
        return None;
    }
    let w: Vec<u16> = dos.encode_utf16().chain(std::iter::once(0)).collect();
    let mut name: *mut libc::c_char = std::ptr::null_mut();
    // SAFETY: the engine's function of this signature; `w` is NUL-terminated and outlives the
    // call; on success it stores a malloc'd NUL-terminated string in `name`.
    let st = unsafe {
        let f: UnixNameFn = std::mem::transmute(f as usize);
        f(w.as_ptr(), &mut name, FILE_OPEN)
    };
    if name.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated string from the call, copied and then freed with free().
    let out = unsafe { std::ffi::CStr::from_ptr(name) }.to_owned();
    // SAFETY: malloc'd by the call above, not used after this.
    unsafe { libc::free(name.cast()) };
    (st == 0).then_some(out)
}

fn stamp_of(path: &std::ffi::CStr) -> Option<Stamp> {
    // SAFETY: a plain stat of a NUL-terminated path into a local.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is NUL-terminated; `st` a local out-buffer
    if unsafe { libc::stat(path.as_ptr(), &mut st) } != 0
        || (st.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return None;
    }
    Some(stamp_from(&st))
}

/// The text of a file when every character is ASCII (after a UTF-8 or UTF-16LE BOM).
pub fn decode(b: &[u8]) -> Option<String> {
    let units: Vec<u16> = if let Some(rest) = b.strip_prefix(&[0xff, 0xfe]) {
        if rest.len() % 2 != 0 {
            return None;
        }
        rest.chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    } else {
        let rest = b.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(b);
        rest.iter().map(|&c| c as u16).collect()
    };
    // ASCII only; of the controls only TAB, LF and CR before LF (others, bare CRs and NULs
    // were not observed: Wine's code)
    for (i, &u) in units.iter().enumerate() {
        let ok = match u {
            0x09 | 0x0a | 0x20..=0x7e => true,
            0x0d => units.get(i + 1) == Some(&0x0a),
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    Some(units.iter().map(|&u| u as u8 as char).collect())
}

/// The file names served: ASCII `X:\...` outside the Windows directory, not win.ini/system.ini.
fn served_name(dos: &str) -> bool {
    let b = dos.as_bytes();
    if b.len() < 4 || !b[0].is_ascii_alphabetic() || b[1] != b':' || b[2] != b'\\' {
        return false;
    }
    // no forward slashes, empty or relative components, alternate data streams, characters
    // Win32 file names cannot hold
    if dos[2..]
        .bytes()
        .any(|c| matches!(c, b'/' | b':' | b'*' | b'?' | b'<' | b'>' | b'|' | b'"'))
    {
        return false;
    }
    let comps: Vec<&str> = dos[3..].split('\\').collect();
    for c in &comps {
        // (the engine's name conversion drops a trailing dot or space: "WIN.INI." would reach
        // win.ini past the check below)
        if c.is_empty() || *c == "." || *c == ".." || c.ends_with('.') || c.ends_with(' ') {
            return false;
        }
        // DOS device names (any extension) are devices on Windows
        let stem = c.split('.').next().unwrap_or("").to_ascii_lowercase();
        let dev = matches!(
            stem.as_str(),
            "con" | "prn" | "aux" | "nul" | "conin$" | "conout$"
        ) || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
        if dev {
            return false;
        }
    }
    let l = dos.to_ascii_lowercase();
    if l.starts_with(&windows_dir()) {
        return false;
    }
    let base = comps
        .last()
        .map(|c| c.to_ascii_lowercase())
        .unwrap_or_default();
    !(base == "win.ini" || base == "system.ini") && !mapping::mapped(&base)
}

/// The registry's IniFileMapping (`HKLM\Software\Microsoft\Windows NT\CurrentVersion\
/// IniFileMapping`): a file whose base name is a subkey there is read from the registry by the
/// engine's code, so any file with an entry is declined. The 64-bit key is the one that counts
/// (the documented key; the engine opens it in the 64-bit view, by the file's base name); its
/// 32-bit `Wow6432Node` view is checked too, to be safe.
///
/// No state is cached: every call enumerates the keys' subkey names through the engine's
/// unix-side `NtEnumerateKey` (served in process, a few calls for the usual one or two
/// entries), so a create, delete or rename is seen by the next call and no lock is held. The two
/// handles are protected from close (`ProtectFromClose`), so the guest cannot close them and have
/// the values reused for another key. Without the functions, the 64-bit key or the protection,
/// or on any error, every file declines.
#[cfg_attr(
    test,
    allow(
        dead_code,
        reason = "unit tests override the mapped names (TEST_NAMES), leaving the engine-backed lookup unused"
    )
)]
pub mod mapping {
    use std::sync::OnceLock;

    type OpenKeyFn = unsafe extern "C" fn(*mut u64, u32, *const ObjAttr, u32) -> u32;
    type EnumKeyFn = unsafe extern "C" fn(u64, u32, u32, *mut u8, u32, *mut u32) -> u32;
    type SetInfoFn = unsafe extern "C" fn(u64, u32, *const u8, u32) -> u32;

    #[repr(C)]
    struct UStr {
        length: u16,
        maximum_length: u16,
        buffer: *const u16,
    }

    #[repr(C)]
    pub struct ObjAttr {
        length: u32,
        root: u64,
        name: *const UStr,
        attributes: u32,
        sd: usize,
        sqos: usize,
    }

    /// The engine's unix-side `NtOpenKeyEx`, `NtEnumerateKey`, `NtSetInformationObject`
    /// (0: none).
    #[derive(Clone, Copy, Default)]
    pub struct Fns {
        pub open: u64,
        pub enumerate: u64,
        pub set_info: u64,
    }

    /// (`NtEnumerateKey`, the open keys); None: unknown, every file declines.
    static KEYS: OnceLock<Option<(u64, Vec<u64>)>> = OnceLock::new();

    /// KEY_READ | KEY_WOW64_64KEY (no 32-bit redirection of the first path)
    const KEY_READ: u32 = 0x20119;
    const OBJ_CASE_INSENSITIVE: u32 = 0x40;
    /// KEY_INFORMATION_CLASS KeyBasicInformation
    const KEY_BASIC: u32 = 0;
    /// OBJECT_INFORMATION_CLASS ObjectHandleFlagInformation
    const HANDLE_FLAGS: u32 = 4;
    const STATUS_NO_MORE_ENTRIES: u32 = 0x8000_001a;
    /// More subkeys than this: decline everything (a stock prefix has one or two).
    const MAX_SUBKEYS: u32 = 64;
    const PATHS: [&str; 2] = [
        "\\Registry\\Machine\\Software\\Microsoft\\Windows NT\\CurrentVersion\\IniFileMapping",
        "\\Registry\\Machine\\Software\\Wow6432Node\\Microsoft\\Windows NT\\CurrentVersion\\IniFileMapping",
    ];

    /// An 8-aligned buffer for the KEY_*_INFORMATION structures.
    #[repr(C, align(8))]
    struct Buf([u8; 600]);

    fn open(fns: &Fns, path: &str) -> Option<u64> {
        let w: Vec<u16> = path.encode_utf16().collect();
        let us = UStr {
            length: (w.len() * 2) as u16,
            maximum_length: (w.len() * 2) as u16,
            buffer: w.as_ptr(),
        };
        let attr = ObjAttr {
            length: std::mem::size_of::<ObjAttr>() as u32,
            root: 0,
            name: &us,
            attributes: OBJ_CASE_INSENSITIVE,
            sd: 0,
            sqos: 0,
        };
        let mut h = 0u64;
        // SAFETY: the engine's `NTSTATUS NtOpenKeyEx(HANDLE *, ACCESS_MASK, const
        // OBJECT_ATTRIBUTES *, ULONG)` (host layout); locals outlive the call.
        let st = unsafe {
            let f: OpenKeyFn = std::mem::transmute(fns.open as usize);
            f(&mut h, KEY_READ, &attr, 0)
        };
        if st != 0 || h == 0 {
            return None;
        }
        // OBJECT_HANDLE_FLAG_INFORMATION { Inherit: BOOLEAN, ProtectFromClose: BOOLEAN }
        let flags = [0u8, 1u8];
        // SAFETY: the engine's `NtSetInformationObject(HANDLE, OBJECT_INFORMATION_CLASS, void *,
        // ULONG)` reading the 2-byte local.
        let st = unsafe {
            let f: SetInfoFn = std::mem::transmute(fns.set_info as usize);
            f(h, HANDLE_FLAGS, flags.as_ptr(), 2)
        };
        // (unprotected, the handle is not used: it stays open, a one-time leak)
        (st == 0).then_some(h)
    }

    /// Install the functions and open the keys (once per process).
    pub fn init(fns: Fns) {
        KEYS.get_or_init(|| {
            if fns.open == 0 || fns.enumerate == 0 || fns.set_info == 0 {
                return None;
            }
            let mut keys = Vec::new();
            for (i, p) in PATHS.iter().enumerate() {
                match open(&fns, p) {
                    Some(h) => keys.push(h),
                    None if i == 0 => return None,
                    None => {}
                }
            }
            Some((fns.enumerate, keys))
        });
    }

    /// Is `base` (lower case ASCII) a subkey of the open key `h`? With a fingerprint of the
    /// pass (every name and last write time, in order). None: unknown.
    fn has_subkey(enumerate: u64, h: u64, base: &str) -> Option<(bool, u64)> {
        scan(
            |i, buf| {
                let mut len = 0u32;
                // SAFETY: the engine's `NtEnumerateKey(HANDLE, ULONG, KEY_INFORMATION_CLASS,
                // void *, ULONG, ULONG *)` into the caller's buffer of the length passed.
                unsafe {
                    let f: EnumKeyFn = std::mem::transmute(enumerate as usize);
                    f(
                        h,
                        i,
                        KEY_BASIC,
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut len,
                    )
                }
            },
            base,
        )
    }

    /// One pass of `step(index, buffer) -> NTSTATUS` (KEY_BASIC_INFORMATION into the buffer).
    fn scan(mut step: impl FnMut(u32, &mut [u8]) -> u32, base: &str) -> Option<(bool, u64)> {
        let mut buf = Buf([0; 600]);
        // FNV-1a over the pass
        let mut fp: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |b: &[u8]| {
            for &x in b {
                fp = (fp ^ x as u64).wrapping_mul(0x100_0000_01b3);
            }
        };
        for i in 0..=MAX_SUBKEYS {
            let st = step(i, &mut buf.0);
            if st == STATUS_NO_MORE_ENTRIES {
                return Some((false, fp));
            }
            if st != 0 || i == MAX_SUBKEYS {
                return None;
            }
            // KEY_BASIC_INFORMATION: LastWriteTime 0, TitleIndex 8, NameLength 12, Name 16
            let n = u32::from_le_bytes(buf.0[12..16].try_into().ok()?) as usize;
            if !n.is_multiple_of(2) || 16 + n > buf.0.len() {
                return None;
            }
            let name = &buf.0[16..16 + n];
            // (the last write time and the name length, then the name)
            mix(&buf.0[0..8]);
            mix(&buf.0[12..16]);
            mix(name);
            let mut same = n / 2 == base.len();
            for (j, c) in name.chunks(2).enumerate() {
                let u = u16::from_le_bytes([c[0], c[1]]);
                if u >= 0x80 {
                    // a non-ASCII mapped name may fold to an ASCII one: unknown
                    return None;
                }
                same = same && (u as u8).to_ascii_lowercase() == base.as_bytes()[j];
            }
            if same {
                return Some((true, fp));
            }
        }
        None
    }

    /// Does an IniFileMapping entry exist for file name `base` (lower case)? Unknown: true.
    pub fn mapped(base: &str) -> bool {
        #[cfg(test)]
        return TEST_NAMES.with(|t| match &*t.borrow() {
            Some(v) => v.contains(&base),
            None => true,
        });
        #[cfg(not(test))]
        match KEYS.get() {
            Some(Some((enumerate, keys))) => !keys.iter().all(|&h| absent(*enumerate, h, base)),
            _ => true,
        }
    }

    /// Is `base` certainly not a subkey of `h`? The index pass is not atomic: a sibling deleted
    /// or renamed during it can shift the entries past the cursor. So a pass that does not
    /// find the name is repeated, and both must agree (the same names and last write times, in
    /// order; a renamed key's time changes): a pass torn by a change differs from the next.
    fn absent(enumerate: u64, h: u64, base: &str) -> bool {
        agree(|| has_subkey(enumerate, h, base))
    }

    /// Two passes that both miss the name and agree.
    fn agree(mut pass: impl FnMut() -> Option<(bool, u64)>) -> bool {
        match pass() {
            Some((false, a)) => pass() == Some((false, a)),
            _ => false,
        }
    }

    #[cfg(test)]
    #[test]
    fn torn_pass_declines() {
        // a key's sorted subkeys as (name, time); the step serves them by index, and `tear`
        // deletes entry 0 after index `at` was read in the first pass (the server shifts the
        // rest down, so the first pass skips one)
        fn run(keys: &[(&str, u64)], tear: Option<usize>, base: &str) -> bool {
            let mut cur: Vec<(String, u64)> = keys.iter().map(|k| (k.0.to_string(), k.1)).collect();
            let mut pass = 0;
            agree(|| {
                pass += 1;
                scan(
                    |i, buf| {
                        let Some((n, t)) = cur.get(i as usize).cloned() else {
                            return STATUS_NO_MORE_ENTRIES;
                        };
                        buf[0..8].copy_from_slice(&t.to_le_bytes());
                        let w: Vec<u8> = n.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
                        buf[12..16].copy_from_slice(&(w.len() as u32).to_le_bytes());
                        buf[16..16 + w.len()].copy_from_slice(&w);
                        if pass == 1 && tear == Some(i as usize) {
                            cur.remove(0);
                        }
                        0
                    },
                    base,
                )
            })
        }
        let keys = [("a.ini", 1), ("b.ini", 2), ("c.ini", 3)];
        assert!(
            run(&keys, None, "x.ini"),
            "two equal clean passes: not mapped"
        );
        assert!(
            !run(&keys, None, "B.INI".to_ascii_lowercase().as_str()),
            "found"
        );
        // b.ini is skipped by the torn first pass, the second finds it
        assert!(!run(&keys, Some(0), "b.ini"));
        // a torn pass that misses only other names still differs from the next
        assert!(!run(&keys, Some(0), "x.ini"));
        assert!(
            !run(&[("\u{e9}.ini", 1)], None, "x.ini"),
            "non-ASCII: unknown"
        );
    }

    #[cfg(test)]
    thread_local! {
        /// Tests: the mapped names (None: the mapping is unknown). Tests never read the registry.
        pub static TEST_NAMES: std::cell::RefCell<Option<Vec<&'static str>>> =
            const { std::cell::RefCell::new(Some(Vec::new())) };
    }
}

/// Read the Windows directory now (the family's init), so no call reads guest memory for it.
pub fn init_windows_dir() {
    let _ = windows_dir();
}

/// The Windows directory, lower case with a trailing backslash: KUSER_SHARED_DATA's
/// `NtSystemRoot` (WCHAR[260] at 0x7ffe0030, the documented user shared data page), else
/// `c:\windows\`.
/// Read once at the family's init ([`init_windows_dir`]), not inside a call where guest
/// memory faults land on the stub's pad.
fn windows_dir() -> String {
    static DIR: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        #[cfg(not(test))]
        let mut a = Arg::new();
        #[cfg(not(test))]
        if read_arg(0x7ffe_0030, true, false, &mut a)
            && let Some(d) = a.get()
            && let mut d = d.to_string()
            && d.len() >= 3
            && d.as_bytes()[1] == b':'
        {
            d.make_ascii_lowercase();
            if !d.ends_with('\\') {
                d.push('\\');
            }
            return d;
        }
        "c:\\windows\\".to_string()
    })
    .clone()
}

/// Files kept parsed at most (entries are evicted, racy ones first, to stay under it).
const MAX_FILES: usize = 32;
/// The memory the cached files may take, estimated by [`cost`] (a racy entry also counts the
/// bytes it keeps; entries are evicted, racy ones first, to stay under it); a file that alone
/// costs more is declined.
const MAX_COST: usize = 16 << 20;

/// The estimated memory of a parsed file of `bytes` bytes: its text plus about 160 bytes per
/// section and entry (the strings' headers and allocations).
/// Per section and entry: the entry inline (about 56 bytes), its two allocations with their
/// allocator rounding, and slack (an estimate, on the high side).
const PER_ITEM: usize = 160;

fn cost(bytes: usize, p: &Parsed) -> usize {
    bytes + PER_ITEM * p.secs.iter().map(|s| 1 + s.1.len()).sum::<usize>()
}
/// A file changed less than this long ago may change again within its timestamp's resolution
/// (coarse on HFS+, FAT, network mounts): it is read again at every call until it settles
/// (git's "racy" rule).
const RACY_NS: i128 = 2_000_000_000;

fn now_ns() -> i128 {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    d.as_nanos() as i128
}

/// Read the regular file at `unix`: (stamp, bytes) from the one open descriptor, or None for a
/// file that is not regular, larger than [`MAX_FILE`] or changed while it was read. Never
/// blocks on a FIFO or a device (O_NONBLOCK; regular files only, checked on the descriptor).
fn read_file(unix: &std::ffi::CStr) -> Option<(Stamp, Vec<u8>)> {
    use std::io::Read;
    use std::os::fd::FromRawFd;
    // a device is not even opened (an open can have effects); fstat below stays the authority
    // SAFETY: stat of a NUL-terminated path into a local.
    let mut pre: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `unix` is NUL-terminated; `pre` a local out-buffer
    if unsafe { libc::stat(unix.as_ptr(), &mut pre) } != 0
        || (pre.st_mode & libc::S_IFMT) != libc::S_IFREG
    {
        return None;
    }
    // SAFETY: a NUL-terminated path; the descriptor is owned by the File below.
    let fd = unsafe {
        libc::open(
            unix.as_ptr(),
            libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: a fresh descriptor this function owns.
    let mut f = unsafe { std::fs::File::from_raw_fd(fd) };
    let st0 = fstamp(fd)?;
    if st0.2 > MAX_FILE {
        return None;
    }
    let mut bytes = Vec::with_capacity(st0.2 as usize);
    (&mut f).take(MAX_FILE + 1).read_to_end(&mut bytes).ok()?;
    if fstamp(fd)? != st0 || bytes.len() as u64 != st0.2 {
        return None;
    }
    Some((st0, bytes))
}

fn fstamp(fd: i32) -> Option<Stamp> {
    // SAFETY: fstat of an open descriptor into a local.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `st` is a local out-buffer; fstat of a bad descriptor only fails
    if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return None;
    }
    Some(stamp_from(&st))
}

fn stamp_from(st: &libc::stat) -> Stamp {
    let ns = |s: i64, n: i64| s as i128 * 1_000_000_000 + n as i128;
    (
        st.st_dev as u64,
        st.st_ino,
        st.st_size as u64,
        ns(st.st_mtime, st.st_mtime_nsec),
        ns(st.st_ctime, st.st_ctime_nsec),
    )
}

/// The parsed file `dos` as it is now, or None (declined). The lock is held only to look up and
/// to insert: name resolution and file reads run without it.
fn file(dos: &str) -> Option<std::sync::Arc<Parsed>> {
    if !served_name(dos) {
        return None;
    }
    load(dos, &unix_name, &now_ns)
}

/// [`file`] after the name checks, with the DOS-to-unix resolution and the clock passed in
/// (tests).
fn load(
    dos: &str,
    resolve: &dyn Fn(&str) -> Option<std::ffi::CString>,
    clock: &dyn Fn() -> i128,
) -> Option<std::sync::Arc<Parsed>> {
    let cached = {
        let g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        g.as_ref()
            .and_then(|m| m.get(dos))
            .map(|e| (e.unix.clone(), e.stamp, e.parsed.clone(), e.src.clone()))
    };
    if let Some((unix, stamp, parsed, None)) = &cached
        && stamp_of(unix) == Some(*stamp)
    {
        return parsed.clone();
    }
    // (taken before the read: a file written again just after it counts as racy)
    let now = clock();
    // a racy entry is checked by content under the name it was read from; on a failed read or
    // other bytes, and for a new or changed file, the name is resolved again (a renamed
    // directory, another file under the name)
    let mut kept = None;
    let mut kept_src = None;
    let mut read = None;
    if let Some((unix, _, parsed, Some(src))) = cached
        && let Some((stamp, bytes)) = read_file(&unix)
        && *src == bytes
    {
        kept = Some(parsed);
        kept_src = Some(src);
        read = Some((unix, stamp, bytes));
    }
    let (unix, stamp, bytes) = match read {
        Some(r) => r,
        None => {
            let unix = resolve(dos)?;
            let (stamp, bytes) = read_file(&unix)?;
            (unix, stamp, bytes)
        }
    };
    let hit = kept.is_some();
    let parsed = match kept {
        Some(parsed) => parsed,
        _ => {
            // an upper bound before parsing (the unnamed part, and every line a section or
            // entry): a file that might cost more than the cache may hold is declined unparsed
            if bytes.len() + PER_ITEM * (2 + bytes.iter().filter(|&&b| b == b'\n').count())
                > MAX_COST
            {
                return None;
            }
            decode(&bytes).map(|t| std::sync::Arc::new(model::parse(&t)))
        }
    };
    let racy = now - stamp.3 < RACY_NS || now - stamp.4 < RACY_NS;
    // the common hit of a racy file (same bytes, still racy): the entry only takes the new
    // stamp, in place (no new key, kept-bytes Arc or eviction pass)
    // (only while the entry is still the one validated: the same kept bytes, by identity)
    if racy
        && hit
        && let Some(src) = &kept_src
    {
        let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(e) = g.as_mut().and_then(|m| m.get_mut(dos))
            && e.src
                .as_ref()
                .is_some_and(|s| std::sync::Arc::ptr_eq(s, src))
            && e.unix == unix
        {
            e.stamp = stamp;
            return parsed;
        }
    }
    let size = parsed
        .as_ref()
        .map_or(bytes.len(), |p| cost(bytes.len(), p))
        + if racy { bytes.len() } else { 0 };
    if size > MAX_COST {
        return None;
    }
    let mut g = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let map = g.get_or_insert_with(HashMap::new);
    map.remove(dos);
    // evict racy entries first, then any, until the new one fits
    while !map.is_empty()
        && (map.len() >= MAX_FILES || map.values().map(|e| e.cost).sum::<usize>() + size > MAX_COST)
    {
        let k = map
            .iter()
            .find(|(_, e)| e.src.is_some())
            .or_else(|| map.iter().next())
            .map(|(k, _)| k.clone());
        match k {
            Some(k) => map.remove(&k),
            None => break,
        };
    }
    map.insert(
        dos.to_string(),
        Entry {
            unix,
            stamp,
            parsed: parsed.clone(),
            cost: size,
            src: racy.then(|| std::sync::Arc::new(bytes)),
        },
    );
    parsed
}

// ---- guest strings ----

/// A guest string copied to the stack: nothing with a destructor is alive while guest memory is
/// read (a fault there lands on the stub's pad without unwinding).
struct Arg {
    b: [u8; MAX_ARG],
    /// None: NULL
    n: Option<usize>,
}

/// Copy the ASCII guest string at `p` (narrow or UTF-16, at most [`MAX_ARG`] characters) into
/// `a`; NULL is allowed when `opt`. False declines.
fn read_arg(p: u32, wide: bool, opt: bool, a: &mut Arg) -> bool {
    if p == 0 && opt {
        a.n = None;
        return true;
    }
    if p < MIN_PTR {
        return false;
    }
    for i in 0..=MAX_ARG as u32 {
        let c = if wide {
            rd16(p.wrapping_add(2 * i)) as u32
        } else {
            rd8(p.wrapping_add(i)) as u32
        };
        if c == 0 {
            a.n = Some(i as usize);
            return true;
        }
        // ASCII, of the controls only TAB (others were not observed)
        if c >= 0x80 || (c < 0x20 && c != 9) || i as usize == MAX_ARG {
            return false;
        }
        a.b[i as usize] = c as u8;
    }
    false
}

impl Arg {
    const fn new() -> Self {
        Arg {
            b: [0; MAX_ARG],
            n: None,
        }
    }
    /// The copied string (ASCII), or None for NULL.
    fn get(&self) -> Option<&str> {
        self.n
            .map(|n| std::str::from_utf8(&self.b[..n]).unwrap_or_default())
    }
}

fn set_last_error(teb: u32, e: u32) {
    if teb >= MIN_PTR {
        wr32(teb.wrapping_add(TEB_LAST_ERROR), e);
    }
}

/// `GetPrivateProfileStringA/W(section, key, default, buffer, size, file)`.
#[allow(
    clippy::too_many_arguments,
    reason = "mirrors the six-argument Win32 API plus the thread context"
)]
pub fn get_private_profile_string(
    teb: u32,
    sec: u32,
    key: u32,
    dflt: u32,
    buf: u32,
    size: u32,
    name: u32,
    wide: bool,
) -> Option<u32> {
    if size == 0 {
        // nothing is read or written, the last error stays (observed)
        return Some(0);
    }
    let unit = if wide { 2 } else { 1 };
    if buf < MIN_PTR || size > 0x1000_0000 || buf.checked_add(size * unit).is_none() {
        return None;
    }
    let mut a = [Arg::new(), Arg::new(), Arg::new(), Arg::new()];
    let [sa, ka, da, na] = &mut a;
    if !(read_arg(sec, wide, true, sa)
        && read_arg(key, wide, true, ka)
        && read_arg(dflt, wide, true, da)
        && read_arg(name, wide, false, na))
    {
        return None;
    }
    let p = file(na.get()?)?;
    let (r, out) = model::get_string(&p, sa.get(), ka.get(), da.get(), size, wide)?;
    // nothing but `out` is left alive across the guest writes below: a fault there lands on
    // the stub's pad without unwinding
    drop(p);
    // the result is complete before the first write (a fault inside declines with the guest
    // buffer at most partly written, which Wine's code then writes again in full)
    for (i, &c) in out.iter().enumerate() {
        if wide {
            // SAFETY: guest memory the caller passed for `size` units (`out` is shorter).
            unsafe { std::ptr::write_unaligned(gp(buf + 2 * i as u32) as *mut u16, c as u16) };
        } else {
            // SAFETY: as above.
            unsafe { *gp(buf + i as u32) = c };
        }
    }
    set_last_error(teb, 0);
    Some(r)
}

/// `GetPrivateProfileIntA/W(section, key, default, file)`.
pub fn get_private_profile_int(
    teb: u32,
    sec: u32,
    key: u32,
    dflt: u32,
    name: u32,
    wide: bool,
) -> Option<u32> {
    let mut a = [Arg::new(), Arg::new(), Arg::new()];
    let [sa, ka, na] = &mut a;
    if !(read_arg(sec, wide, false, sa)
        && read_arg(key, wide, false, ka)
        && read_arg(name, wide, false, na))
    {
        return None;
    }
    let p = file(na.get()?)?;
    let r = model::get_int(&p, sa.get()?, ka.get()?, dflt)?;
    set_last_error(teb, 0);
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::model::*;
    use super::*;

    /// Observed results of the engine's x86 code with bindings off (lines
    /// "S|I <file> <section hex|-> <key hex|-> <default hex|-> <size> <ret> <units hex>"; the
    /// files are FILES; iniobs.c and model.py in the lane tools).
    const VECTORS: &str = include_str!("../tests/data/ini_vectors.txt");
    const FILES: [&[u8]; 13] = [
        b"[Main]\r\nName=Value\r\nNum=42\r\n[Other]\r\nKey=Two\r\n",
        b"  [ Spaced ]  \r\n  key one  =  value one  \r\nTabbed\t=\tv\t\r\n=novalue\r\nnoequals\r\nempty=\r\n",
        b"[Q]\r\na=\"quoted\"\r\nb='single'\r\nc=\"unbalanced\r\nd=\" spaced \"\r\ne=\"\"\r\nf=x\"y\"\r\n",
        b"; comment\r\n# hash\r\n[C]\r\n;k=commented\r\nk=v ; trailing\r\n#h=1\r\n x=1\r\n",
        b"[Dup]\r\nk=first\r\nK=second\r\n[dup]\r\nk=third\r\nother=o\r\n",
        b"[L]\nA=1\nB=2\n[M]\nC=3",
        b"orphan=1\r\n[Open\r\nk=1\r\n[Good]\r\nk=2\r\n[]\r\nk=3\r\n[X]]\r\nk=4\r\n",
        b"[E]\r\nurl=http://a/b?c=d=e\r\nlong=0123456789012345678901234567890123456789012345678901234567890123456789\r\n",
        b"[N]\r\na=123\r\nb= 42 \r\nc=0x10\r\nd=-5\r\ne=12abc\r\nf=\r\ng=4294967297\r\nh=+7\r\ni=010\r\nj=  -0  \r\n",
        b"",
        b"",
        b"",
        b"\xff\xfe[\0W\0]\0\r\0\n\0k\0=\0w\0i\0d\0e\0\r\0\n\0n\0=\x007\0\r\0\n\0",
    ];

    fn hx(s: &str) -> Option<String> {
        if s == "-" {
            return None;
        }
        let s = if s == "." { "" } else { s };
        Some(
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap() as char)
                .collect(),
        )
    }

    #[test]
    fn observed_vectors() {
        let parsed: Vec<Parsed> = FILES.iter().map(|f| parse(&decode(f).unwrap())).collect();
        let mut n = 0;
        for l in VECTORS.lines() {
            let f: Vec<&str> = l.split(' ').collect();
            let p = &parsed[f[1].parse::<usize>().unwrap()];
            let (s, k, d) = (hx(f[2]), hx(f[3]), hx(f[4]));
            let size: u32 = f[5].parse().unwrap();
            let ret: u32 = f[6].parse().unwrap();
            if f[0] == "S" {
                let u = if f[7] == "." { "" } else { f[7] };
                let want: Vec<u8> = (0..u.len())
                    .step_by(2)
                    .map(|i| u8::from_str_radix(&u[i..i + 2], 16).unwrap())
                    .collect();
                let got =
                    get_string(p, s.as_deref(), k.as_deref(), d.as_deref(), size, false).expect(l);
                assert_eq!(got, (ret, want), "{l}");
            } else {
                assert_eq!(
                    get_int(p, s.as_deref().unwrap(), k.as_deref().unwrap(), size),
                    Some(ret),
                    "{l}"
                );
            }
            n += 1;
        }
        assert!(n > 500, "{n}");
    }

    #[test]
    fn review_rules() {
        // names the engine would normalise, streams, devices, invalid characters
        for n in [
            "C:\\a\\WIN.INI.",
            "C:\\a\\win.ini ",
            "C:\\windows.\\x.ini",
            "C:\\a\\x.ini:s",
            "C:\\a\\NUL.ini",
            "C:\\a\\com1",
            "C:\\a\\x?.ini",
            "C:\\a\\\\x.ini",
        ] {
            assert!(!served_name(n), "{n}");
        }
        assert!(served_name("C:\\a\\com10.ini") && served_name("D:\\Apps\\Setup\\setup.ini"));
        // controls: TAB, LF and CR before LF only
        assert!(decode(b"[S]\tx\r\nk=v\n").is_some());
        assert_eq!(decode(b"[S]\rk=v\r\n"), None);
        assert_eq!(decode(b"[S]\r\nk=\x0bv\r\n"), None);
        let p = parse("[N]\r\na=0x10\r\nb=-0x10\r\nc=0x123456789\r\nd=0xFFFFFFFF\r\nbare\r\n");
        assert_eq!(get_int(&p, "N", "a", 0), Some(16));
        assert_eq!(get_int(&p, "N", "b", 0), None);
        assert_eq!(get_int(&p, "N", "c", 0), None);
        assert_eq!(get_int(&p, "N", "d", 0), Some(u32::MAX));
        assert!(
            p.secs[1].1.iter().all(|e| e.1.is_some()),
            "bare lines are not kept"
        );
        // a NULL section with a key; the "" section's enumeration; a missing section's
        // enumeration without a default (W: declined, the engine's second unit varies)
        assert_eq!(get_string(&p, None, Some("a"), None, 64, false), None);
        assert_eq!(get_string(&p, Some(""), None, None, 64, true), None);
        assert_eq!(get_string(&p, Some("X"), None, None, 64, true), None);
        assert_eq!(
            get_string(&p, Some("X"), None, None, 64, false),
            Some((0, vec![0]))
        );
        assert_eq!(
            get_string(&p, Some("X"), None, Some("  d "), 64, false),
            Some((4, b"  d \0".to_vec()))
        );
        // quoted values are Wine's
        let q = parse("[Q]\r\na=\"x\"\r\n");
        assert_eq!(get_string(&q, Some("Q"), Some("a"), None, 64, false), None);
        assert_eq!(get_int(&q, "Q", "a", 0), None);
    }

    #[test]
    fn racy_files_revalidated_by_content() {
        let dir = std::env::temp_dir().join(format!("nini-racy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("r.ini");
        let unix = std::ffi::CString::new(f.to_str().unwrap()).unwrap();
        let resolve = |_: &str| Some(unix.clone());
        // the clock: half a second after the file's last change (its ctime), so the file counts
        // as racy however long the steps take on a loaded host
        let clock = || {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&f).map_or_else(
                |_| now_ns(),
                |m| m.ctime() as i128 * 1_000_000_000 + m.ctime_nsec() as i128 + 500_000_000,
            )
        };
        let dos = "C:\\racy-test\\r.ini";
        let val = |p: &Parsed| model::get_string(p, Some("S"), Some("k"), None, 64, false);
        std::fs::write(&f, b"[S]\r\nk=one\r\n").unwrap();
        let a = load(dos, &resolve, &clock).unwrap();
        assert_eq!(val(&a), Some((3, b"one\0".to_vec())));
        let racy = |d: &str| {
            let g = CACHE.lock().unwrap();
            g.as_ref().unwrap().get(d).unwrap().src.is_some()
        };
        assert!(racy(dos), "a file just written is kept with its bytes");
        // the same bytes: the parsed file is reused
        let before = {
            let g = CACHE.lock().unwrap();
            let e = g.as_ref().unwrap().get(dos).unwrap();
            (e.src.clone().unwrap(), e.cost)
        };
        let b = load(dos, &resolve, &clock).unwrap();
        assert!(std::sync::Arc::ptr_eq(&a, &b));
        {
            // the hit updated the entry in place: the same kept bytes and cost, the file's stamp
            let g = CACHE.lock().unwrap();
            let e = g.as_ref().unwrap().get(dos).unwrap();
            assert!(std::sync::Arc::ptr_eq(e.src.as_ref().unwrap(), &before.0));
            assert_eq!(e.cost, before.1);
            assert_eq!(Some(e.stamp), stamp_of(&unix));
        }
        // other bytes of the same size: parsed again
        std::fs::write(&f, b"[S]\r\nk=two\r\n").unwrap();
        let c = load(dos, &resolve, &clock).unwrap();
        assert_eq!(val(&c), Some((3, b"two\0".to_vec())));
        // settled (timestamps 10 s old): the entry drops its bytes
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(10);
        std::fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // (ctime cannot be set back: the entry stays racy, still served by content)
        let d = load(dos, &resolve, &clock).unwrap();
        assert!(std::sync::Arc::ptr_eq(&c, &d));
        // removed: declined, and served again from the re-resolved name
        std::fs::remove_file(&f).unwrap();
        assert!(load(dos, &resolve, &clock).is_none());
        std::fs::write(&f, b"[S]\r\nk=three\r\n").unwrap();
        assert_eq!(
            val(&load(dos, &resolve, &clock).unwrap()),
            Some((5, b"three\0".to_vec()))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_file_regular_only() {
        let dir = std::env::temp_dir().join(format!("nini-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.ini");
        std::fs::write(&f, b"[S]\r\nk=v\r\n").unwrap();
        let c = std::ffi::CString::new(f.to_str().unwrap()).unwrap();
        let (st, b) = read_file(&c).unwrap();
        assert_eq!((st.2, b.as_slice()), (10, &b"[S]\r\nk=v\r\n"[..]));
        // a FIFO is refused without blocking
        let fifo = std::ffi::CString::new(dir.join("p").to_str().unwrap()).unwrap();
        // SAFETY: a fresh path in the test's own directory.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(read_file(&fifo).is_none());
        // a directory too
        let d = std::ffi::CString::new(dir.to_str().unwrap()).unwrap();
        assert!(read_file(&d).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn declines() {
        let p = parse("[S]\r\nk=v\r\nn=12345678901\r\n");
        assert_eq!(get_string(&p, Some("S"), Some("k"), None, 1, false), None);
        assert_eq!(get_string(&p, Some("S"), None, None, 2, false), None);
        assert_eq!(get_string(&p, None, None, None, 3, false), None); // "S\0\0" does not fit in 3
        assert_eq!(
            get_string(&p, None, None, None, 4, false),
            Some((2, b"S\0\0".to_vec()))
        );
        assert_eq!(get_int(&p, "S", "n", 5), None);
        assert_eq!(decode(b"[S]\r\nk=\xe9\r\n"), None);
        assert!(served_name("C:\\app\\x.ini"));
        assert!(
            !served_name("x.ini")
                && !served_name("C:\\windows\\x.ini")
                && !served_name("D:\\a\\WIN.INI")
        );
        assert!(!served_name("C:\\a\\..\\b.ini") && !served_name("\\\\srv\\s\\x.ini"));
        // Any IniFileMapping entry for the file declines it; unknown declines all
        mapping::TEST_NAMES.with(|t| *t.borrow_mut() = Some(vec!["app.ini"]));
        assert!(!served_name("C:\\x\\APP.INI") && served_name("C:\\x\\other.ini"));
        mapping::TEST_NAMES.with(|t| *t.borrow_mut() = None);
        assert!(!served_name("C:\\x\\other.ini"));
        mapping::TEST_NAMES.with(|t| *t.borrow_mut() = Some(Vec::new()));
        // The memory estimate counts sections and entries
        let p = parse("[S]\r\na=1\r\nb=2\r\n");
        assert_eq!(cost(16, &p), 16 + PER_ITEM * 4); // (the unnamed part, [S], a, b)
    }
}
