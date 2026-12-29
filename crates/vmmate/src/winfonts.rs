//! vmmate's own font set inside the Windows environment.
//!
//! DirectWrite builds its system collection from the file paths in
//! `HKLM\Software\Microsoft\Windows NT\CurrentVersion\Fonts` (Wine dwrite
//! `create_system_path_list`: a bare file name is under `C:\windows\fonts`, names starting
//! `@` are skipped). win32u writes every external face there: the Mac's fonts and Wine's own
//! data fonts, as `\??\unix\...` paths (no Z: drive). WPF turns
//! DirectWrite's file path into a `System.Uri`, which rejects those, so every WPF app
//! (HandBrake) died measuring its first text.
//!
//! `apply` (env_create and base_update, after `fontpaths::apply`) is additive by default
//! ([`View::Additive`]): every existing value stays, so DirectWrite apps (Chromium, CEF,
//! Electron, Steam) keep the Mac's CJK and emoji fonts for fallback, and
//! - our open font set (Liberation, Carlito, Caladea, Selawik; `scripts/fetch-fonts.py`,
//!   sha256-pinned official releases) goes to `C:\windows\Fonts` with bare-name values, as
//!   on Windows, and so does the window-button font built in memory (`symbolfont`);
//! - Wine's data fonts are mirrored to `C:\windows\Fonts\wine\` (a subdirectory: win32u's
//!   directory scan does not descend, so GDI keeps the indexed data-directory faces)
//!   and their values that pointed at the engine's data directory point there (Wine's own
//!   files, not the Mac's);
//! - the Mac's registered font files get a Windows path: `C:\windows\Fonts\host\<posix path>`, a
//!   symlink to the file ([`host_target_ok`]: system-owned, read-only, under the system font
//!   roots; link hygiene keeps exactly these, [`host_link_ok`]), and their non-`@` HKLM values
//!   point there, a path WPF's System.Uri accepts. External Fonts keeps the unix path, so
//!   win32u finds each face registered; engine patch 0237 writes the link path for faces it
//!   registers later. No new Mac file becomes reachable: the same files, under `/System`, which
//!   the sandbox already lets the engine read;
//! - only with the explicit switch `VMMATE_DWRITE_FONTS=windows-only` ([`View::WindowsOnly`]):
//!   the Mac-shadowed data-font names (Tahoma, Wingdings) point at the mirror too and the
//!   Mac's values (and their host links) leave the two HKLM keys (WPF, which rejects those paths, then
//!   sees only Windows-side files; DirectWrite loses the Mac's CJK/emoji fallback). They stay in
//!   `HKCU\Software\Wine\Fonts\External Fonts`, so win32u's `update_external_font_keys` finds
//!   each face registered (same file) and does not write it back. GDI still lists the Mac's
//!   fonts: win32u loads them from the host font list, not from these keys;
//! - `HKCU\Software\Wine\Fonts\Replacements` names the metric-compatible family for a missing
//!   Windows family (Arial -> Liberation Sans, Segoe UI -> Selawik, ...): win32u and dwrite
//!   both apply it only when the family itself is absent, so GDI keeps the Mac's Arial.
//!
//! Every file is written below the prefix without following links (`guestfs`); a key that
//! changes gets a new `#time=` (win32u's registry font snapshot, keys on it).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::error::Result;
use crate::services::{key_body, write_reg};

/// File, full face name (the HKLM value is `<full name> (TrueType)`). The fonts of
/// `scripts/fetch-fonts.py`; a file missing from the store is skipped.
pub const SET: &[(&str, &str)] = &[
    ("LiberationSans-Regular.ttf", "Liberation Sans"),
    ("LiberationSans-Bold.ttf", "Liberation Sans Bold"),
    ("LiberationSans-Italic.ttf", "Liberation Sans Italic"),
    (
        "LiberationSans-BoldItalic.ttf",
        "Liberation Sans Bold Italic",
    ),
    ("LiberationSerif-Regular.ttf", "Liberation Serif"),
    ("LiberationSerif-Bold.ttf", "Liberation Serif Bold"),
    ("LiberationSerif-Italic.ttf", "Liberation Serif Italic"),
    (
        "LiberationSerif-BoldItalic.ttf",
        "Liberation Serif Bold Italic",
    ),
    ("LiberationMono-Regular.ttf", "Liberation Mono"),
    ("LiberationMono-Bold.ttf", "Liberation Mono Bold"),
    ("LiberationMono-Italic.ttf", "Liberation Mono Italic"),
    (
        "LiberationMono-BoldItalic.ttf",
        "Liberation Mono Bold Italic",
    ),
    ("Carlito-Regular.ttf", "Carlito Regular"),
    ("Carlito-Bold.ttf", "Carlito Bold"),
    ("Carlito-Italic.ttf", "Carlito Italic"),
    ("Carlito-BoldItalic.ttf", "Carlito Bold Italic"),
    ("Caladea-Regular.ttf", "Caladea Regular"),
    ("Caladea-Bold.ttf", "Caladea Bold"),
    ("Caladea-Italic.ttf", "Caladea Italic"),
    ("Caladea-BoldItalic.ttf", "Caladea Bold Italic"),
    ("selawk.ttf", "Selawik"),
    ("selawkb.ttf", "Selawik Bold"),
    ("selawkl.ttf", "Selawik Light"),
    ("selawksb.ttf", "Selawik Semibold"),
    ("selawksl.ttf", "Selawik Semilight"),
];

/// Windows family -> fallback family (`Replacements`; set only where the user has no value of
/// their own):
/// - Arial / Times / Courier / Calibri / Cambria / Segoe UI -> our metric-compatible open set;
/// - Segoe Fluent Icons -> `VMMate Symbols` (our generated window caption glyphs). Not Segoe MDL2
///   Assets: a program that only checks that the family exists would show boxes for other icons.
pub const REPLACEMENTS: &[(&str, &str)] = &[
    ("Arial", "Liberation Sans"),
    ("Microsoft Sans Serif", "Liberation Sans"),
    ("Times New Roman", "Liberation Serif"),
    ("Courier New", "Liberation Mono"),
    ("Consolas", "Liberation Mono"),
    ("Calibri", "Carlito"),
    ("Cambria", "Caladea"),
    ("Segoe UI", "Selawik"),
    ("Segoe UI Light", "Selawik Light"),
    ("Segoe UI Semilight", "Selawik Semilight"),
    ("Segoe UI Semibold", "Selawik Semibold"),
    ("Segoe Fluent Icons", crate::symbolfont::FAMILY),
];

/// Wine's data fonts by file: their face's full name. A Mac face of the same name wins in win32u
/// (a newer version: the Mac's Tahoma, Wingdings), so the HKLM value named after it held the
/// Mac's path and the data file had none; the mirror gets that value instead.
const DATA_FACES: &[(&str, &str)] = &[
    ("marlett.ttf", "Marlett"),
    ("symbol.ttf", "Symbol"),
    ("tahoma.ttf", "Tahoma"),
    ("tahomabd.ttf", "Tahoma Bold"),
    ("webdings.ttf", "Webdings"),
    ("wingding.ttf", "Wingdings"),
];

/// What DirectWrite's view (the two HKLM Fonts keys) becomes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    /// Our set and the data-font mirror are added; every existing value (the Mac's fonts) stays.
    Additive,
    /// Windows-side files only: the Mac's values are removed (explicit switch).
    WindowsOnly,
}

/// The switch that turns on [`View::WindowsOnly`].
pub const VIEW_SWITCH: &str = "VMMATE_DWRITE_FONTS";

impl View {
    /// `VMMATE_DWRITE_FONTS`: `windows-only` is the only value that removes anything; unset or
    /// anything else is additive.
    pub fn from_env() -> Self {
        let v = std::env::var(VIEW_SWITCH).ok();
        Self::parse(v.as_deref())
    }

    fn parse(v: Option<&str>) -> Self {
        match v.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("windows-only") => Self::WindowsOnly,
            _ => Self::Additive,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Additive => "additive",
            Self::WindowsOnly => "windows-only",
        }
    }

    /// The view for a prefix made from base `base`: windows-only when the base has it (its Mac
    /// values are gone: additive cannot bring them back), else [`View::from_env`].
    pub fn for_base(bases_root: Option<&Path>, base: &str) -> Self {
        match bases_root.and_then(|r| base_view(r, base)) {
            Some(Self::WindowsOnly) => Self::WindowsOnly,
            _ => Self::from_env(),
        }
    }
}

/// Controller records of the view a base was given, `<bases root>/.fonts/<base>.json` =
/// `{"view": "additive"|"windows-only"}` (outside every prefix: no guest writes it).
const VIEW_DIR: &str = ".fonts";

fn view_record(bases_root: &Path, base: &str) -> Option<PathBuf> {
    (!base.is_empty() && !base.contains('/') && !base.starts_with('.'))
        .then(|| bases_root.join(VIEW_DIR).join(format!("{base}.json")))
}

/// Base `base`'s recorded view; None without a record (a base made before the records, or one
/// the step skipped).
pub fn base_view(bases_root: &Path, base: &str) -> Option<View> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(view_record(bases_root, base)?)
        .ok()?;
    let mut text = String::new();
    if !f.metadata().is_ok_and(|m| m.is_file()) || f.take(4096).read_to_string(&mut text).is_err() {
        return None;
    }
    let v: Value = serde_json::from_str(&text).ok()?;
    match v["view"].as_str()? {
        "windows-only" => Some(View::WindowsOnly),
        "additive" => Some(View::Additive),
        _ => None,
    }
}

/// Record the view `apply` reported (its JSON) for base `base`; no record when it reported none
/// (skipped). A windows-only base stays windows-only.
pub fn record_base_view(bases_root: &Path, base: &str, applied: &Value) -> Result<()> {
    let Some(path) = view_record(bases_root, base) else {
        return Ok(());
    };
    let Some(view) = applied["view"].as_str() else {
        // no view (the step skipped): no record, not an older base's of the same name
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(crate::error::Error::io_path("remove", &path, e))
            }
            _ => Ok(()),
        };
    };
    let dir = bases_root.join(VIEW_DIR);
    if let Err(e) = std::fs::create_dir(&dir)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(crate::error::Error::io_path("create", &dir, e));
    }
    let bytes = serde_json::to_vec(&json!({"view": view}))
        .map_err(|e| crate::error::Error::io("serialize font view", e.into()))?;
    crate::policy::write_durable(&path, &bytes)
}

/// The store holds the set when this file is there.
const SENTINEL: &str = "LiberationSans-Regular.ttf";
/// Store directory below vmmate's home (`scripts/fetch-fonts.py` fills it).
pub const HOME_STORE: &str = "fonts/vmmate-1";

const SYSTEM_KEYS: &[&str] = &[
    "Software\\Microsoft\\Windows\\CurrentVersion\\Fonts",
    "Software\\Microsoft\\Windows NT\\CurrentVersion\\Fonts",
];
const REPLACEMENTS_KEY: &str = "Software\\Wine\\Fonts\\Replacements";
const UNIX: &str = "\"\\\\??\\\\unix\\\\";
/// What follows the engine's root in a data font's path, as .reg text (see fontpaths).
const DATA_FONTS: &str = "\\\\share\\\\wine\\\\fonts\\\\";
/// The data-font mirror, as the .reg text of its Windows path.
const MIRROR_REG: &str = "C:\\\\windows\\\\Fonts\\\\wine\\\\";
/// Fonts files are at most this big (the set's largest is 0.8 MB; Wine's 0.6 MB).
const FILE_CAP: u64 = 64 << 20;

/// Where the Mac's registered font files get a Windows path (see [`host_link_ok`]).
pub const HOST_DIR: &str = "drive_c/windows/Fonts/host";
/// [`HOST_DIR`] as the .reg text of its Windows path.
const HOST_REG: &str = "C:\\\\windows\\\\Fonts\\\\host\\\\";
/// [`HOST_REG`] as the start of a value's .reg data (with its quote).
const HOST_REG_Q: &str = "\"C:\\\\windows\\\\Fonts\\\\host\\\\";
/// The Mac font locations a host link may lead to: on the sealed system volume, or the
/// MobileAsset fonts macOS downloads (system-owned, read-only for the user). The sandbox already
/// lets every engine process read `/System`.
const HOST_ROOTS: &[&str] = &[
    "/System/Library/Fonts/",
    "/System/Library/AssetsV2/com_apple_MobileAsset_Font",
];

/// macOS system accounts are below this uid (root; `_nsurlsessiond` owns the downloaded fonts).
const SYSTEM_UID_END: u32 = 500;

/// A Mac font file a host link may lead to: an absolute, canonical path (no `.`/`..`, no link on
/// the way) under [`HOST_ROOTS`], to a regular file owned by a system account (root,
/// `_nsurlsessiond`) that this user cannot write.
pub fn host_target_ok(target: &Path) -> bool {
    host_target_meta(target).is_some()
}

/// The lexical half of [`host_target_ok`], before any syscall: `target` as text when it is
/// absolute, under [`HOST_ROOTS`], every component after the root a plain name (no `.`/`..`, no
/// empty one: no `//`, no trailing `/`). Paths built from guest-writable registry values and link
/// names pass this first, so the controller never stats a Mac path outside the font roots (a
/// TCC-protected folder).
fn host_target_lexical(target: &Path) -> Option<&str> {
    let s = target.to_str()?;
    // on the text, not `components()`, which drops `.` and empty components silently
    (HOST_ROOTS.iter().any(|r| s.starts_with(r))
        && !s
            .split('/')
            .skip(1)
            .any(|c| c.is_empty() || c == "." || c == ".."))
    .then_some(s)
}

#[cfg(test)]
thread_local! {
    /// Paths from registry values or the host list that reached a filesystem syscall (tests).
    static PATH_SYSCALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`host_target_ok`], with the target's metadata. The parents that passed (real directories,
/// never links: the system font roots are root-owned) are remembered, so link hygiene, which
/// rechecks every kept link at each walk, pays one `lstat` and one `access` per link.
fn host_target_meta(target: &Path) -> Option<std::fs::Metadata> {
    use std::os::unix::fs::MetadataExt;
    static REAL_DIRS: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());
    let s = host_target_lexical(target)?;
    let m = std::fs::symlink_metadata(target).ok()?;
    if !m.is_file() || m.uid() >= SYSTEM_UID_END {
        return None;
    }
    // no link on the way (lstat of every parent; not canonicalize, which returns the name's
    // on-disk Unicode normalization: CoreText's NFC `ヒラギノ` vs NFD on disk)
    let parent = target.parent()?;
    let known = REAL_DIRS
        .lock()
        .is_ok_and(|d| d.iter().any(|p| p == parent));
    if !known {
        let mut p = Some(parent);
        while let Some(d) = p.filter(|d| d.parent().is_some()) {
            let ok = std::fs::symlink_metadata(d).is_ok_and(|m| {
                m.is_dir() && !m.file_type().is_symlink() && m.uid() < SYSTEM_UID_END
            });
            if !ok {
                return None;
            }
            p = d.parent();
        }
        if let Ok(mut d) = REAL_DIRS.lock() {
            if d.len() >= 4096 {
                d.clear();
            }
            d.push(parent.to_path_buf());
        }
    }
    let c = std::ffi::CString::new(s).ok()?;
    // SAFETY: c is a valid C string; access only reports.
    (unsafe { libc::access(c.as_ptr(), libc::W_OK) } != 0).then_some(m)
}

/// Whether the link at `rel` (relative to the environment's root) with text `target` is a host
/// font link the controller makes and link hygiene keeps: `<HOST_DIR>/<the Mac path>` where the
/// Mac path, read as the link's name, is the very file `target` names (same device and inode:
/// APFS matches names whatever their Unicode normalization, so `ヒラギノ` NFC and NFD are one
/// name), and [`host_target_ok`].
pub fn host_link_ok(rel: &Path, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Some(mac) = rel
        .to_str()
        .and_then(|r| r.strip_prefix(HOST_DIR))
        .and_then(|r| r.strip_prefix('/'))
    else {
        return false;
    };
    // the link's name is the guest's too (a planted `host/Users/<me>/Desktop/x.ttf`)
    let mac = Path::new("/").join(mac);
    if host_target_lexical(&mac).is_none() {
        return false;
    }
    let Some(t) = host_target_meta(target) else {
        return false;
    };
    std::fs::symlink_metadata(&mac).is_ok_and(|m| m.dev() == t.dev() && m.ino() == t.ino())
}

/// The text of a .reg string (between its quotes) decoded as wineserver writes it (`\\`, `\"`,
/// `\xHHHH` with 1-4 hex digits, UTF-16 surrogate pairs). None for anything else (C and octal
/// escapes, unpaired surrogates): such a value is left alone.
fn decode_reg(s: &str) -> Option<String> {
    let mut units: Vec<u16> = Vec::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\\' {
            let mut b = [0u16; 2];
            units.extend_from_slice(c.encode_utf16(&mut b));
            continue;
        }
        match it.next()? {
            '\\' => units.push(b'\\'.into()),
            '"' => units.push(b'"'.into()),
            'x' => {
                let mut v: u32 = 0;
                let mut n = 0;
                while n < 4 {
                    let Some(d) = it.peek().and_then(|c| c.to_digit(16)) else {
                        break;
                    };
                    v = v * 16 + d;
                    n += 1;
                    it.next();
                }
                if n == 0 {
                    return None;
                }
                units.push(v as u16);
            }
            _ => return None,
        }
    }
    String::from_utf16(&units).ok()
}

/// The Mac file a `\??\unix` value's or a host-link value's .reg text (with its quotes) names,
/// as a POSIX path; None for any other value or one that does not decode.
fn host_path(data: &str) -> Option<PathBuf> {
    let rest = data
        .strip_prefix(UNIX)
        .or_else(|| data.strip_prefix(HOST_REG_Q))?
        .strip_suffix('"')?;
    let s = decode_reg(rest)?;
    // a file name with a backslash has no unambiguous POSIX spelling here
    (!s.contains('/')).then(|| PathBuf::from(format!("/{}", s.replace('\\', "/"))))
}

/// The host (Mac) values of the HKLM Fonts keys (not the engine's data fonts), at their unix path
/// or already at their link: their .reg data. `@` vertical names share their files with the
/// upright ones.
fn host_values(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for key in SYSTEM_KEYS {
        let Some((body, end)) = key_body(text, key) else {
            continue;
        };
        for line in text[body..end].split_inclusive('\n') {
            if let Some((_, data)) = value_line(line)
                && ((data.starts_with(UNIX) && !data.contains(DATA_FONTS))
                    || data.starts_with(HOST_REG_Q))
                && !out.iter().any(|d| d == data)
            {
                out.push(data.to_string());
            }
        }
    }
    out
}

/// Make the host links below `prefix` for the files `values` (HKLM .reg data) name and the files
/// of `host_list` (the host font list win32u loads, `hostfonts`: NUL-terminated POSIX paths; it
/// registers each of them, so a base that never booted a GUI process gets its links too). Returns
/// the values whose link is in place, the links in place and those made now.
fn make_host_links(
    prefix: &Path,
    values: &[String],
    host_list: Option<&[u8]>,
    failed: &mut Vec<String>,
) -> (std::collections::HashSet<String>, usize, usize) {
    let mut targets: Vec<PathBuf> = values.iter().filter_map(|d| host_path(d)).collect();
    targets.extend(
        host_list
            .unwrap_or_default()
            .split(|&b| b == 0)
            .filter_map(|p| std::str::from_utf8(p).ok())
            .filter(|p| p.starts_with('/'))
            .map(PathBuf::from),
    );
    // values come from the guest-writable registry: no syscall on a path outside the roots
    targets.retain(|t| host_target_lexical(t).is_some());
    #[cfg(test)]
    PATH_SYSCALLS.with(|c| c.set(c.get() + targets.len()));
    // one link per file: the registry's spelling first (CoreText's list spells some names in
    // another Unicode normalization; APFS takes both as one name)
    let mut seen = std::collections::HashSet::new();
    targets.retain(|t| {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(t).is_ok_and(|m| seen.insert((m.dev(), m.ino())))
    });
    let mut ok = std::collections::HashSet::new();
    let mut made = 0;
    for target in targets {
        if !host_target_ok(&target) {
            continue;
        }
        let rel = target.strip_prefix("/").unwrap_or(&target);
        match crate::guestfs::symlink_atomic(prefix, &prefix.join(HOST_DIR).join(rel), &target) {
            Ok(m) => {
                made += usize::from(m);
                ok.insert(target);
            }
            Err(e) => failed.push(e.to_string()),
        }
    }
    let linked = values
        .iter()
        .filter(|d| host_path(d).is_some_and(|p| ok.contains(&p)))
        .cloned()
        .collect();
    (linked, ok.len(), made)
}

/// Whether `target`'s host link below `prefix` is in place: the link's text is `target`, or it
/// leads to the same file (CoreText's list and the registry spell some names in different Unicode
/// normalizations; APFS takes both as one name). Only after link hygiene, on a stopped prefix:
/// hygiene keeps no other link under [`HOST_DIR`].
fn host_link_in_place(prefix: &Path, target: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // `target` may come from a guest-writable registry value (`\??\unix\..\..`): the lexical
    // gate goes before any syscall, on the link's path and on the target
    if host_target_lexical(target).is_none() {
        return false;
    }
    let Ok(rel) = target.strip_prefix("/") else {
        return false;
    };
    #[cfg(test)]
    PATH_SYSCALLS.with(|c| c.set(c.get() + 1));
    let link = prefix.join(HOST_DIR).join(rel);
    match std::fs::read_link(&link) {
        Ok(t) if t == target => true,
        Ok(_) => match (std::fs::metadata(&link), std::fs::symlink_metadata(target)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        },
        Err(_) => false,
    }
}

/// What [`launch_links`] last saw of an environment's system.reg: (length, mtime ns). The
/// registry pass is skipped while it is unchanged and no link was made.
pub type RegStamp = (u64, i128);

fn reg_stamp(path: &Path) -> Option<RegStamp> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::symlink_metadata(path).ok()?;
    Some((
        m.len(),
        m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
    ))
}

/// The host links at a cold launch of an environment in the additive view (stopped prefix, after
/// link hygiene, before the boot). A font the Mac added since env_create (a MobileAsset font
/// downloaded later) gets its link now, so win32u (patch 0237) registers it at its drive path
/// instead of `\??\unix` (which WPF's System.Uri rejects). One `readlink` per file of the host
/// list under [`HOST_ROOTS`]; only a missing link pays the full check ([`make_host_links`]).
/// Then the HKLM values follow the links: a `\??\unix` value whose link is now in place moves to
/// it, a host-link value whose link is gone leaves. That pass reads system.reg only when a link
/// was made or the file changed since `seen` ([`RegStamp`]); returns the stamp to keep.
pub fn launch_links(
    prefix: &Path,
    host_list: Option<&[u8]>,
    seen: Option<RegStamp>,
) -> Result<(Value, Option<RegStamp>)> {
    let mut missing: Vec<u8> = Vec::new();
    let mut checked = 0;
    for p in host_list
        .unwrap_or_default()
        .split(|&b| b == 0)
        .filter_map(|p| std::str::from_utf8(p).ok())
        .filter(|p| HOST_ROOTS.iter().any(|r| p.starts_with(r)))
    {
        checked += 1;
        if !host_link_in_place(prefix, Path::new(p)) {
            missing.extend_from_slice(p.as_bytes());
            missing.push(0);
        }
    }
    let mut failed = Vec::new();
    let made = if missing.is_empty() {
        0
    } else {
        make_host_links(prefix, &[], Some(&missing), &mut failed).2
    };
    let sys = prefix.join("system.reg");
    let stamp = reg_stamp(&sys);
    let mut values = 0;
    let read = made > 0 || stamp.is_none() || stamp != seen;
    let mut keep = stamp;
    if read && let Some(text) = crate::services::read_reg(&sys)? {
        let hosted = |d: &str| host_path(d).is_some_and(|p| host_link_in_place(prefix, &p));
        let edit = FontsEdit {
            set: &[],
            mirrored: &|_| false,
            remove_host: false,
            hosted: &hosted,
        };
        let (text, n) = edit_system(text, &edit, filetime_now());
        if n > 0 {
            write_reg(&sys, &text)?;
            values = n;
            keep = reg_stamp(&sys);
        }
    }
    Ok((
        json!({"checked": checked, "made": made, "registry_read": read, "values_changed": values,
               "failed": failed}),
        keep,
    ))
}

/// The font store: `VMMATE_FONTS`, else the app bundle's `Contents/Resources/fonts`, else
/// `<home>/fonts/vmmate-1`; only one that holds the set.
pub fn store(home: &Path) -> Option<PathBuf> {
    let has = |p: &Path| p.join(SENTINEL).is_file();
    if let Some(p) = std::env::var_os("VMMATE_FONTS") {
        let p = PathBuf::from(p);
        return has(&p).then_some(p);
    }
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|e| std::fs::canonicalize(e).ok())
        .and_then(|e| e.parent().map(|d| d.join("../Resources/fonts")));
    bundled
        .into_iter()
        .chain(std::iter::once(home.join(HOME_STORE)))
        .find(|p| has(p))
}

/// Now as a Windows FILETIME (100 ns units since 1601), the unit of wineserver's key times.
fn filetime_now() -> u64 {
    let since_1970 = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    116_444_736_000_000_000 + (since_1970.as_nanos() / 100) as u64
}

/// `"name"=data` of a value line (name without quotes, data as written), None for anything else
/// (comments, continuation lines, `@=`).
fn value_line(line: &str) -> Option<(&str, &str)> {
    let l = line.trim_end_matches(['\n', '\r']);
    let rest = l.strip_prefix('"')?;
    let eq = rest.find("\"=")?;
    Some((&rest[..eq], &rest[eq + 2..]))
}

/// What to do with the value lines of the HKLM Fonts keys.
struct FontsEdit<'a> {
    /// (value name, .reg data) to have in the key.
    set: &'a [(String, String)],
    /// data-font file name -> mirrored (the value then points at the mirror)
    mirrored: &'a dyn Fn(&str) -> bool,
    /// remove the host (Mac) `\??\unix` values ([`View::WindowsOnly`])
    remove_host: bool,
    /// a host value's .reg data (unix or link path) -> its link is in place (a unix value then
    /// points at the link; a link value without it is removed)
    hosted: &'a dyn Fn(&str) -> bool,
}

/// One key's body rewritten: (new body lines, changed values).
fn edit_fonts_body(body: &str, e: &FontsEdit) -> (String, usize) {
    let mut out = String::with_capacity(body.len());
    let mut changed = 0;
    let mut seen = vec![false; e.set.len()];
    let mut time_at = None;
    for line in body.split_inclusive('\n') {
        if line.starts_with("#time=") {
            time_at = Some(out.len());
            out.push_str(line);
            continue;
        }
        let Some((name, data)) = value_line(line) else {
            out.push_str(line);
            continue;
        };
        if let Some(i) = e.set.iter().position(|(n, _)| n.eq_ignore_ascii_case(name)) {
            seen[i] = true;
            if data == e.set[i].1 {
                out.push_str(line);
            } else {
                out.push_str(&format!("\"{name}\"={}\n", e.set[i].1));
                changed += 1;
            }
            continue;
        }
        // a host value already at its link: leaves the view on the explicit switch, or when its
        // link is gone (the Mac removed the file, or link hygiene the link). win32u deletes such
        // a value only for a face External Fonts lists; one apply linked before the first boot
        // would stay, naming a missing file.
        if data.starts_with(HOST_REG_Q) {
            if e.remove_host || !(e.hosted)(data) {
                changed += 1;
            } else {
                out.push_str(line);
            }
            continue;
        }
        if !data.starts_with(UNIX) || !data.ends_with('"') {
            out.push_str(line);
            continue;
        }
        // a data font: to the mirror when it is there
        let inner = &data[1..data.len() - 1];
        if let Some(at) = inner.rfind(DATA_FONTS) {
            let file = &inner[at + DATA_FONTS.len()..];
            if !file.is_empty() && !file.contains(['\\', '/', '"']) && (e.mirrored)(file) {
                out.push_str(&format!("\"{name}\"=\"{MIRROR_REG}{file}\"\n"));
                changed += 1;
            } else {
                out.push_str(line);
            }
            continue;
        }
        // `@` (vertical) faces: dwrite skips them, win32u writes them back every session as unix
        // paths (patch 0237 too), and load_registry_fonts adds their file in every GUI process
        // (never matched by full name): at a link path, an unindexed FreeType parse (+3 ms)
        if name.starts_with('@') {
            out.push_str(line);
            continue;
        }
        // a host (Mac) font: out of the DirectWrite view only on the explicit switch; else at
        // its link's Windows path when the link is there (WPF needs a drive path)
        if e.remove_host {
            changed += 1;
        } else if (e.hosted)(data) {
            out.push_str(&format!("\"{name}\"=\"{HOST_REG}{}\n", &data[UNIX.len()..]));
            changed += 1;
        } else {
            out.push_str(line);
        }
    }
    let mut add = String::new();
    for (i, (n, d)) in e.set.iter().enumerate() {
        if !seen[i] {
            add.push_str(&format!("\"{n}\"={d}\n"));
            changed += 1;
        }
    }
    let at = time_at.map_or(0, |t| {
        t + out[t..].find('\n').map_or(out.len() - t, |n| n + 1)
    });
    out.insert_str(at, &add);
    (out, changed)
}

/// Replace the `#time=` of the key whose body starts at `body` (or add one) with `now`, or the
/// old time + 1 when that is later.
fn bump_time(body: &str, now: u64) -> String {
    let mut old = None;
    let mut rest = String::with_capacity(body.len());
    for line in body.split_inclusive('\n') {
        if let Some(t) = line.strip_prefix("#time=") {
            old = u64::from_str_radix(t.trim_end(), 16).ok();
            continue;
        }
        rest.push_str(line);
    }
    let time = now.max(old.map_or(0, |t| t.saturating_add(1)));
    format!("#time={time:x}\n{rest}")
}

/// system.reg text with the two HKLM Fonts keys edited. (text, changed values)
fn edit_system(mut text: String, e: &FontsEdit, now: u64) -> (String, usize) {
    let mut total = 0;
    for key in SYSTEM_KEYS {
        let Some((body, end)) = key_body(&text, key) else {
            continue;
        };
        let (new, n) = edit_fonts_body(&text[body..end], e);
        if n > 0 {
            total += n;
            let new = bump_time(&new, now);
            text.replace_range(body..end, &new);
        }
    }
    (text, total)
}

/// user.reg text with the missing `Replacements` values added (the key made when absent).
fn edit_user(mut text: String, now: u64) -> (String, usize) {
    let line = |a: &str, b: &str| format!("\"{a}\"=\"{b}\"\n");
    match key_body(&text, REPLACEMENTS_KEY) {
        Some((body, end)) => {
            let have: Vec<String> = text[body..end]
                .split_inclusive('\n')
                .filter_map(|l| value_line(l).map(|(n, _)| n.to_ascii_lowercase()))
                .collect();
            let add: String = REPLACEMENTS
                .iter()
                .filter(|(a, _)| !have.contains(&a.to_ascii_lowercase()))
                .map(|(a, b)| line(a, b))
                .collect();
            let n = add.lines().count();
            if n > 0 {
                let new = bump_time(&format!("{add}{}", &text[body..end]), now);
                text.replace_range(body..end, &new);
            }
            (text, n)
        }
        None => {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            let secs = now.saturating_sub(116_444_736_000_000_000) / 10_000_000;
            text.push_str(&format!(
                "\n[{}] {secs}\n#time={now:x}\n",
                REPLACEMENTS_KEY.replace('\\', "\\\\")
            ));
            for (a, b) in REPLACEMENTS {
                text.push_str(&line(a, b));
            }
            (text, REPLACEMENTS.len())
        }
    }
}

/// Write `want` to `dest` below `prefix` (without following links) unless the same bytes are
/// already there. True when written.
fn sync_bytes(prefix: &Path, want: &[u8], dest: &Path) -> Result<bool> {
    if want.len() as u64 > FILE_CAP {
        return Ok(false);
    }
    match crate::guestfs::read_capped(prefix, dest, FILE_CAP) {
        Ok(have) if have == want => return Ok(false),
        _ => {}
    }
    crate::guestfs::write_atomic(prefix, dest, want, 0o644)?;
    Ok(true)
}

/// Copy `src` (a trusted host file) to `dest` below `prefix` unless the same bytes are there.
/// True when copied.
fn sync_file(prefix: &Path, src: &Path, dest: &Path) -> Result<bool> {
    let want = std::fs::read(src).map_err(|e| crate::error::Error::io_path("read", src, e))?;
    sync_bytes(prefix, &want, dest)
}

/// Apply to a stopped prefix. `store`: the font store ([`store`]); `wine_root`: the engine's
/// `.../Wine.app/Contents/Resources/wine` (for the data-font mirror), if known.
/// `view`: [`View::for_base`] in env_create and base_update; `host_list`: the host font list
/// (`hostfonts::current`), whose files get host links too.
pub fn apply(
    prefix: &Path,
    store: Option<&Path>,
    wine_root: Option<&Path>,
    view: View,
    host_list: Option<&[u8]>,
) -> Result<Value> {
    let Some(store) = store else {
        return Ok(json!({"skipped": "no font store (scripts/fetch-fonts.py)"}));
    };
    let fonts = prefix.join("drive_c/windows/Fonts");
    // A guest-made link or file where the directory belongs leaves the environment as it is
    // (its own doing; env_create and base_update go on).
    if let Err(e) = crate::guestfs::create_dir_all(prefix, &fonts) {
        return Ok(json!({"skipped": format!("C:\\windows\\Fonts: {e}")}));
    }
    let mut copied = 0;
    let mut failed: Vec<String> = Vec::new();
    // a file that cannot be written (a directory a guest put at its name) is left out, unregistered
    let mut record = |res: Result<bool>, failed: &mut Vec<String>| match res {
        Ok(c) => {
            copied += usize::from(c);
            true
        }
        Err(e) => {
            failed.push(e.to_string());
            false
        }
    };
    let mut set = Vec::new();
    for (file, full) in SET {
        let src = store.join(file);
        if !src.is_file() {
            continue;
        }
        if !record(sync_file(prefix, &src, &fonts.join(file)), &mut failed) {
            continue;
        }
        set.push((format!("{full} (TrueType)"), format!("\"{file}\"")));
    }
    let ours = set.len();
    // Wine's data fonts, mirrored
    let data = wine_root.map(|r| r.join("share/wine/fonts"));
    let mirror = fonts.join("wine");
    let mut mirrored: Vec<String> = Vec::new();
    if let Some(data) = data
        .as_deref()
        .filter(|d| d.is_dir())
        .filter(|_| crate::guestfs::create_dir_all(prefix, &mirror).is_ok())
    {
        let rd =
            std::fs::read_dir(data).map_err(|e| crate::error::Error::io_path("list", data, e))?;
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Some(n) = name.to_str() else { continue };
            let lower = n.to_ascii_lowercase();
            if !(lower.ends_with(".ttf") || lower.ends_with(".otf") || lower.ends_with(".ttc")) {
                continue;
            }
            if n.contains(['\\', '"']) || !ent.path().is_file() {
                continue;
            }
            if !record(sync_file(prefix, &ent.path(), &mirror.join(n)), &mut failed) {
                continue;
            }
            mirrored.push(n.to_ascii_lowercase());
            // the names a Mac face holds are taken over only when the Mac's values go
            if view != View::WindowsOnly {
                continue;
            }
            if let Some((_, full)) = DATA_FACES.iter().find(|(f, _)| f.eq_ignore_ascii_case(n)) {
                set.push((format!("{full} (TrueType)"), format!("\"{MIRROR_REG}{n}\"")));
            }
        }
    }
    if ours == 0 {
        // without the set, the Mac's values stay: DirectWrite would be left with Wine's few fonts
        return Ok(json!({"skipped": "no font of the set could be installed", "failed": failed}));
    }
    // Generated symbol font for window caption glyphs: installed like a SET file, without
    // counting towards `ours` (above).
    let sym = crate::symbolfont::bytes();
    if record(
        sync_bytes(prefix, &sym, &fonts.join(crate::symbolfont::FILE)),
        &mut failed,
    ) {
        set.push((
            format!("{} (TrueType)", crate::symbolfont::FAMILY),
            format!("\"{}\"", crate::symbolfont::FILE),
        ));
    }
    let is_mirrored = |f: &str| mirrored.contains(&f.to_ascii_lowercase());
    let now = filetime_now();
    let mut values = 0;
    let (mut host_links, mut host_made) = (0, 0);
    let sys = prefix.join("system.reg");
    if let Some(text) = crate::services::read_reg(&sys)? {
        // the Mac's registered files get a Windows path (links), unless they leave the view
        // windows-only: no host link stays (their values go below)
        if view == View::WindowsOnly
            && let Ok(d) = crate::guestfs::open_dir(prefix, &fonts)
            && let Err(e) = crate::guestfs::remove_tree_at(
                &d,
                std::ffi::OsStr::new("host"),
                &prefix.join(HOST_DIR),
            )
        {
            failed.push(e.to_string());
        }
        let linked = if view == View::Additive {
            let (l, n, m) = make_host_links(prefix, &host_values(&text), host_list, &mut failed);
            (host_links, host_made) = (n, m);
            l
        } else {
            std::collections::HashSet::new()
        };
        let is_hosted = |d: &str| linked.contains(d);
        let edit = FontsEdit {
            set: &set,
            mirrored: &is_mirrored,
            remove_host: view == View::WindowsOnly,
            hosted: &is_hosted,
        };
        let (text, n) = edit_system(text, &edit, now);
        if n > 0 {
            write_reg(&sys, &text)?;
            values = n;
        }
    }
    let mut replacements = 0;
    let user = prefix.join("user.reg");
    if let Some(text) = crate::services::read_reg(&user)? {
        let (text, n) = edit_user(text, now);
        if n > 0 {
            write_reg(&user, &text)?;
            replacements = n;
        }
    }
    Ok(
        json!({"view": view.name(), "copied": copied, "set": ours, "mirrored": mirrored.len(),
              "host_links": host_links, "host_links_made": host_made,
              "values_changed": values, "replacements_added": replacements, "failed": failed}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "\\\\??\\\\unix\\\\Users\\\\o\\\\e\\\\wine";

    fn reg() -> String {
        format!(
            "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1791879856\n#time=1dd5aec3c4ba5f2\n\"@Apple Vert (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\V.ttc\"\n\"Arial (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\Supplemental\\\\Arial.ttf\"\n\"Courier\"=\"coure.fon\"\n\"Tahoma (TrueType)\"=\"{ROOT}\\\\share\\\\wine\\\\fonts\\\\tahoma.ttf\"\n\"Gone (TrueType)\"=\"{ROOT}\\\\share\\\\wine\\\\fonts\\\\gone.ttf\"\n\n[Software\\\\Other] 1\n\"Arial (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\Supplemental\\\\Arial.ttf\"\n"
        )
    }

    fn set() -> Vec<(String, String)> {
        vec![
            (
                "Liberation Sans (TrueType)".into(),
                "\"LiberationSans-Regular.ttf\"".into(),
            ),
            ("Selawik (TrueType)".into(), "\"selawk.ttf\"".into()),
        ]
    }

    #[test]
    fn dwrite_view_is_windows_side_only() {
        let set = set();
        let mirrored = |f: &str| f == "tahoma.ttf";
        let e = FontsEdit {
            set: &set,
            mirrored: &mirrored,
            remove_host: true,
            hosted: &|_| false,
        };
        let (out, n) = edit_system(reg(), &e, 0x1dd5aec3c4ba000);
        // Arial out, Tahoma to the mirror, two set values in: 4 changes
        assert_eq!(n, 4, "{out}");
        assert!(out.contains("Fonts] 1791879856\n#time=1dd5aec3c4ba5f3\n\"Liberation Sans (TrueType)\"=\"LiberationSans-Regular.ttf\"\n\"Selawik (TrueType)\"=\"selawk.ttf\"\n\"@Apple Vert"), "{out}");
        assert!(
            out.contains(
                "\"Tahoma (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\wine\\\\tahoma.ttf\"\n"
            )
        );
        // the vertical face, the bitmap font and a data font with no mirror stay
        assert!(out.contains("@Apple Vert (TrueType)"));
        assert!(out.contains("\"Courier\"=\"coure.fon\""));
        assert!(out.contains("fonts\\\\gone.ttf"));
        // other keys untouched
        assert!(out.contains("[Software\\\\Other] 1\n\"Arial (TrueType)\"=\"\\\\??\\\\unix"));
        assert_eq!(out.matches("Supplemental\\\\Arial.ttf").count(), 1);
        // idempotent
        let (again, n) = edit_system(out.clone(), &e, u64::MAX);
        assert_eq!((n, again), (0, out));
    }

    #[test]
    fn additive_keeps_every_mac_value() {
        let set = set();
        let mirrored = |f: &str| f == "tahoma.ttf";
        let e = FontsEdit {
            set: &set,
            mirrored: &mirrored,
            remove_host: false,
            hosted: &|_| false,
        };
        let (out, n) = edit_system(reg(), &e, 0x1dd5aec3c4ba000);
        // two set values in, Wine's Tahoma to the mirror; Arial stays: 3 changes
        assert_eq!(n, 3, "{out}");
        assert_eq!(out.matches("Supplemental\\\\Arial.ttf").count(), 2, "{out}");
        assert!(out.contains("\"@Apple Vert (TrueType)\"=\"\\\\??\\\\unix"));
        assert!(out.contains("\"Liberation Sans (TrueType)\"=\"LiberationSans-Regular.ttf\"\n"));
        assert!(
            out.contains(
                "\"Tahoma (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\wine\\\\tahoma.ttf\"\n"
            )
        );
        let (again, n) = edit_system(out.clone(), &e, u64::MAX);
        assert_eq!((n, again), (0, out));
    }

    #[test]
    fn view_switch_is_explicit() {
        assert_eq!(View::parse(None), View::Additive);
        assert_eq!(View::parse(Some("")), View::Additive);
        assert_eq!(View::parse(Some("1")), View::Additive);
        assert_eq!(View::parse(Some("windows")), View::Additive);
        assert_eq!(View::parse(Some(" Windows-Only ")), View::WindowsOnly);
    }

    #[test]
    fn a_stale_set_value_is_corrected() {
        let set = set();
        let e = FontsEdit {
            set: &set,
            mirrored: &|_| false,
            remove_host: true,
            hosted: &|_| false,
        };
        let text = "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Fonts] 1\n\"selawik (TrueType)\"=\"old.ttf\"\n";
        let (out, n) = edit_system(text.into(), &e, 5);
        assert_eq!(n, 2, "{out}");
        assert!(
            out.starts_with(
                "[Software\\\\Microsoft\\\\Windows\\\\CurrentVersion\\\\Fonts] 1\n#time=5\n"
            ),
            "{out}"
        );
        assert!(out.contains("\"selawik (TrueType)\"=\"selawk.ttf\"\n"));
        assert!(!out.contains("old.ttf"));
    }

    #[test]
    fn replacements_added_once_user_values_kept() {
        let (out, n) = edit_user("WINE REGISTRY Version 2\n\n[Software\\\\Wine\\\\Fonts] 1\n\"LogPixels\"=dword:00000060\n".into(), 0x1dd5aec3c4ba5f2);
        assert_eq!(n, REPLACEMENTS.len());
        assert!(
            out.contains("[Software\\\\Wine\\\\Fonts\\\\Replacements] "),
            "{out}"
        );
        assert!(out.contains("\"Segoe UI\"=\"Selawik\"\n"));
        let (again, n) = edit_user(out.clone(), u64::MAX);
        assert_eq!((n, again), (0, out));
        // a user's own choice stays, the rest is added
        let mine = "[Software\\\\Wine\\\\Fonts\\\\Replacements] 1\n#time=1\n\"Arial\"=\"Mine\"\n";
        let (out, n) = edit_user(mine.into(), 9);
        assert_eq!(n, REPLACEMENTS.len() - 1);
        assert!(
            out.contains("\"Arial\"=\"Mine\"") && !out.contains("\"Arial\"=\"Liberation Sans\"")
        );
        assert!(out.contains("#time=9\n"));
    }

    fn tmp(tag: &str) -> PathBuf {
        let r = std::env::temp_dir().join(format!("vmm-winfonts-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&r).unwrap();
        std::fs::canonicalize(&r).unwrap()
    }

    #[test]
    fn apply_copies_and_registers() {
        let base = tmp("apply");
        let (prefix, store, wine) = (base.join("p"), base.join("s"), base.join("w"));
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(wine.join("share/wine/fonts")).unwrap();
        std::fs::write(store.join(SENTINEL), b"liberation").unwrap();
        std::fs::write(wine.join("share/wine/fonts/tahoma.ttf"), b"tahoma").unwrap();
        std::fs::write(wine.join("share/wine/fonts/vgasys.fon"), b"fon").unwrap();
        std::fs::write(prefix.join("system.reg"), reg()).unwrap();
        std::fs::write(prefix.join("user.reg"), "WINE REGISTRY Version 2\n").unwrap();
        let r = apply(&prefix, Some(&store), Some(&wine), View::Additive, None).unwrap();
        assert_eq!(r["copied"], 3, "{r}");
        assert_eq!(r["set"], 1);
        assert_eq!(
            std::fs::read(prefix.join("drive_c/windows/Fonts/LiberationSans-Regular.ttf")).unwrap(),
            b"liberation"
        );
        assert_eq!(
            std::fs::read(prefix.join("drive_c/windows/Fonts/wine/tahoma.ttf")).unwrap(),
            b"tahoma"
        );
        assert!(
            !prefix
                .join("drive_c/windows/Fonts/wine/vgasys.fon")
                .exists()
        );
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(
            sys.contains(
                "\"Tahoma (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\wine\\\\tahoma.ttf\"\n"
            ),
            "{sys}"
        );
        // additive: the Mac's Arial stays
        assert!(
            sys.contains("Supplemental\\\\Arial.ttf\"\n\"Courier"),
            "{sys}"
        );
        let r = apply(&prefix, Some(&store), Some(&wine), View::Additive, None).unwrap();
        assert_eq!(r["values_changed"].as_u64(), Some(0), "{r}");
        // the explicit switch removes it
        let r = apply(&prefix, Some(&store), Some(&wine), View::WindowsOnly, None).unwrap();
        assert_eq!(
            (r["view"].as_str(), r["values_changed"].as_u64()),
            (Some("windows-only"), Some(1)),
            "{r}"
        );
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(!sys.contains("Supplemental\\\\Arial.ttf\"\n\"Courier"));
        // second run: nothing to do
        let r = apply(&prefix, Some(&store), Some(&wine), View::WindowsOnly, None).unwrap();
        assert_eq!(
            (
                r["copied"].as_u64(),
                r["values_changed"].as_u64(),
                r["replacements_added"].as_u64()
            ),
            (Some(0), Some(0), Some(0)),
            "{r}"
        );
        // a planted link is replaced, never written through
        let outside = base.join("outside.ttf");
        std::fs::write(&outside, b"keep").unwrap();
        let f = prefix.join("drive_c/windows/Fonts/LiberationSans-Regular.ttf");
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(&outside, &f).unwrap();
        apply(&prefix, Some(&store), Some(&wine), View::WindowsOnly, None).unwrap();
        assert_eq!(std::fs::read(&outside).unwrap(), b"keep");
        assert!(
            !std::fs::symlink_metadata(&f)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // a linked Fonts directory is refused
        std::fs::remove_dir_all(prefix.join("drive_c/windows/Fonts")).unwrap();
        std::os::unix::fs::symlink(&base, prefix.join("drive_c/windows/Fonts")).unwrap();
        let before = std::fs::read(prefix.join("system.reg")).unwrap();
        assert!(
            apply(&prefix, Some(&store), Some(&wine), View::WindowsOnly, None).unwrap()["skipped"]
                .is_string()
        );
        assert_eq!(std::fs::read(prefix.join("system.reg")).unwrap(), before);
        std::fs::remove_file(prefix.join("drive_c/windows/Fonts")).unwrap();
        // a directory where a font belongs: that font is left out, the step goes on
        std::fs::create_dir_all(prefix.join("drive_c/windows/Fonts/LiberationSans-Regular.ttf/x"))
            .unwrap();
        let r = apply(&prefix, Some(&store), Some(&wine), View::WindowsOnly, None).unwrap();
        assert_eq!(r["failed"].as_array().map(Vec::len), Some(1), "{r}");
        assert!(r["skipped"].is_string(), "{r}");
        // no store: nothing happens
        assert!(apply(&prefix, None, None, View::Additive, None).unwrap()["skipped"].is_string());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A file of the Mac's own font directory (every macOS has some).
    fn system_font() -> PathBuf {
        std::fs::read_dir("/System/Library/Fonts")
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_file() && p.to_str().is_some_and(|s| s.is_ascii() && !s.contains(' ')))
            .expect("a font in /System/Library/Fonts")
    }

    #[test]
    fn a_mac_tahoma_is_never_taken_over_under_additive() {
        let set = set();
        let text = "[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1\n\"Tahoma (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\Supplemental\\\\Tahoma.ttf\"\n";
        // Wine's tahoma.ttf is mirrored: the Mac's value still stays the Mac's file
        let e = FontsEdit {
            set: &set,
            mirrored: &|f| f == "tahoma.ttf",
            remove_host: false,
            hosted: &|_| false,
        };
        let (out, _) = edit_system(text.into(), &e, 5);
        assert!(out.contains("\"Tahoma (TrueType)\"=\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\Supplemental\\\\Tahoma.ttf\"\n"), "{out}");
        assert!(!out.contains("Fonts\\\\wine\\\\tahoma"), "{out}");
        // with its link in place it points at the link (the same Mac file), never the mirror
        let e = FontsEdit {
            set: &set,
            mirrored: &|f| f == "tahoma.ttf",
            remove_host: false,
            hosted: &|d| d.ends_with("Tahoma.ttf\""),
        };
        let (out, _) = edit_system(text.into(), &e, 5);
        assert!(out.contains("\"Tahoma (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\host\\\\System\\\\Library\\\\Fonts\\\\Supplemental\\\\Tahoma.ttf\"\n"), "{out}");
        let (again, n) = edit_system(out.clone(), &e, u64::MAX);
        assert_eq!((n, again), (0, out));
    }

    #[test]
    fn reg_strings_decode_as_wineserver_writes_them() {
        assert_eq!(
            decode_reg("System\\\\Library\\\\Fonts\\\\\\x30d2\\x30e9 W0.ttc").as_deref(),
            Some("System\\Library\\Fonts\\\u{30d2}\u{30e9} W0.ttc")
        );
        // 4 digits when a hex digit follows; a surrogate pair
        assert_eq!(decode_reg("\\x00e9a").as_deref(), Some("\u{e9}a"));
        assert_eq!(decode_reg("\\xd83d\\xde00").as_deref(), Some("\u{1f600}"));
        assert_eq!(decode_reg("q\\\"x").as_deref(), Some("q\"x"));
        for bad in ["\\n", "\\x", "\\xd83d", "\\"] {
            assert_eq!(decode_reg(bad), None, "{bad}");
        }
        assert_eq!(
            host_path("\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\A.ttc\""),
            Some(PathBuf::from("/System/Library/Fonts/A.ttc"))
        );
        assert_eq!(host_path("\"C:\\\\x.ttf\""), None);
    }

    #[test]
    fn guest_registry_paths_outside_the_roots_reach_no_syscall() {
        // .reg data as the guest could write it: a `..` walk out of the roots, an absolute
        // spelling inside a value, a trailing separator, a Desktop file
        let bad = [
            "\"\\\\??\\\\unix\\\\..\\\\..\\\\..\\\\Users\\\\anna\\\\Desktop\\\\x.ttf\"",
            "\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\..\\\\..\\\\..\\\\Users\\\\anna\\\\Desktop\\\\x.ttf\"",
            "\"\\\\??\\\\unix\\\\Users\\\\anna\\\\Desktop\\\\x.ttf\"",
            "\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\\"",
            "\"\\\\??\\\\unix\\\\System\\\\Library\\\\Fonts\\\\.\\\\A.ttc\"",
            "\"C:\\\\windows\\\\Fonts\\\\host\\\\..\\\\Users\\\\anna\\\\Desktop\\\\x.ttf\"",
            "\"C:\\\\windows\\\\Fonts\\\\host\\\\System\\\\Library\\\\Fonts\\\\..\\\\..\\\\..\\\\Users\\\\x.ttf\"",
        ];
        let prefix = Path::new("/nonexistent-vmmate-test-prefix");
        PATH_SYSCALLS.with(|c| c.set(0));
        for d in bad {
            let p = host_path(d);
            assert!(p.is_some(), "{d} decodes");
            let p = p.unwrap();
            assert_eq!(host_target_lexical(&p), None, "{}", p.display());
            assert!(!host_link_in_place(prefix, &p), "{}", p.display());
        }
        let values: Vec<String> = bad.iter().map(|d| d.to_string()).collect();
        let mut failed = Vec::new();
        let list = b"/Users/anna/Desktop/x.ttf\0/System/Library/Fonts/../../../Users/x.ttf\0/System/Library/Fonts/\0";
        let (linked, ok, made) = make_host_links(prefix, &values, Some(list), &mut failed);
        assert!(linked.is_empty() && ok == 0 && made == 0 && failed.is_empty());
        assert_eq!(
            PATH_SYSCALLS.with(|c| c.get()),
            0,
            "a guest path reached a syscall"
        );
        // the gate passes a canonical path under a root (and that one does reach the syscall)
        let good = Path::new("/System/Library/Fonts/A.ttc");
        assert_eq!(
            host_target_lexical(good),
            Some("/System/Library/Fonts/A.ttc")
        );
        assert!(!host_link_in_place(prefix, good));
        assert_eq!(PATH_SYSCALLS.with(|c| c.get()), 1);
    }

    #[test]
    fn host_links_only_to_read_only_system_fonts_at_their_mirrored_name() {
        let f = system_font();
        let rel = Path::new(HOST_DIR).join(f.strip_prefix("/").unwrap());
        assert!(host_target_ok(&f), "{}", f.display());
        assert!(host_link_ok(&rel, &f));
        // another name, a relative or dotted spelling, a directory, a user file, outside the roots
        assert!(!host_link_ok(&Path::new(HOST_DIR).join("x.ttc"), &f));
        assert!(!host_link_ok(Path::new("drive_c/x.ttc"), &f));
        // a planted link named after a file outside the roots, leading to a good target
        assert!(!host_link_ok(
            &Path::new(HOST_DIR).join("Users/anna/Desktop/x.ttf"),
            &f
        ));
        let dotted = PathBuf::from(format!(
            "/System/Library/Fonts/../Fonts/{}",
            f.file_name().unwrap().to_str().unwrap()
        ));
        assert!(!host_target_ok(&dotted));
        assert!(!host_target_ok(Path::new("/System/Library/Fonts")));
        assert!(!host_target_ok(Path::new("/System/Library/Fonts/")));
        assert!(!host_target_ok(Path::new("/etc/passwd")));
        assert!(!host_target_ok(Path::new(
            "/System/Library/CoreServices/SystemVersion.plist"
        )));
        let base = tmp("hostok");
        let mine = base.join("mine.ttf");
        std::fs::write(&mine, b"x").unwrap();
        assert!(!host_target_ok(&mine));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn apply_links_the_mac_fonts_and_hygiene_keeps_only_those_links() {
        let f = system_font();
        let rest = f
            .strip_prefix("/")
            .unwrap()
            .to_str()
            .unwrap()
            .replace('/', "\\\\");
        let base = tmp("hostlink");
        let (prefix, store) = (base.join("p"), base.join("s"));
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(SENTINEL), b"liberation").unwrap();
        let reg = format!(
            "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1\n#time=1\n\"Mac (TrueType)\"=\"\\\\??\\\\unix\\\\{rest}\"\n\"@Mac (TrueType)\"=\"\\\\??\\\\unix\\\\{rest}\"\n\"Mine (TrueType)\"=\"\\\\??\\\\unix\\\\Users\\\\o\\\\m.ttf\"\n"
        );
        std::fs::write(prefix.join("system.reg"), &reg).unwrap();
        std::fs::write(prefix.join("user.reg"), "WINE REGISTRY Version 2\n").unwrap();
        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert_eq!(
            (r["host_links"].as_u64(), r["host_links_made"].as_u64()),
            (Some(1), Some(1)),
            "{r}"
        );
        let link = prefix.join(HOST_DIR).join(f.strip_prefix("/").unwrap());
        assert_eq!(std::fs::read_link(&link).unwrap(), f);
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(
            sys.contains(&format!(
                "\"Mac (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\host\\\\{rest}\"\n"
            )),
            "{sys}"
        );
        // vertical names and files outside the system font roots keep their unix path
        assert!(
            sys.contains(&format!("\"@Mac (TrueType)\"=\"\\\\??\\\\unix\\\\{rest}\"")),
            "{sys}"
        );
        assert!(
            sys.contains("\"Mine (TrueType)\"=\"\\\\??\\\\unix\\\\Users"),
            "{sys}"
        );
        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert_eq!(
            (r["host_links_made"].as_u64(), r["values_changed"].as_u64()),
            (Some(0), Some(0)),
            "{r}"
        );
        // hygiene: our link stays, a look-alike to a user file and a misnamed one go
        let fake = prefix.join(HOST_DIR).join("Users/o/m.ttf");
        std::fs::create_dir_all(fake.parent().unwrap()).unwrap();
        let mine = base.join("m.ttf");
        std::fs::write(&mine, b"x").unwrap();
        std::os::unix::fs::symlink(&mine, &fake).unwrap();
        let misnamed = prefix.join(HOST_DIR).join("other.ttc");
        std::os::unix::fs::symlink(&f, &misnamed).unwrap();
        let h = crate::env::sanitize(&prefix, None).unwrap();
        assert_eq!(h.removed.len(), 2, "{:?}", h.removed);
        assert!(std::fs::symlink_metadata(&link).is_ok());
        assert!(
            std::fs::symlink_metadata(&fake).is_err()
                && std::fs::symlink_metadata(&misnamed).is_err()
        );
        // windows-only makes no links and removes the Mac values
        let r = apply(&prefix, Some(&store), None, View::WindowsOnly, None).unwrap();
        assert_eq!(r["host_links"].as_u64(), Some(0), "{r}");
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(!sys.contains("\"Mac (TrueType)\""), "{sys}");
        assert!(std::fs::symlink_metadata(prefix.join(HOST_DIR)).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn base_view_records_round_trip_and_windows_only_sticks() {
        let root = tmp("views");
        assert_eq!(base_view(&root, "b"), None);
        record_base_view(&root, "b", &json!({"skipped": "x"})).unwrap();
        assert_eq!(base_view(&root, "b"), None);
        record_base_view(&root, "b", &json!({"view": "windows-only"})).unwrap();
        assert_eq!(base_view(&root, "b"), Some(View::WindowsOnly));
        assert_eq!(View::for_base(Some(&root), "b"), View::WindowsOnly);
        // a later skipped step leaves no stale record behind
        record_base_view(&root, "b", &json!({"skipped": "x"})).unwrap();
        assert_eq!(base_view(&root, "b"), None);
        record_base_view(&root, "b", &json!({"view": "windows-only"})).unwrap();
        record_base_view(&root, "c", &json!({"view": "additive"})).unwrap();
        assert_eq!(base_view(&root, "c"), Some(View::Additive));
        // names that are not plain base names have no record
        record_base_view(&root, "../x", &json!({"view": "additive"})).unwrap();
        assert_eq!(base_view(&root, "../x"), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_host_list_gets_links_before_win32u_registers_it() {
        let f = system_font();
        let base = tmp("hostlist");
        let (prefix, store) = (base.join("p"), base.join("s"));
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(SENTINEL), b"liberation").unwrap();
        std::fs::write(prefix.join("system.reg"), "WINE REGISTRY Version 2\n").unwrap();
        let mut list = f.to_str().unwrap().as_bytes().to_vec();
        list.extend_from_slice(b"\0/Users/o/Library/Fonts/m.ttf\0\0");
        let r = apply(&prefix, Some(&store), None, View::Additive, Some(&list)).unwrap();
        assert_eq!(
            (r["host_links"].as_u64(), r["host_links_made"].as_u64()),
            (Some(1), Some(1)),
            "{r}"
        );
        let link = prefix.join(HOST_DIR).join(f.strip_prefix("/").unwrap());
        assert_eq!(std::fs::read_link(&link).unwrap(), f);
        assert!(std::fs::symlink_metadata(prefix.join(HOST_DIR).join("Users")).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_launch_links_fonts_added_later_and_drops_values_whose_link_is_gone() {
        let f = system_font();
        let rest = f
            .strip_prefix("/")
            .unwrap()
            .to_str()
            .unwrap()
            .replace('/', "\\\\");
        let base = tmp("launchlinks");
        let prefix = base.join("p");
        std::fs::create_dir_all(&prefix).unwrap();
        // a value win32u wrote at its unix path (no link at the time), one at a link that is gone,
        // a user font that keeps its unix path, a vertical name
        let reg = format!(
            "WINE REGISTRY Version 2\n\n[Software\\\\Microsoft\\\\Windows NT\\\\CurrentVersion\\\\Fonts] 1\n#time=1\n\"Mac (TrueType)\"=\"\\\\??\\\\unix\\\\{rest}\"\n\"@Mac (TrueType)\"=\"\\\\??\\\\unix\\\\{rest}\"\n\"Gone (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\host\\\\System\\\\Library\\\\Fonts\\\\vmmate-gone.ttf\"\n\"Mine (TrueType)\"=\"\\\\??\\\\unix\\\\Users\\\\o\\\\m.ttf\"\n"
        );
        std::fs::write(prefix.join("system.reg"), &reg).unwrap();
        let mut list = f.to_str().unwrap().as_bytes().to_vec();
        list.extend_from_slice(b"\0/Users/o/Library/Fonts/m.ttf\0");
        let (r, stamp) = launch_links(&prefix, Some(&list), None).unwrap();
        assert_eq!(
            (
                r["checked"].as_u64(),
                r["made"].as_u64(),
                r["values_changed"].as_u64()
            ),
            (Some(1), Some(1), Some(2)),
            "{r}"
        );
        let link = prefix.join(HOST_DIR).join(f.strip_prefix("/").unwrap());
        assert_eq!(std::fs::read_link(&link).unwrap(), f);
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(
            sys.contains(&format!(
                "\"Mac (TrueType)\"=\"C:\\\\windows\\\\Fonts\\\\host\\\\{rest}\"\n"
            )),
            "{sys}"
        );
        assert!(!sys.contains("Gone (TrueType)"), "{sys}");
        assert!(
            sys.contains("\"@Mac (TrueType)\"=\"\\\\??\\\\unix"),
            "{sys}"
        );
        assert!(
            sys.contains("\"Mine (TrueType)\"=\"\\\\??\\\\unix"),
            "{sys}"
        );
        assert!(std::fs::symlink_metadata(prefix.join(HOST_DIR).join("Users")).is_err());
        // the next launch: one readlink per file, no registry read
        let (r, again) = launch_links(&prefix, Some(&list), stamp).unwrap();
        assert_eq!(
            (r["made"].as_u64(), r["registry_read"].as_bool()),
            (Some(0), Some(false)),
            "{r}"
        );
        assert_eq!(again, stamp);
        // the link went (hygiene, the file removed): the value leaves at the next registry pass
        std::fs::remove_file(&link).unwrap();
        let (r, _) = launch_links(&prefix, None, None).unwrap();
        assert_eq!(r["values_changed"].as_u64(), Some(1), "{r}");
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(!sys.contains("\"Mac (TrueType)\""), "{sys}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn symbol_font_is_installed_registered_and_rewritten_when_changed() {
        let base = tmp("symfont");
        let (prefix, store) = (base.join("p"), base.join("s"));
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(SENTINEL), b"liberation").unwrap();
        std::fs::write(prefix.join("system.reg"), reg()).unwrap();
        std::fs::write(prefix.join("user.reg"), "WINE REGISTRY Version 2\n").unwrap();

        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert_eq!(r["set"], 1, "{r}");
        assert_eq!(r["copied"], 2, "{r}");
        let sym_path = prefix
            .join("drive_c/windows/Fonts")
            .join(crate::symbolfont::FILE);
        assert_eq!(
            std::fs::read(&sym_path).unwrap(),
            crate::symbolfont::bytes()
        );
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(
            sys.contains("\"VMMate Symbols (TrueType)\"=\"vmmate-symbols.ttf\"\n"),
            "{sys}"
        );
        let usr = std::fs::read_to_string(prefix.join("user.reg")).unwrap();
        assert!(
            usr.contains("\"Segoe Fluent Icons\"=\"VMMate Symbols\"\n"),
            "{usr}"
        );

        // Second run is a no-op.
        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert_eq!(r["copied"].as_u64(), Some(0), "{r}");

        // A guest modifying the font file causes apply() to rewrite it.
        std::fs::write(&sym_path, b"tampered").unwrap();
        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert_eq!(r["copied"].as_u64(), Some(1), "{r}");
        assert_eq!(
            std::fs::read(&sym_path).unwrap(),
            crate::symbolfont::bytes()
        );

        // WindowsOnly view keeps the symbol font value, like SET files.
        apply(&prefix, Some(&store), None, View::WindowsOnly, None).unwrap();
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(
            sys.contains("\"VMMate Symbols (TrueType)\"=\"vmmate-symbols.ttf\"\n"),
            "{sys}"
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn symbol_font_directory_leaves_it_unregistered_and_reported() {
        let base = tmp("symdir");
        let (prefix, store) = (base.join("p"), base.join("s"));
        std::fs::create_dir_all(&prefix).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(SENTINEL), b"liberation").unwrap();
        std::fs::write(prefix.join("system.reg"), reg()).unwrap();
        std::fs::write(prefix.join("user.reg"), "WINE REGISTRY Version 2\n").unwrap();
        std::fs::create_dir_all(
            prefix
                .join("drive_c/windows/Fonts")
                .join(crate::symbolfont::FILE)
                .join("x"),
        )
        .unwrap();

        let r = apply(&prefix, Some(&store), None, View::Additive, None).unwrap();
        assert!(r["skipped"].is_null(), "{r}");
        assert_eq!(r["set"], 1, "{r}");
        assert_eq!(r["failed"].as_array().map(Vec::len), Some(1), "{r}");
        let sys = std::fs::read_to_string(prefix.join("system.reg")).unwrap();
        assert!(!sys.contains("\"VMMate Symbols (TrueType)\""), "{sys}");
        assert!(sys.contains("\"Liberation Sans (TrueType)\""), "{sys}");
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn user_replacement_for_segoe_fluent_icons_is_kept() {
        let mine = "[Software\\\\Wine\\\\Fonts\\\\Replacements] 1\n#time=1\n\"Segoe Fluent Icons\"=\"My Icons\"\n";
        let (out, n) = edit_user(mine.into(), 9);
        assert_eq!(n, REPLACEMENTS.len() - 1);
        assert!(
            out.contains("\"Segoe Fluent Icons\"=\"My Icons\"\n"),
            "{out}"
        );
        assert!(!out.contains("=\"VMMate Symbols\""), "{out}");
    }
}
