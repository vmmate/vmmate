//! Automatic base refresh after an engine update (VMMATE_BASE_AUTOREFRESH).
//!
//! `base_create` copies the engine's PE modules into the base (`drive_c/windows/{system32,
//! syswow64}`) and Wine renews those copies only in a prefix update, which runs only when the
//! engine's `wine.inf` changed. Nothing but the MCP tool called `base_refresh`, so after an app
//! update shipped a newer engine every existing base, and every environment cloned from it, kept
//! the old copies (our own bases ran a 5 Nov syswow64 ntdll on a 27 Nov engine, and
//! ntdll:virtual i386 failed on it).
//!
//! Each prefix carries [`STAMP`]: the [`engine_pe_id`] its copies were last brought to. It is a
//! file in the prefix, so an environment cloned from a base inherits it, and only a prefix whose
//! stamp differs from the running engine's id is refreshed:
//! - a **base** by `vmmate setup bases`, which `setup windows` (every start of the status-bar
//!   app) starts in the background when a base is stale: a copy of the base is refreshed the
//!   way `base_refresh` does it (one sandboxed boot, offline, Mono/Gecko/winemenubuilder off,
//!   then [`crate::pecopies::refresh`]), checked by [`refresh_swap`] (its PE copies match the
//!   engine, the user's files outside `drive_c/windows` and the user Temp folders are
//!   unchanged except for Wine's own program files that the update renewed; the refresh may
//!   drop Temp contents), stamped, and only then
//!   swapped with the base in one `renamex_np(RENAME_SWAP)`. A failure leaves the base as it
//!   was; never while an app of one of its environments runs;
//! - Wine's prefix update renews (or removes, when a trimmed engine no longer ships a module) its
//!   own program files in `Program Files` and `Program Files (x86)` where `wine.inf`'s
//!   `[FakeDlls*]` sections place them. Because the previous engine is gone on a user's Mac and
//!   older copies need not match it, a changed file there is accepted only when the old file
//!   carries Wine's builtin marker, `wine.inf` names that place for the module, and either the
//!   new file (one link, no symlink) is byte-identical to this engine's module of the matching
//!   architecture or this engine no longer ships that module and nothing is at the place any
//!   more. A native file in the same place (Microsoft's Media Player, a newer ADO) has no marker,
//!   so Wine leaves it and any change to it is refused;
//! - an **environment** lazily, at its next cold start on the new engine ([`refresh_env`]): no
//!   guest code runs there, only the per-file atomic copy replacement of `pecopies`, so it is
//!   refreshed in place (its inode, live state and grants stay) and stamped last; an interrupted
//!   one is finished by the next start.
//!
//! A prefix that fails [`MAX_TRIES`] times for one engine is left alone until the engine changes
//! again ([`gave_up`]), so a base that cannot pass the check never costs a boot at every start.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::error::{Error, Result};

/// The kill switch: `0` off, `1` on for every engine; unset: on for the engine bundled in
/// vmmate.app (the product), off for development engines (ref1 and lane engines, whose bases
/// the train and the queue runner manage by hand).
pub const SWITCH: &str = "VMMATE_BASE_AUTOREFRESH";

/// In a prefix: the [`engine_pe_id`] its PE copies were last brought to.
pub const STAMP: &str = ".vmmate-engine-pe";

/// Progress of the background refresh (`<home>/state/base-autorefresh.json`), read by the
/// status-bar app.
pub const STATUS: &str = "state/base-autorefresh.json";

const LATCHES: &str = "state/base-autorefresh";
const LOCK: &str = "state/base-autorefresh.lock";

/// Failed attempts per prefix and engine before it is left alone.
pub const MAX_TRIES: u32 = 3;

/// Bytes of user files hashed (each side) when a base is checked; past it, size and mtime.
const HASH_BUDGET: u64 = 1 << 30;
/// Files larger than this are compared by size and mtime only.
const HASH_FILE_MAX: u64 = 16 << 20;
/// A base with more files than this outside `windows/` is not checked file by file (refused).
const MAX_USER_FILES: usize = 2_000_000;

/// Whether automatic refresh is on (`v`: the value of [`SWITCH`]; `bundled`: the engine is the
/// one inside vmmate.app).
pub fn enabled(v: Option<&OsStr>, bundled: bool) -> bool {
    match v.and_then(OsStr::to_str).map(str::trim) {
        Some("0" | "off" | "false" | "no") => false,
        Some("1" | "on" | "true" | "yes") => true,
        _ => bundled,
    }
}

/// What a prefix's PE copies depend on in an engine install (`engine_lib`: its `lib/wine`):
/// the BUILD number, `wine.inf` and every file of the builtin PE directories (name, size and
/// mtime; a stat of about 2000 files). The install path is not part of it (an engine moved or
/// re-installed unchanged needs no refresh), nor the unix side (the executor is not copied into
/// prefixes).
pub fn engine_pe_id(engine_lib: &Path, wine_inf: Option<&Path>, build: u64) -> String {
    use std::os::unix::fs::MetadataExt;
    let mut key = format!("pe1|build:{build}");
    if let Some(m) = wine_inf.and_then(|p| std::fs::metadata(p).ok()) {
        key.push_str(&format!(
            "|inf:{}:{}.{}",
            m.size(),
            m.mtime(),
            m.mtime_nsec()
        ));
    }
    for arch in ["x86_64-windows", "aarch64-windows", "i386-windows"] {
        let Ok(rd) = std::fs::read_dir(engine_lib.join(arch)) else {
            continue;
        };
        let mut files: Vec<(String, u64, i64, i64)> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let m = e.metadata().ok().filter(std::fs::Metadata::is_file)?;
                Some((
                    e.file_name().into_string().ok()?,
                    m.size(),
                    m.mtime(),
                    m.mtime_nsec(),
                ))
            })
            .collect();
        files.sort();
        key.push_str(&format!("|{arch}"));
        for (n, s, t, ns) in files {
            key.push_str(&format!("|{n}:{s}:{t}.{ns}"));
        }
    }
    crate::util::sha256_hex(key.as_bytes())
}

/// The prefix's stamp (None: never stamped, or not a stamp).
pub fn stamp(prefix: &Path) -> Option<String> {
    // the prefix is guest-writable: no link followed, capped (guestfs)
    let s = crate::guestfs::read_to_string_capped(prefix, &prefix.join(STAMP), 256).ok()?;
    let s = s.trim();
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

pub fn write_stamp(prefix: &Path, id: &str) -> Result<()> {
    crate::guestfs::write_atomic(prefix, &prefix.join(STAMP), id.as_bytes(), 0o644)
}

/// The user's files of a prefix: every regular file under `drive_c` outside `drive_c/windows`
/// (and `drive_c/vmmate/io`, per-environment state a refresh drops), by path relative to the
/// prefix. Each user's Temp folder (`drive_c/users/<user>/AppData/Local/Temp` and
/// `drive_c/users/<user>/Temp`, not Public's) is left out too: the refresh boot may clean it, so
/// a refresh may drop Temp contents. Links are neither followed nor compared (hygiene removes
/// those that leave).
#[derive(Debug, Default)]
pub struct UserFiles(BTreeMap<PathBuf, FileState>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileState {
    size: u64,
    mtime: (i64, i64),
    sha: Option<String>,
}

fn skipped(rel: &Path, is_dir: bool) -> bool {
    let s = rel.to_string_lossy().to_ascii_lowercase();
    let parts: Vec<&str> = s.split('/').collect();
    match parts.as_slice() {
        ["drive_c", "windows"] | ["drive_c", "vmmate", "io"] => true,
        ["drive_c", "users", user, "temp"]
        | ["drive_c", "users", user, "appdata", "local", "temp"] => is_dir && *user != "public",
        _ => false,
    }
}

impl UserFiles {
    /// Walk `prefix`; files up to [`HASH_FILE_MAX`] are hashed until `hash_budget` bytes are
    /// spent (in path order, so both sides of a comparison hash the same files).
    pub fn of(prefix: &Path, hash_budget: u64) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let mut out = BTreeMap::new();
        let mut budget = hash_budget;
        let mut stack = vec![PathBuf::from("drive_c")];
        let mut dirs = Vec::new();
        while let Some(rel) = stack.pop() {
            let rd = match std::fs::read_dir(prefix.join(&rel)) {
                Ok(rd) => rd,
                Err(e)
                    if e.kind() == std::io::ErrorKind::NotFound
                        && rel.as_path() == Path::new("drive_c") =>
                {
                    return Ok(Self(out));
                }
                Err(e) => return Err(Error::io_path("read", &prefix.join(&rel), e)),
            };
            let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let r = rel.join(e.file_name());
                let Ok(m) = std::fs::symlink_metadata(e.path()) else {
                    continue;
                };
                if skipped(&r, m.is_dir()) {
                    continue;
                }
                if m.is_dir() {
                    dirs.push(r);
                } else if m.is_file() {
                    let sha = if m.size() <= HASH_FILE_MAX && m.size() <= budget {
                        budget -= m.size();
                        crate::guestfs::read_capped(prefix, &e.path(), HASH_FILE_MAX)
                            .ok()
                            .map(|b| crate::util::sha256_hex(&b))
                    } else {
                        None
                    };
                    out.insert(
                        r,
                        FileState {
                            size: m.size(),
                            mtime: (m.mtime(), m.mtime_nsec()),
                            sha,
                        },
                    );
                    if out.len() > MAX_USER_FILES {
                        return Err(Error::InvalidArgument(format!(
                            "{} has more than {MAX_USER_FILES} files outside drive_c/windows: not refreshed automatically",
                            prefix.display()
                        )));
                    }
                }
            }
            // depth first in path order: reversed onto the stack
            stack.extend(dirs.drain(..).rev());
        }
        Ok(Self(out))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The files of `self` that `after` lost or changed (a file `after` added is no change:
    /// a boot may create profile folders).
    pub fn changed_in(&self, after: &UserFiles) -> Vec<String> {
        self.0
            .iter()
            .filter(|(p, s)| match after.0.get(*p) {
                None => true,
                Some(a) => {
                    a.size != s.size
                        || a.mtime != s.mtime
                        || matches!((&a.sha, &s.sha), (Some(x), Some(y)) if x != y)
                }
            })
            .map(|(p, _)| p.to_string_lossy().into_owned())
            .collect()
    }
}

unsafe extern "C" {
    fn renamex_np(
        from: *const libc::c_char,
        to: *const libc::c_char,
        flags: libc::c_uint,
    ) -> libc::c_int;
}
const RENAME_SWAP: libc::c_uint = 0x0000_0002;

/// Exchange `a` and `b` in one step (both must exist on one volume).
pub fn swap(a: &Path, b: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let ca = std::ffi::CString::new(a.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    let cb = std::ffi::CString::new(b.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // SAFETY: both pointers are valid NUL-terminated C strings that outlive the call;
    // renamex_np does not retain them.
    if unsafe { renamex_np(ca.as_ptr(), cb.as_ptr(), RENAME_SWAP) } != 0 {
        return Err(Error::io_path(
            "swap with",
            b,
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn unquote_inf_field(s: &str) -> &str {
    let s = s.trim();
    s.strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(s)
}

/// Places outside `drive_c/windows` where this engine's `wine.inf` installs its own modules:
/// ASCII-lowercased prefix-relative path (`/` separators) mapped to the engine's module path
/// (which may not exist in a trimmed engine).
fn wine_program_files(prefix_arch: &str, engine_lib: &Path) -> BTreeMap<String, PathBuf> {
    let mut out = BTreeMap::new();
    let Some(root) = engine_lib.parent().and_then(Path::parent) else {
        return out;
    };
    let Ok(bytes) = std::fs::read(root.join("share/wine/wine.inf")) else {
        return out;
    };
    let text = String::from_utf8_lossy(&bytes);
    let pairs = crate::pecopies::dir_pairs(prefix_arch, engine_lib);
    let is_win32 = prefix_arch == "win32";
    let mut section_pair: Option<(&'static str, &'static str)> = None;
    for raw in text.lines() {
        let line = raw.split_once(';').map_or(raw, |(l, _)| l).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(sec) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let sec = sec.trim();
            let target_dir = if sec.eq_ignore_ascii_case("FakeDlls") {
                Some("system32")
            } else if sec.eq_ignore_ascii_case("FakeDllsWin64") {
                (!is_win32).then_some("system32")
            } else if sec.eq_ignore_ascii_case("FakeDllsWin32") {
                Some(if is_win32 { "system32" } else { "syswow64" })
            } else if sec.eq_ignore_ascii_case("FakeDllsWow64") {
                (!is_win32).then_some("syswow64")
            } else {
                None
            };
            section_pair = target_dir.and_then(|d| pairs.iter().copied().find(|p| p.0 == d));
            continue;
        }
        let Some((dir, arch)) = section_pair else {
            continue;
        };
        let mut parts = line.split(',');
        let (Some(dirid), Some(subdir), Some(file)) = (
            parts.next().map(unquote_inf_field),
            parts.next().map(unquote_inf_field),
            parts.next().map(unquote_inf_field),
        ) else {
            continue;
        };
        let common = match dirid {
            "16422" => false,
            "16427" => true,
            _ => continue,
        };
        if file.is_empty() || file == "." || file == ".." || file.contains(['*', '?', '/', '\\']) {
            continue;
        }
        let source = parts.next().map(unquote_inf_field).unwrap_or("");
        let module = match source {
            "" => file,
            "-" | "*" => continue,
            s if s == "." || s == ".." || s.contains(['/', '\\']) => continue,
            s => s,
        };
        let mut sub_parts = Vec::new();
        if !subdir.is_empty() {
            for comp in subdir.split(['\\', '/']) {
                if comp.is_empty() || comp == "." || comp == ".." {
                    sub_parts.clear();
                    break;
                }
                sub_parts.push(comp);
            }
            if sub_parts.is_empty() {
                continue;
            }
        }
        let base = match (dir, common) {
            ("system32", false) => "drive_c/program files",
            ("system32", true) => "drive_c/program files/common files",
            ("syswow64", false) => "drive_c/program files (x86)",
            ("syswow64", true) => "drive_c/program files (x86)/common files",
            _ => continue,
        };
        let mut key = String::from(base);
        for comp in &sub_parts {
            key.push('/');
            key.push_str(comp);
        }
        key.push('/');
        key.push_str(file);
        key.make_ascii_lowercase();
        out.insert(key, engine_lib.join(arch).join(module));
    }
    out
}

/// True when `src/rel` was Wine's builtin copy and either `module` is a regular file in this
/// engine and `tmp/rel` is a single regular file byte-identical to it, or this engine has no
/// entry at `module` and `tmp/rel` is gone.
fn wines_own_change(src: &Path, tmp: &Path, rel: &str, module: &Path) -> bool {
    const CAP: u64 = 512 << 20;
    let Ok(old) = crate::guestfs::read_capped(src, &src.join(rel), CAP) else {
        return false;
    };
    if !crate::pecopies::is_wine_builtin(&old) {
        return false;
    }
    match std::fs::symlink_metadata(module) {
        Ok(m) if m.file_type().is_file() => {
            let Ok(new) = crate::guestfs::read_capped_one_link(tmp, &tmp.join(rel), CAP) else {
                return false;
            };
            std::fs::read(module).is_ok_and(|want| new == want)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            matches!(crate::guestfs::stat_at(tmp, &tmp.join(rel)), Ok(None))
        }
        _ => false,
    }
}

/// Refuse a refresh when Wine's prefix update dropped a Wine-builtin system file the engine
/// still ships (`pecopies::lost`). Shared by [`refresh_swap`] and `Runtime::refresh_tree`.
pub fn check_no_lost_system_files(
    before: &Path,
    after: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
) -> Result<()> {
    let missing = crate::pecopies::lost(before, after, prefix_arch, engine_lib)?;
    if let Some(first) = missing.first() {
        return Err(Error::HashMismatch(format!(
            "the refresh lost {} system files the engine ships (first: {first})",
            missing.len(),
        )));
    }
    Ok(())
}

/// Refresh base `src` through a copy: `build` makes `tmp` (which must not exist) from `src` and
/// refreshes it, returning its report and the PE copies it kept on purpose
/// ([`crate::pecopies::Outcome::kept`]). `tmp` is then checked: its PE copies match the engine
/// at `engine_lib` and every user file of `src` is unchanged, except Wine's own program files
/// outside `drive_c/windows` that a prefix update renewed or removed. A changed file there is
/// accepted only when the old copy carries Wine's builtin marker, `wine.inf` names that place
/// for the module (proving it was Wine's even when the previous engine is gone), and either the
/// new copy (a single link, no symlink) is byte-identical to this engine's module of the
/// matching architecture or this engine no longer ships that module and nothing is at the place
/// any more. A native file in the same place (Microsoft's Media Player, a newer ADO) has no
/// marker, so Wine leaves it and any change to it is refused, as is any removed copy whose
/// module the engine still ships. Only then is `tmp` stamped with `engine_id` and swapped with
/// `src` atomically. On success `tmp` holds the old base; on any error `src` is untouched. The
/// caller removes `tmp` either way.
pub fn refresh_swap(
    src: &Path,
    tmp: &Path,
    engine_lib: &Path,
    engine_id: &str,
    build: impl FnOnce(&Path) -> Result<(Value, Vec<String>)>,
) -> Result<Value> {
    let before = UserFiles::of(src, HASH_BUDGET)?;
    let (report, kept) = build(tmp)?;
    let arch = crate::runtime::prefix_arch(tmp);
    let stale = crate::pecopies::unrefreshed(tmp, &arch, engine_lib, &kept);
    if let Some(first) = stale.first() {
        return Err(Error::HashMismatch(format!(
            "the refreshed base still has {} PE copies that differ from the engine (first: {first})",
            stale.len(),
        )));
    }
    check_no_lost_system_files(src, tmp, &arch, engine_lib)?;
    let mut changed = before.changed_in(&UserFiles::of(tmp, HASH_BUDGET)?);
    let mut wine_files = 0usize;
    if !changed.is_empty() {
        let wine_places = wine_program_files(&arch, engine_lib);
        changed.retain(|rel| {
            let ok = wine_places
                .get(&rel.to_ascii_lowercase())
                .is_some_and(|module| wines_own_change(src, tmp, rel, module));
            if ok {
                wine_files += 1;
            }
            !ok
        });
    }
    if let Some(first) = changed.first() {
        return Err(Error::HashMismatch(format!(
            "the refresh changed or removed {} user files outside drive_c/windows (first: {first})",
            changed.len(),
        )));
    }
    write_stamp(tmp, engine_id)?;
    swap(tmp, src)?;
    Ok(json!({
        "report": report,
        "user_files": before.len(),
        "kept": kept.len(),
        "wine_files": wine_files,
    }))
}

/// True when `now` differs from `before` outside `drive_c/windows` (and the paths [`UserFiles`]
/// skips: `drive_c/vmmate/io` and per-user `Temp` folders) only in Wine's own program files
/// ([`wine_program_files`]) whose old copy, if there was one, carries Wine's builtin marker (a
/// half-written new file there is expected during an interrupted update, so `now`'s bytes are not
/// looked at). Any other changed, removed or added file outside `drive_c/windows` (including
/// `drive_c/vmmate/install` and `drive_c/vmmate/staged`), or any error, returns false so
/// recovery never overwrites user work.
pub fn update_only_touched_wine(
    before: &Path,
    now: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
) -> bool {
    const CAP: u64 = 512 << 20;
    let (Ok(old_files), Ok(new_files)) = (UserFiles::of(before, 0), UserFiles::of(now, 0)) else {
        return false;
    };
    let mut wine_places: Option<BTreeMap<String, PathBuf>> = None;
    let mut allowed = |rel: &Path, had_old: bool| -> bool {
        let lower = rel.to_string_lossy().to_ascii_lowercase();
        let places = wine_places.get_or_insert_with(|| wine_program_files(prefix_arch, engine_lib));
        if !places.contains_key(&lower) {
            return false;
        }
        if !had_old {
            return true;
        }
        crate::guestfs::read_capped(before, &before.join(rel), CAP)
            .is_ok_and(|b| crate::pecopies::is_wine_builtin(&b))
    };
    for (rel, old_state) in &old_files.0 {
        if new_files.0.get(rel) != Some(old_state) && !allowed(rel, true) {
            return false;
        }
    }
    for rel in new_files.0.keys() {
        if !old_files.0.contains_key(rel) && !allowed(rel, false) {
            return false;
        }
    }
    true
}

/// PE COFF `Machine` field from `bytes` (e.g. `0x14c` for i386), if `bytes` starts with a
/// minimal MZ + `PE\0\0` header.
fn pe_machine(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return None;
    }
    let pe_off = u32::from_le_bytes(bytes[0x3c..0x40].try_into().ok()?) as usize;
    let sig = bytes.get(pe_off..pe_off.checked_add(6)?)?;
    if &sig[0..4] != b"PE\0\0" {
        return None;
    }
    Some(u16::from_le_bytes([sig[4], sig[5]]))
}

/// A PE file whose section table or section data runs past its end: its writer was stopped.
/// Anything that is no PE file, or has no such table, is not called cut off.
fn pe_cut_off(b: &[u8]) -> bool {
    let u32_at = |o: usize| {
        Some(u32::from_le_bytes(
            b.get(o..o.checked_add(4)?)?.try_into().ok()?,
        ))
    };
    let u16_at = |o: usize| {
        Some(u16::from_le_bytes(
            b.get(o..o.checked_add(2)?)?.try_into().ok()?,
        ))
    };
    if b.get(..2) != Some(b"MZ") {
        return false;
    }
    let pe = match u32_at(0x3c) {
        Some(0) | None => return false,
        Some(v) => v as usize,
    };
    let (Some(count), Some(opt)) = (u16_at(pe + 6), u16_at(pe + 20)) else {
        return true;
    };
    if b.get(pe..pe + 4) != Some(b"PE\0\0") {
        return false;
    }
    let table = pe + 24 + usize::from(opt);
    (0..usize::from(count)).any(|i| {
        let s = table + i * 40;
        match (u32_at(s + 16), u32_at(s + 20)) {
            (Some(size), Some(at)) => u64::from(at) + u64::from(size) > b.len() as u64,
            _ => true,
        }
    })
}

/// Whether the interrupted update left the file `rel` of `dir` emptied or cut off: shorter than
/// Wine's marker needs, or Wine's own (marker) with its end missing. A file that
/// was not Wine's in `before`, or was as it is now, is not the update's.
fn left_cut(before: Option<&Path>, dir: &Path, rel: &Path, len: u64) -> bool {
    const CAP: u64 = 512 << 20;
    let Ok(now) = crate::guestfs::read_capped(dir, &dir.join(rel), CAP) else {
        return false;
    };
    let cut = len < 0x60 || (crate::pecopies::is_wine_builtin(&now) && pe_cut_off(&now));
    cut && before
        .and_then(|b| crate::guestfs::read_capped(b, &b.join(rel), CAP).ok())
        .is_none_or(|old| crate::pecopies::is_wine_builtin(&old) && old != now)
}

/// Resolve an ASCII-lowercased relative path under `root` case-insensitively without following
/// symlinks in any directory component. Returns the actual on-disk relative path if present.
fn resolve_ci_under(root: &Path, lower_rel: &str) -> Option<PathBuf> {
    let parts: Vec<&str> = lower_rel.split('/').filter(|p| !p.is_empty()).collect();
    let mut acc = PathBuf::new();
    for (i, want) in parts.iter().enumerate() {
        let cur = if acc.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(&acc)
        };
        let rd = std::fs::read_dir(&cur).ok()?;
        let mut found = None;
        for e in rd.flatten() {
            let name = e.file_name();
            if name.to_string_lossy().eq_ignore_ascii_case(want) {
                let m = std::fs::symlink_metadata(e.path()).ok()?;
                if i + 1 < parts.len() && !m.is_dir() {
                    return None;
                }
                found = Some(name);
                break;
            }
        }
        acc.push(found?);
    }
    Some(acc)
}

/// Resolve existing parent directories of `fallback_rel` under `root` case-insensitively
/// (without following symlinks) so missing files are copied into the existing folder casing.
fn resolve_ci_target(root: &Path, fallback_rel: &Path) -> PathBuf {
    let comps: Vec<_> = fallback_rel.components().collect();
    let mut acc = PathBuf::new();
    let mut matched = true;
    for (i, comp) in comps.iter().enumerate() {
        let std::path::Component::Normal(name) = comp else {
            continue;
        };
        let is_last = i + 1 == comps.len();
        if matched && !is_last {
            let cur = if acc.as_os_str().is_empty() {
                root.to_path_buf()
            } else {
                root.join(&acc)
            };
            let found = std::fs::read_dir(&cur).ok().and_then(|rd| {
                rd.flatten().find_map(|e| {
                    let n = e.file_name();
                    (n.to_string_lossy()
                        .eq_ignore_ascii_case(&name.to_string_lossy())
                        && std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir()))
                    .then_some(n)
                })
            });
            if let Some(existing) = found {
                acc.push(existing);
                continue;
            }
            matched = false;
        }
        acc.push(name);
    }
    acc
}

fn pick_other_module<'a>(
    lower: &str,
    before_file: Option<(&Path, &Path)>,
    sys32: &'a std::collections::HashMap<String, PathBuf>,
    wow64: &'a std::collections::HashMap<String, PathBuf>,
) -> Option<&'a Path> {
    const CAP: u64 = 512 << 20;
    match (sys32.get(lower), wow64.get(lower)) {
        (None, None) => None,
        (Some(m), None) | (None, Some(m)) => Some(m.as_path()),
        (Some(m64), Some(m32)) => {
            let (b_root, b_path) = before_file?;
            let old = crate::guestfs::read_capped(b_root, b_path, CAP).ok()?;
            if pe_machine(&old) == Some(0x14c) {
                Some(m32.as_path())
            } else {
                Some(m64.as_path())
            }
        }
    }
}

/// Mend Wine-owned PE files damaged or dropped by an interrupted prefix update when rollback
/// was refused (user files changed since the snapshot, or the snapshot is gone):
/// - any regular file the update left emptied or cut off ([`left_cut`]) in a place where this engine puts a module
///   (below `drive_c/windows`, skipping `drive_c/windows/temp`, with `pecopies::lost`'s
///   per-folder name rule, plus [`wine_program_files`]) is replaced atomically with the engine's
///   module; a whole Wine file is rewritten by the repeated update, a native file is left alone;
/// - when `before` is given, any file [`crate::pecopies::lost`] names, or any
///   [`wine_program_files`] place that held a Wine builtin in `before` and is missing in `dir`,
///   is copied from the engine (mode `0644`).
///
/// Outside `system32`/`syswow64` the module comes from the arch dir matching `before`'s copy
/// (`0x14c` -> i386, else the 64-bit dir); without `before`, such files are skipped unless only
/// one arch ships that name. Nothing else is touched.
pub fn mend_wine_files(
    before: Option<&Path>,
    dir: &Path,
    prefix_arch: &str,
    engine_lib: &Path,
) -> Result<Vec<String>> {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt;

    const CAP: u64 = 512 << 20;

    let mut sys32: HashMap<String, PathBuf> = HashMap::new();
    let mut wow64: HashMap<String, PathBuf> = HashMap::new();
    for (pdir, arch) in crate::pecopies::dir_pairs(prefix_arch, engine_lib) {
        let edir = engine_lib.join(arch);
        let Ok(rd) = std::fs::read_dir(&edir) else {
            continue;
        };
        for e in rd.filter_map(|e| e.ok()) {
            if !e.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            if let Ok(name) = e.file_name().into_string() {
                let lower = name.to_ascii_lowercase();
                let path = e.path();
                match pdir {
                    "system32" => {
                        sys32.insert(lower, path);
                    }
                    "syswow64" => {
                        wow64.insert(lower, path);
                    }
                    _ => {}
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Place {
        Root,
        System32,
        SysWow64,
        Other,
    }

    let mut mended = Vec::new();

    // 1. Short regular files (< 0x60 bytes) below drive_c/windows (skipping windows/temp).
    let win_rel = PathBuf::from("drive_c/windows");
    let win_root = dir.join(&win_rel);
    if std::fs::symlink_metadata(&win_root).is_ok_and(|m| m.is_dir()) {
        let mut stack = vec![(win_rel, Place::Root)];
        while let Some((rel, place)) = stack.pop() {
            let cur = dir.join(&rel);
            let rd = std::fs::read_dir(&cur).map_err(|e| Error::io_path("read", &cur, e))?;
            for entry in rd {
                let entry = entry.map_err(|e| Error::io_path("read", &cur, e))?;
                let file_name = entry.file_name();
                let lower = file_name.to_string_lossy().to_ascii_lowercase();
                let r = rel.join(&file_name);
                if matches!(place, Place::Root) && lower == "temp" {
                    continue;
                }
                let p = entry.path();
                let m = std::fs::symlink_metadata(&p).map_err(|e| Error::io_path("stat", &p, e))?;
                if m.is_dir() {
                    let next = match place {
                        Place::Root if lower == "system32" => Place::System32,
                        Place::Root if lower == "syswow64" => Place::SysWow64,
                        Place::Root => Place::Other,
                        other => other,
                    };
                    stack.push((r, next));
                } else if m.file_type().is_file()
                    && (sys32.contains_key(&lower) || wow64.contains_key(&lower))
                    && left_cut(before, dir, &r, m.len())
                {
                    let before_path = before.map(|b| b.join(&r));
                    let src = match place {
                        Place::System32 => sys32.get(&lower).map(PathBuf::as_path),
                        Place::SysWow64 => wow64.get(&lower).map(PathBuf::as_path),
                        Place::Root | Place::Other => pick_other_module(
                            &lower,
                            before.zip(before_path.as_deref()),
                            &sys32,
                            &wow64,
                        ),
                    };
                    if let Some(src) = src {
                        let mode = m.permissions().mode() & 0o777;
                        crate::guestfs::copy_into(dir, src, &p, mode)?;
                        mended.push(r.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }

    // 2. Missing Wine-builtin files below drive_c/windows reported by pecopies::lost.
    if let Some(b) = before {
        for rel_str in crate::pecopies::lost(b, dir, prefix_arch, engine_lib)? {
            let rel = PathBuf::from(&rel_str);
            let sub = rel.strip_prefix("drive_c/windows").unwrap_or(&rel);
            let comps: Vec<_> = sub.components().collect();
            let place = if comps.len() <= 1 {
                Place::Root
            } else {
                let first = comps[0].as_os_str().to_string_lossy().to_ascii_lowercase();
                match first.as_str() {
                    "system32" => Place::System32,
                    "syswow64" => Place::SysWow64,
                    _ => Place::Other,
                }
            };
            let Some(lower) = rel
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
            else {
                continue;
            };
            let b_path = b.join(&rel);
            let src = match place {
                Place::System32 => sys32.get(&lower).map(PathBuf::as_path),
                Place::SysWow64 => wow64.get(&lower).map(PathBuf::as_path),
                Place::Root | Place::Other => {
                    pick_other_module(&lower, Some((b, &b_path)), &sys32, &wow64)
                }
            };
            if let Some(src) = src {
                let dst = dir.join(&rel);
                if let Some(parent) = dst.parent() {
                    crate::guestfs::create_dir_all(dir, parent)?;
                }
                crate::guestfs::copy_into(dir, src, &dst, 0o644)?;
                mended.push(rel_str);
            }
        }
    }

    // 3. Wine's own program files outside drive_c/windows (short regular files, or missing files
    // that held a Wine builtin in `before`).
    for (lower_rel, module) in wine_program_files(prefix_arch, engine_lib) {
        if !std::fs::symlink_metadata(&module).is_ok_and(|m| m.file_type().is_file()) {
            continue;
        }
        match resolve_ci_under(dir, &lower_rel) {
            Some(existing_rel) => {
                let dst = dir.join(&existing_rel);
                if let Ok(m) = std::fs::symlink_metadata(&dst)
                    && m.file_type().is_file()
                    && left_cut(before, dir, &existing_rel, m.len())
                {
                    let mode = m.permissions().mode() & 0o777;
                    crate::guestfs::copy_into(dir, &module, &dst, mode)?;
                    mended.push(existing_rel.to_string_lossy().into_owned());
                }
            }
            None => {
                if let Some(b) = before
                    && let Some(before_rel) = resolve_ci_under(b, &lower_rel)
                    && crate::guestfs::read_capped(b, &b.join(&before_rel), CAP)
                        .is_ok_and(|bytes| crate::pecopies::is_wine_builtin(&bytes))
                {
                    let dst_rel = resolve_ci_target(dir, &before_rel);
                    let dst = dir.join(&dst_rel);
                    if let Some(parent) = dst.parent() {
                        crate::guestfs::create_dir_all(dir, parent)?;
                    }
                    crate::guestfs::copy_into(dir, &module, &dst, 0o644)?;
                    mended.push(dst_rel.to_string_lossy().into_owned());
                }
            }
        }
    }

    mended.sort();
    Ok(mended)
}

/// Bring an environment's PE copies to the engine in place (no guest code runs: only
/// `pecopies`' per-file atomic replacements under `drive_c/windows` and its manifest), check
/// them and stamp the prefix last.
pub fn refresh_env(prefix: &Path, engine_lib: &Path, engine_id: &str) -> Result<Value> {
    let before = UserFiles::of(prefix, 0)?;
    let arch = crate::runtime::prefix_arch(prefix);
    let o = crate::pecopies::refresh(prefix, &arch, engine_lib, None)?;
    let stale = crate::pecopies::unrefreshed(prefix, &arch, engine_lib, &o.kept);
    if let Some(first) = stale.first() {
        return Err(Error::HashMismatch(format!(
            "{} PE copies still differ from the engine (first: {first})",
            stale.len(),
        )));
    }
    let changed = before.changed_in(&UserFiles::of(prefix, 0)?);
    if let Some(first) = changed.first() {
        return Err(Error::HashMismatch(format!(
            "{} user files changed (first: {first})",
            changed.len(),
        )));
    }
    write_stamp(prefix, engine_id)?;
    Ok(o.json())
}

/// How many of `envs` (each environment's base and prefix) are of `base` and run now (`live`).
pub fn running_users(
    base: &str,
    envs: &[(String, PathBuf)],
    live: impl Fn(&Path) -> bool,
) -> usize {
    envs.iter().filter(|(b, d)| b == base && live(d)).count()
}

/// A prefix's failed attempts for one engine (`<home>/state/base-autorefresh/<key>.json`).
#[derive(Debug, Default, Serialize, Deserialize)]
struct Latch {
    engine: String,
    tries: u32,
    error: String,
    at_ms: u64,
}

fn latch_path(home: &Path, key: &str) -> Option<PathBuf> {
    (!key.is_empty() && !key.contains('/') && !key.starts_with('.'))
        .then(|| home.join(LATCHES).join(format!("{key}.json")))
}

fn read_latch(home: &Path, key: &str) -> Option<Latch> {
    let p = latch_path(home, key)?;
    serde_json::from_slice(&std::fs::read(p).ok()?).ok()
}

/// `key` (`base-<name>` or `env-<id>`) failed [`MAX_TRIES`] times on engine `engine_id`.
pub fn gave_up(home: &Path, key: &str, engine_id: &str) -> bool {
    read_latch(home, key).is_some_and(|l| l.engine == engine_id && l.tries >= MAX_TRIES)
}

pub fn note_failure(home: &Path, key: &str, engine_id: &str, error: &str) {
    let Some(p) = latch_path(home, key) else {
        return;
    };
    let tries = read_latch(home, key)
        .filter(|l| l.engine == engine_id)
        .map_or(0, |l| l.tries);
    let l = Latch {
        engine: engine_id.to_string(),
        tries: tries + 1,
        error: error.chars().take(2000).collect(),
        at_ms: crate::run::now_ms(),
    };
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let _ = std::fs::write(&p, serde_json::to_vec(&l).unwrap_or_default());
}

pub fn clear_failures(home: &Path, key: &str) {
    if let Some(p) = latch_path(home, key) {
        let _ = std::fs::remove_file(p);
    }
}

/// Write the progress record (atomically).
pub fn write_status(home: &Path, v: &Value) {
    let p = home.join(STATUS);
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = p.with_extension(format!("json.tmp-{}", std::process::id()));
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// The background refresh's lock: one `setup bases` at a time (None: another one runs).
pub fn take_lock(home: &Path) -> Option<crate::lockfile::LockFile> {
    try_flock(&home.join(LOCK)).ok().flatten()
}

/// A non-blocking flock on `p` (created 0600, never through a link), held across processes until
/// the returned file drops; Ok(None) while another holder has it.
pub fn try_flock(p: &Path) -> Result<Option<crate::lockfile::LockFile>> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d).map_err(|e| Error::io_path("create", d, e))?;
    }
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(p)
        .map_err(|e| Error::io_path("open", p, e))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(crate::lockfile::LockFile::held(f))),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(Error::io_path("lock", p, e)),
    }
}

/// How long `setup bases` waits for a base's apps to quit before it leaves that base for the
/// next start.
const WAIT_FOR_APPS: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// `vmmate setup bases`: refresh every stale base of this engine (or of `only`, an operator's
/// list), one at a time, writing [`STATUS`] as it goes. A base whose environment runs an app
/// waits for it (up to [`WAIT_FOR_APPS`], then it is left for the next start).
pub fn run_all(
    rt: &crate::runtime::Runtime,
    home: &Path,
    only: Option<&[String]>,
    progress: &dyn Fn(Value),
) -> Value {
    let Some(_lock) = take_lock(home) else {
        return json!({"skipped": "another base refresh runs", "passed": false});
    };
    let bases = match only {
        Some(names) => rt.stale_bases_among(names),
        None => rt.stale_bases(),
    };
    let total = bases.len();
    let (mut refreshed, mut failed, mut deferred) = (Vec::new(), Vec::new(), Vec::new());
    let started = crate::run::now_ms();
    for (i, base) in bases.iter().enumerate() {
        write_status(
            home,
            &json!({"state": "running", "pid": std::process::id(), "base": base, "done": i, "total": total, "started_ms": started}),
        );
        progress(
            json!({"step": "preparing", "what": "base_refresh", "base": base, "done": i, "total": total}),
        );
        let t0 = std::time::Instant::now();
        let mut busy = rt.base_in_use(base);
        while busy.is_some() && t0.elapsed() < WAIT_FOR_APPS {
            std::thread::sleep(std::time::Duration::from_secs(5));
            busy = rt.base_in_use(base);
        }
        if let Some(why) = busy {
            eprintln!("vmmate: base {base} is not refreshed now: {why} (the next start retries)");
            deferred.push(json!({"base": base, "why": why}));
            continue;
        }
        match rt.base_autorefresh(base) {
            Ok(v) => refreshed.push(v),
            // another process claimed the base after the check (a base-move): not a failure
            Err(Error::Busy(why)) => {
                eprintln!(
                    "vmmate: base {base} is not refreshed now: {why} (the next start retries)"
                );
                deferred.push(json!({"base": base, "why": why}));
            }
            Err(e) => {
                eprintln!("vmmate: base {base} kept as it was: its refresh failed: {e}");
                failed.push(json!({"base": base, "error": e.to_string(), "kind": e.kind()}));
            }
        }
    }
    let state = if failed.is_empty() { "done" } else { "failed" };
    let v = json!({"state": state, "passed": failed.is_empty() && deferred.is_empty(), "total": total, "refreshed": refreshed, "failed": failed, "deferred": deferred, "started_ms": started, "ended_ms": crate::run::now_ms()});
    write_status(home, &v);
    v
}

/// Start `vmmate setup bases` detached (its output in `<home>/logs/setup-bases.log`), so
/// `setup windows` does not wait for it; with `vcrun`, it builds the base's VC++ layer after
/// (on the refreshed base). Returns its pid and log.
#[allow(
    clippy::disallowed_methods,
    reason = "host-side start of our own `vmmate setup bases`, not a guest program; \
              every engine process it starts goes through ConfinedSpawner"
)]
pub fn spawn_background(home: &Path, base: &str, vcrun: bool) -> Option<(u32, PathBuf)> {
    let exe = std::env::current_exe().ok()?;
    let logs = home.join("logs");
    std::fs::create_dir_all(&logs).ok()?;
    let path = logs.join("setup-bases.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    let err = log.try_clone().ok()?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["setup", "bases", "--base", base, "--json"]);
    cmd.env_remove(vmmate_switches::AGENT_INTERNET_TEST.vmmate_name());
    if vcrun {
        cmd.arg("--vcrun");
    }
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(err)
        .spawn()
        .ok()?;
    Some((child.id(), path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d = crate::policy::real_path(&std::env::temp_dir())
            .join(format!("vmm-bref-{tag}-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(p: &Path, b: &[u8]) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b).unwrap();
    }

    fn builtin(body: &[u8]) -> Vec<u8> {
        let mut v = vec![b'M', b'Z'];
        v.resize(0x40, 0);
        v.extend_from_slice(b"Wine builtin DLL\0");
        v.extend_from_slice(body);
        v
    }

    fn native(body: &[u8]) -> Vec<u8> {
        let mut v = vec![b'M', b'Z'];
        v.resize(0x40, 0);
        v.extend_from_slice(b"This program cannot be run");
        v.extend_from_slice(body);
        v
    }

    /// A fake native arm64 engine's `lib/wine` of build `tag`.
    fn engine(root: &Path, tag: &[u8]) -> PathBuf {
        let lib = root.join("lib/wine");
        put(
            &lib.join("aarch64-windows/ntdll.dll"),
            &builtin(&[&b"a64 "[..], tag].concat()),
        );
        put(
            &lib.join("i386-windows/ntdll.dll"),
            &builtin(&[&b"i386 "[..], tag].concat()),
        );
        put(
            &lib.join("i386-windows/msvcp140.dll"),
            &builtin(&[&b"wine msvcp "[..], tag].concat()),
        );
        lib
    }

    /// A 64-bit base made by engine `lib` (copies, manifest, stamp `id`) with user files and a
    /// native VC++ DLL an installer put over Wine's.
    fn base(root: &Path, lib: &Path, id: &str) -> PathBuf {
        let b = root.join("bases/win64");
        put(
            &b.join("system.reg"),
            b"WINE REGISTRY Version 2\n#arch=win64\n",
        );
        let w = b.join("drive_c/windows");
        put(
            &w.join("system32/ntdll.dll"),
            &std::fs::read(lib.join("aarch64-windows/ntdll.dll")).unwrap(),
        );
        put(
            &w.join("syswow64/ntdll.dll"),
            &std::fs::read(lib.join("i386-windows/ntdll.dll")).unwrap(),
        );
        put(&w.join("syswow64/msvcp140.dll"), &native(b"microsoft vc"));
        crate::pecopies::record(&b, "win64", lib).unwrap();
        put(&b.join("drive_c/users/me/Documents/notes.txt"), b"mine");
        put(
            &b.join("drive_c/Program Files/App/app.exe"),
            &native(b"app"),
        );
        write_stamp(&b, id).unwrap();
        b
    }

    /// What `base_autorefresh`'s build step does, minus the sandboxed boot: clone, refresh.
    fn build_like_refresh<'a>(
        src: &'a Path,
        lib: &'a Path,
    ) -> impl FnOnce(&Path) -> Result<(Value, Vec<String>)> + 'a {
        move |tmp| {
            crate::env::clone_tree(src, tmp)?;
            let o = crate::pecopies::refresh(tmp, "win64", lib, None)?;
            Ok((o.json(), o.kept))
        }
    }

    fn tree(p: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut m = BTreeMap::new();
        let mut st = vec![p.to_path_buf()];
        while let Some(d) = st.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                if std::fs::symlink_metadata(e.path()).unwrap().is_dir() {
                    st.push(e.path());
                } else {
                    m.insert(
                        e.path().strip_prefix(p).unwrap().to_path_buf(),
                        std::fs::read(e.path()).unwrap(),
                    );
                }
            }
        }
        m
    }

    #[test]
    fn switch_defaults_on_for_the_bundled_engine_only() {
        assert!(enabled(None, true));
        assert!(!enabled(None, false));
        assert!(!enabled(Some(OsStr::new("0")), true));
        assert!(enabled(Some(OsStr::new("1")), false));
        assert!(enabled(Some(OsStr::new("")), true));
    }

    #[test]
    fn engine_change_is_seen_and_refreshed() {
        let t = tmpdir("change");
        let old = engine(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 7);
        let b = base(&t, &old, &id1);
        assert_eq!(stamp(&b).as_deref(), Some(id1.as_str()));
        assert_eq!(engine_pe_id(&old, None, 7), id1, "stable for one engine");
        assert_ne!(engine_pe_id(&old, None, 8), id1, "BUILD is part of the id");
        // the update: same layout, rebuilt DLLs (a fake engine of another build)
        let new = engine(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 8);
        assert_ne!(id1, id2);
        let tmp = b.with_file_name(".win64.tmp-1");
        let v = refresh_swap(&b, &tmp, &new, &id2, build_like_refresh(&b, &new)).unwrap();
        let w = b.join("drive_c/windows");
        assert_eq!(
            std::fs::read(w.join("syswow64/ntdll.dll")).unwrap(),
            std::fs::read(new.join("i386-windows/ntdll.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(w.join("system32/ntdll.dll")).unwrap(),
            std::fs::read(new.join("aarch64-windows/ntdll.dll")).unwrap()
        );
        // the native VC++ DLL stays
        assert_eq!(
            std::fs::read(w.join("syswow64/msvcp140.dll")).unwrap(),
            native(b"microsoft vc")
        );
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        assert_eq!(v["user_files"], 2);
        // the old base is in tmp, as it was
        assert_eq!(stamp(&tmp).as_deref(), Some(id1.as_str()));
        assert_eq!(
            std::fs::read(tmp.join("drive_c/windows/syswow64/ntdll.dll")).unwrap(),
            std::fs::read(old.join("i386-windows/ntdll.dll")).unwrap()
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn interrupted_refresh_keeps_the_old_base() {
        let t = tmpdir("interrupt");
        let old = engine(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 1);
        let b = base(&t, &old, &id1);
        let before = tree(&b);
        let new = engine(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        // the boot dies half way: the copy is half refreshed, the step fails
        let tmp = b.with_file_name(".win64.tmp-2");
        let r = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            crate::env::clone_tree(&b, tmp)?;
            std::fs::copy(
                new.join("i386-windows/ntdll.dll"),
                tmp.join("drive_c/windows/syswow64/ntdll.dll"),
            )
            .unwrap();
            Err(Error::AppUnresponsive(
                "wineboot did not finish in 300 s".into(),
            ))
        });
        assert!(r.is_err());
        assert_eq!(tree(&b), before, "the base is untouched");
        assert_eq!(stamp(&b).as_deref(), Some(id1.as_str()));
        // a refresh that skipped the PE step fails its check, and the base stays
        let tmp2 = b.with_file_name(".win64.tmp-3");
        let r = refresh_swap(&b, &tmp2, &new, &id2, |tmp| {
            crate::env::clone_tree(&b, tmp)?;
            Ok((json!({}), vec![]))
        });
        assert!(
            matches!(&r, Err(Error::HashMismatch(m)) if m.contains("PE copies")),
            "{r:?}"
        );
        assert_eq!(tree(&b), before);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn user_files_are_kept_or_the_refresh_is_refused() {
        let t = tmpdir("userfiles");
        let old = engine(&t.join("e1"), b"v1");
        let b = base(&t, &old, &engine_pe_id(&old, None, 1));
        let before = tree(&b);
        let new = engine(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        for (i, harm) in ["modify", "remove", "same-size"].iter().enumerate() {
            let tmp = b.with_file_name(format!(".win64.tmp-u{i}"));
            let r = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
                let v = build_like_refresh(&b, &new)(tmp)?;
                let f = tmp.join("drive_c/users/me/Documents/notes.txt");
                match *harm {
                    "modify" => std::fs::write(&f, b"changed by the boot").unwrap(),
                    "remove" => std::fs::remove_file(&f).unwrap(),
                    _ => {
                        // same size, mtime put back: only the hash sees it
                        let m = std::fs::metadata(&f).unwrap();
                        std::fs::write(&f, b"MINE").unwrap();
                        let fh = std::fs::File::options().write(true).open(&f).unwrap();
                        fh.set_modified(m.modified().unwrap()).unwrap();
                    }
                }
                Ok(v)
            });
            assert!(
                matches!(&r, Err(Error::HashMismatch(m)) if m.contains("notes.txt")),
                "{harm}: {r:?}"
            );
            assert_eq!(tree(&b), before, "{harm}");
            let _ = std::fs::remove_dir_all(&tmp);
        }
        // a file the boot adds is no change
        let tmp = b.with_file_name(".win64.tmp-add");
        refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            put(&tmp.join("drive_c/users/Public/new.txt"), b"x");
            Ok(v)
        })
        .unwrap();
        assert_eq!(
            std::fs::read(b.join("drive_c/users/me/Documents/notes.txt")).unwrap(),
            b"mine"
        );
        assert_eq!(
            std::fs::read(b.join("drive_c/Program Files/App/app.exe")).unwrap(),
            native(b"app")
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn user_temp_leftovers_do_not_block_the_refresh() {
        let temps = [
            "drive_c/users/me/AppData/Local/Temp",
            "drive_c/users/me/Temp",
        ];
        let t = tmpdir("temp");
        let old = engine(&t.join("e1"), b"v1");
        let b = base(&t, &old, &engine_pe_id(&old, None, 1));
        let new = engine(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        for d in temps {
            put(&b.join(d).join("nsq2d00.tmp/UAC.dll"), &native(b"nsis uac"));
        }
        let before = tree(&b);
        // the boot also changes or removes a user file: still refused
        for (i, harm) in ["modify", "remove"].iter().enumerate() {
            let tmp = b.with_file_name(format!(".win64.tmp-t{i}"));
            let r = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
                let v = build_like_refresh(&b, &new)(tmp)?;
                for d in temps {
                    std::fs::remove_dir_all(tmp.join(d)).unwrap();
                }
                let f = tmp.join("drive_c/users/me/Documents/notes.txt");
                match *harm {
                    "modify" => std::fs::write(&f, b"changed by the boot").unwrap(),
                    _ => std::fs::remove_file(&f).unwrap(),
                }
                Ok(v)
            });
            assert!(
                matches!(&r, Err(Error::HashMismatch(m))
                    if m.contains("removed 1 user files") && m.contains("notes.txt")),
                "{harm}: {r:?}"
            );
            assert_eq!(tree(&b), before, "{harm}");
            let _ = std::fs::remove_dir_all(&tmp);
        }
        // the boot cleans the Temp folders only: the refresh goes through
        let tmp = b.with_file_name(".win64.tmp-tok");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            for d in temps {
                std::fs::remove_dir_all(tmp.join(d)).unwrap();
            }
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["user_files"], 2);
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        for d in temps {
            assert!(!b.join(d).exists(), "{d}");
            assert!(tmp.join(d).join("nsq2d00.tmp/UAC.dll").is_file(), "{d}");
        }
        assert_eq!(
            std::fs::read(b.join("drive_c/users/me/Documents/notes.txt")).unwrap(),
            b"mine"
        );

        // a lower-case Temp path (as an installer may create it) is skipped too
        let t2 = tmpdir("temp-case");
        let b = base(&t2, &old, &engine_pe_id(&old, None, 1));
        let lower = "drive_c/users/me/appdata/local/temp";
        put(&b.join(lower).join("leftover.tmp"), b"x");
        let names: Vec<_> = std::fs::read_dir(b.join("drive_c/users/me"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(names.iter().any(|n| n == "appdata"), "{names:?}");
        let tmp = b.with_file_name(".win64.tmp-tcase");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            std::fs::remove_file(tmp.join(lower).join("leftover.tmp")).unwrap();
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["user_files"], 2);
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        std::fs::remove_dir_all(&t2).unwrap();
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn only_user_temp_folders_are_skipped() {
        for p in [
            "drive_c/windows",
            "drive_c/vmmate/io",
            "drive_c/users/me/AppData/Local/Temp",
            "drive_c/users/me/appdata/local/temp",
            "drive_c/USERS/Me/APPDATA/LOCAL/TEMP",
            "drive_c/users/me/Temp",
        ] {
            assert!(skipped(Path::new(p), true), "{p}");
        }
        // a regular file named Temp stays guarded, as does the shared Public profile
        assert!(!skipped(Path::new("drive_c/users/me/Temp"), false));
        assert!(!skipped(
            Path::new("drive_c/users/me/AppData/Local/Temp"),
            false
        ));
        assert!(!skipped(Path::new("drive_c/users/Public/Temp"), true));
        assert!(skipped(Path::new("drive_c/windows"), false));
        for p in [
            "drive_c/users/me",
            "drive_c/users/me/AppData/Local",
            "drive_c/users/me/AppData/Local/Temp2",
            "drive_c/users/me/AppData/Roaming/Temp",
            "drive_c/users/me/Documents/Temp",
            "drive_c/users/temp",
            "drive_c/temp",
            "drive_c/users/me/AppData/Local/Temp/x.tmp",
        ] {
            assert!(!skipped(Path::new(p), true), "{p}");
        }
    }

    #[test]
    fn environment_is_refreshed_in_place_and_stamped() {
        let t = tmpdir("env");
        let old = engine(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 1);
        let b = base(&t, &old, &id1);
        // an environment cloned from the base inherits its stamp
        let env = t.join("prefixes/e1");
        std::fs::create_dir_all(env.parent().unwrap()).unwrap();
        crate::env::clone_tree(&b, &env).unwrap();
        assert_eq!(stamp(&env).as_deref(), Some(id1.as_str()));
        let new = engine(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        refresh_env(&env, &new, &id2).unwrap();
        assert_eq!(stamp(&env).as_deref(), Some(id2.as_str()));
        assert_eq!(
            std::fs::read(env.join("drive_c/windows/syswow64/ntdll.dll")).unwrap(),
            std::fs::read(new.join("i386-windows/ntdll.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(env.join("drive_c/users/me/Documents/notes.txt")).unwrap(),
            b"mine"
        );
        assert_eq!(
            std::fs::read(env.join("drive_c/windows/syswow64/msvcp140.dll")).unwrap(),
            native(b"microsoft vc")
        );
        // the base it came from is not touched by the environment's refresh
        assert_eq!(stamp(&b).as_deref(), Some(id1.as_str()));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn running_app_guard_counts_only_live_envs_of_the_base() {
        let envs = vec![
            ("win64".to_string(), PathBuf::from("/p/a")),
            ("win64".to_string(), PathBuf::from("/p/b")),
            ("other".to_string(), PathBuf::from("/p/c")),
        ];
        let live = |d: &Path| d != Path::new("/p/b");
        assert_eq!(running_users("win64", &envs, live), 1);
        assert_eq!(running_users("other", &envs, live), 1);
        assert_eq!(running_users("win64", &envs, |_| false), 0);
        assert_eq!(running_users("none", &envs, |_| true), 0);
    }

    #[test]
    fn failures_latch_per_engine() {
        let home = tmpdir("latch");
        assert!(!gave_up(&home, "base-win64", "e1"));
        for _ in 0..MAX_TRIES {
            note_failure(&home, "base-win64", "e1", "boom");
        }
        assert!(gave_up(&home, "base-win64", "e1"));
        // a new engine tries again
        assert!(!gave_up(&home, "base-win64", "e2"));
        note_failure(&home, "base-win64", "e2", "boom");
        assert!(!gave_up(&home, "base-win64", "e2"));
        clear_failures(&home, "base-win64");
        assert!(!gave_up(&home, "base-win64", "e1"));
        assert!(latch_path(&home, "../x").is_none());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn swap_exchanges_two_trees() {
        let t = tmpdir("swap");
        put(&t.join("a/f"), b"a");
        put(&t.join("b/f"), b"b");
        swap(&t.join("a"), &t.join("b")).unwrap();
        assert_eq!(std::fs::read(t.join("a/f")).unwrap(), b"b");
        assert_eq!(std::fs::read(t.join("b/f")).unwrap(), b"a");
        assert!(swap(&t.join("a"), &t.join("missing")).is_err());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn one_background_refresh_at_a_time() {
        let home = tmpdir("lock");
        let held = take_lock(&home).unwrap();
        assert!(take_lock(&home).is_none());
        drop(held);
        assert!(take_lock(&home).is_some());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn stamp_rejects_garbage() {
        let t = tmpdir("stamp");
        assert_eq!(stamp(&t), None);
        std::fs::write(t.join(STAMP), "not a stamp").unwrap();
        assert_eq!(stamp(&t), None);
        write_stamp(&t, &"ab".repeat(32)).unwrap();
        assert_eq!(stamp(&t), Some("ab".repeat(32)));
        std::fs::remove_dir_all(&t).unwrap();
    }

    const WINE_PROGS: &[(&str, &str)] = &[
        ("Common Files/System/ADO/msado15.dll", "msado15.dll"),
        ("Common Files/System/OLE DB/oledb32.dll", "oledb32.dll"),
        ("Common Files/System/OLE DB/msdaps.dll", "msdaps.dll"),
        ("Common Files/System/OLE DB/msdasql.dll", "msdasql.dll"),
        ("Windows Media Player/wmplayer.exe", "wmplayer.exe"),
        ("Windows NT/Accessories/wordpad.exe", "wordpad.exe"),
        ("Internet Explorer/iexplore.exe", "iexplore.exe"),
    ];

    const SAMPLE_WINE_INF: &str = "\
; Wine prefix setup
[FakeDlls]
12,,*.sys,-
11,,ntdll.dll
16427,Microsoft Shared\\TextConv,
16427,System\\ADO,msado15.dll
16427,System\\OLE DB,oledb32.dll
16427,System\\OLE DB,msdaps.dll
16427,System\\OLE DB,msdasql.dll
16422,Windows Media Player,wmplayer.exe
16422,Windows NT\\Accessories,wordpad.exe
16422,Internet Explorer,iexplore.exe

[FakeDllsWow64]
; Wine's own program files outside windows
16427,Microsoft Shared\\TextConv,
16427,System\\ADO,msado15.dll
16427,System\\OLE DB,oledb32.dll
16427,System\\OLE DB,msdaps.dll
16427,System\\OLE DB,msdasql.dll
16422,Windows Media Player,wmplayer.exe
16422,Windows NT\\Accessories,wordpad.exe
16422,Internet Explorer,iexplore.exe
";

    fn engine_with_progs(root: &Path, tag: &[u8]) -> PathBuf {
        let lib = engine(root, tag);
        for (_, name) in WINE_PROGS {
            for arch in ["aarch64-windows", "i386-windows"] {
                let body = [arch.as_bytes(), b" ", name.as_bytes(), b" ", tag].concat();
                put(&lib.join(arch).join(name), &builtin(&body));
            }
        }
        put(
            &root.join("share/wine/wine.inf"),
            SAMPLE_WINE_INF.as_bytes(),
        );
        lib
    }

    fn base_with_progs(root: &Path, lib: &Path, id: &str) -> PathBuf {
        let b = base(root, lib, id);
        for (sub, name) in WINE_PROGS {
            for (pf, arch) in [
                ("Program Files", "aarch64-windows"),
                ("Program Files (x86)", "i386-windows"),
            ] {
                let body = [arch.as_bytes(), b" ", name.as_bytes(), b" v0"].concat();
                put(&b.join("drive_c").join(pf).join(sub), &builtin(&body));
            }
        }
        b
    }

    fn renew_all_progs(prefix: &Path, lib: &Path) {
        for (sub, name) in WINE_PROGS {
            for (pf, arch) in [
                ("Program Files", "aarch64-windows"),
                ("Program Files (x86)", "i386-windows"),
            ] {
                let dst = prefix.join("drive_c").join(pf).join(sub);
                std::fs::copy(lib.join(arch).join(name), dst).unwrap();
            }
        }
    }

    #[test]
    fn wine_programs_renewed_by_the_update_are_accepted() {
        let t = tmpdir("progs-ok");
        let old = engine_with_progs(&t.join("e1"), b"v1");
        let b = base_with_progs(&t, &old, &engine_pe_id(&old, None, 1));
        let new = engine_with_progs(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        let tmp = b.with_file_name(".win64.tmp-progs");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            renew_all_progs(tmp, &new);
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["wine_files"], 14);
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        for (sub, name) in WINE_PROGS {
            for (pf, arch) in [
                ("Program Files", "aarch64-windows"),
                ("Program Files (x86)", "i386-windows"),
            ] {
                let got = std::fs::read(b.join("drive_c").join(pf).join(sub)).unwrap();
                let want = std::fs::read(new.join(arch).join(name)).unwrap();
                assert_eq!(got, want, "{pf}/{sub}");
            }
        }
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn native_files_in_wine_places_stay_untouched_while_others_renew() {
        let t = tmpdir("progs-native");
        let old = engine_with_progs(&t.join("e1"), b"v1");
        let b = base_with_progs(&t, &old, &engine_pe_id(&old, None, 1));
        let wmp = "drive_c/Program Files/Windows Media Player/wmplayer.exe";
        let ado32 = "drive_c/Program Files (x86)/Common Files/System/ADO/msado15.dll";
        put(&b.join(wmp), &native(b"microsoft wmp"));
        put(&b.join(ado32), &native(b"microsoft ado"));
        let new = engine_with_progs(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        let tmp = b.with_file_name(".win64.tmp-nat");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            for (sub, name) in WINE_PROGS {
                for (pf, arch) in [
                    ("Program Files", "aarch64-windows"),
                    ("Program Files (x86)", "i386-windows"),
                ] {
                    let rel = format!("drive_c/{pf}/{sub}");
                    if rel == wmp || rel == ado32 {
                        continue;
                    }
                    std::fs::copy(new.join(arch).join(name), tmp.join(&rel)).unwrap();
                }
            }
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["wine_files"], 12);
        assert_eq!(
            std::fs::read(b.join(wmp)).unwrap(),
            native(b"microsoft wmp")
        );
        assert_eq!(
            std::fs::read(b.join(ado32)).unwrap(),
            native(b"microsoft ado")
        );
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn unverified_changes_in_wine_places_are_refused() {
        let t = tmpdir("progs-refuse");
        let old = engine_with_progs(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 1);
        let new = engine_with_progs(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);

        let check_refused =
            |tag: &str, expect: &str, prep: &dyn Fn(&Path), mutate: &dyn Fn(&Path)| {
                let case = t.join(tag);
                let b = base_with_progs(&case, &old, &id1);
                prep(&b);
                let before = tree(&b);
                let tmp = b.with_file_name(format!(".win64.tmp-{tag}"));
                let r = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
                    let v = build_like_refresh(&b, &new)(tmp)?;
                    renew_all_progs(tmp, &new);
                    mutate(tmp);
                    Ok(v)
                });
                assert!(
                    matches!(&r, Err(Error::HashMismatch(m)) if m.contains(expect)),
                    "{tag}: {r:?}"
                );
                assert_eq!(tree(&b), before, "{tag}");
            };

        // native old file overwritten with the engine's module
        check_refused(
            "native-overwritten",
            "wmplayer.exe",
            &|b| {
                put(
                    &b.join("drive_c/Program Files/Windows Media Player/wmplayer.exe"),
                    &native(b"microsoft wmp"),
                );
            },
            &|_| {},
        );
        // Wine's old file replaced by another build's builtin
        check_refused("wrong-builtin", "iexplore.exe", &|_| {}, &|tmp| {
            put(
                &tmp.join("drive_c/Program Files/Internet Explorer/iexplore.exe"),
                &builtin(b"other build"),
            );
        });
        // i386 module written into Program Files (wrong architecture)
        check_refused("wrong-arch", "wordpad.exe", &|_| {}, &|tmp| {
            std::fs::copy(
                new.join("i386-windows/wordpad.exe"),
                tmp.join("drive_c/Program Files/Windows NT/Accessories/wordpad.exe"),
            )
            .unwrap();
        });
        // Wine copy removed
        check_refused("removed", "msado15.dll", &|_| {}, &|tmp| {
            std::fs::remove_file(
                tmp.join("drive_c/Program Files (x86)/Common Files/System/ADO/msado15.dll"),
            )
            .unwrap();
        });
        // Wine copy replaced by a symlink to the engine's module
        check_refused("symlink", "oledb32.dll", &|_| {}, &|tmp| {
            let dst = tmp.join("drive_c/Program Files/Common Files/System/OLE DB/oledb32.dll");
            std::fs::remove_file(&dst).unwrap();
            std::os::unix::fs::symlink(new.join("aarch64-windows/oledb32.dll"), &dst).unwrap();
        });
        // renewed copy with a second hard link inside the prefix
        check_refused("hardlink", "iexplore.exe", &|_| {}, &|tmp| {
            std::fs::hard_link(
                tmp.join("drive_c/Program Files/Internet Explorer/iexplore.exe"),
                tmp.join("drive_c/windows/temp-link.exe"),
            )
            .unwrap();
        });
        // Wine-marked file with a module's name in a place wine.inf does not name
        check_refused(
            "unnamed-place",
            "Program Files/App/iexplore.exe",
            &|b| {
                put(
                    &b.join("drive_c/Program Files/App/iexplore.exe"),
                    &builtin(b"old app ie"),
                );
            },
            &|tmp| {
                std::fs::copy(
                    new.join("aarch64-windows/iexplore.exe"),
                    tmp.join("drive_c/Program Files/App/iexplore.exe"),
                )
                .unwrap();
            },
        );
        // user document changed while the 14 are also renewed
        check_refused("user-doc", "notes.txt", &|_| {}, &|tmp| {
            let f = tmp.join("drive_c/users/me/Documents/notes.txt");
            std::fs::write(f, b"changed").unwrap();
        });
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn trimmed_engine_removing_wine_copies_is_accepted_but_native_refused() {
        let t = tmpdir("progs-trimmed");
        let old = engine_with_progs(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 1);
        let new = engine_with_progs(&t.join("e2"), b"v2");
        for arch in ["aarch64-windows", "i386-windows"] {
            std::fs::remove_file(new.join(arch).join("wordpad.exe")).unwrap();
        }
        let id2 = engine_pe_id(&new, None, 2);

        let update = |tmp: &Path| {
            for (sub, name) in WINE_PROGS {
                for (pf, arch) in [
                    ("Program Files", "aarch64-windows"),
                    ("Program Files (x86)", "i386-windows"),
                ] {
                    let dst = tmp.join("drive_c").join(pf).join(sub);
                    if *name == "wordpad.exe" {
                        std::fs::remove_file(&dst).unwrap();
                    } else {
                        std::fs::copy(new.join(arch).join(name), &dst).unwrap();
                    }
                }
            }
        };

        let b = base_with_progs(&t.join("ok"), &old, &id1);
        let tmp = b.with_file_name(".win64.tmp-trim-ok");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            update(tmp);
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["wine_files"], 14);
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));
        for (sub, name) in WINE_PROGS {
            for (pf, arch) in [
                ("Program Files", "aarch64-windows"),
                ("Program Files (x86)", "i386-windows"),
            ] {
                let p = b.join("drive_c").join(pf).join(sub);
                if *name == "wordpad.exe" {
                    assert!(!p.exists(), "{pf}/{sub}");
                } else {
                    assert_eq!(
                        std::fs::read(&p).unwrap(),
                        std::fs::read(new.join(arch).join(name)).unwrap(),
                        "{pf}/{sub}"
                    );
                }
            }
        }

        let b_nat = base_with_progs(&t.join("nat"), &old, &id1);
        put(
            &b_nat.join("drive_c/Program Files/Windows NT/Accessories/wordpad.exe"),
            &native(b"microsoft wordpad"),
        );
        let before = tree(&b_nat);
        let tmp_nat = b_nat.with_file_name(".win64.tmp-trim-nat");
        let r = refresh_swap(&b_nat, &tmp_nat, &new, &id2, |tmp| {
            let v = build_like_refresh(&b_nat, &new)(tmp)?;
            update(tmp);
            Ok(v)
        });
        assert!(
            matches!(&r, Err(Error::HashMismatch(m)) if m.contains("wordpad.exe")),
            "{r:?}"
        );
        assert_eq!(tree(&b_nat), before);
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn wine_program_case_insensitive_path_is_accepted() {
        let t = tmpdir("progs-case");
        let old = engine_with_progs(&t.join("e1"), b"v1");
        let id1 = engine_pe_id(&old, None, 1);
        let new = engine_with_progs(&t.join("e2"), b"v2");
        let id2 = engine_pe_id(&new, None, 2);
        let rel = "drive_c/program files/internet explorer/IEXPLORE.EXE";
        let lower_rel = "drive_c/program files/internet explorer/iexplore.exe";

        let make_case_base = |dir: PathBuf| {
            let b = dir.join("bases/win64");
            put(
                &b.join("system.reg"),
                b"WINE REGISTRY Version 2\n#arch=win64\n",
            );
            let w = b.join("drive_c/windows");
            put(
                &w.join("system32/ntdll.dll"),
                &std::fs::read(old.join("aarch64-windows/ntdll.dll")).unwrap(),
            );
            put(
                &w.join("syswow64/ntdll.dll"),
                &std::fs::read(old.join("i386-windows/ntdll.dll")).unwrap(),
            );
            crate::pecopies::record(&b, "win64", &old).unwrap();
            put(&b.join("drive_c/users/me/Documents/notes.txt"), b"mine");
            put(&b.join(rel), &builtin(b"aarch64-windows iexplore.exe v0"));
            write_stamp(&b, &id1).unwrap();
            b
        };

        let b = make_case_base(t.join("in-place"));
        let tmp = b.with_file_name(".win64.tmp-case");
        let v = refresh_swap(&b, &tmp, &new, &id2, |tmp| {
            let v = build_like_refresh(&b, &new)(tmp)?;
            std::fs::copy(new.join("aarch64-windows/iexplore.exe"), tmp.join(rel)).unwrap();
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["wine_files"], 1);
        assert_eq!(
            std::fs::read(b.join(rel)).unwrap(),
            std::fs::read(new.join("aarch64-windows/iexplore.exe")).unwrap()
        );
        assert_eq!(stamp(&b).as_deref(), Some(id2.as_str()));

        let b2 = make_case_base(t.join("case-change"));
        let tmp2 = b2.with_file_name(".win64.tmp-case2");
        let v = refresh_swap(&b2, &tmp2, &new, &id2, |tmp| {
            let v = build_like_refresh(&b2, &new)(tmp)?;
            std::fs::remove_file(tmp.join(rel)).unwrap();
            std::fs::copy(
                new.join("aarch64-windows/iexplore.exe"),
                tmp.join(lower_rel),
            )
            .unwrap();
            Ok(v)
        })
        .unwrap();
        assert_eq!(v["wine_files"], 1);
        assert_eq!(
            std::fs::read(b2.join(lower_rel)).unwrap(),
            std::fs::read(new.join("aarch64-windows/iexplore.exe")).unwrap()
        );
        assert_eq!(stamp(&b2).as_deref(), Some(id2.as_str()));
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn wine_program_files_maps_win32_and_win64() {
        let t = tmpdir("progs-map");
        let lib = engine_with_progs(&t.join("e1"), b"v1");
        let p32 = t.join("win32");
        put(
            &p32.join("system.reg"),
            b"WINE REGISTRY Version 2\n#arch=win32\n",
        );
        let m32 = wine_program_files(&crate::runtime::prefix_arch(&p32), &lib);
        assert_eq!(m32.len(), 7);
        assert_eq!(
            m32.get("drive_c/program files/internet explorer/iexplore.exe"),
            Some(&lib.join("i386-windows/iexplore.exe"))
        );
        assert_eq!(
            m32.get("drive_c/program files/common files/system/ado/msado15.dll"),
            Some(&lib.join("i386-windows/msado15.dll"))
        );
        assert!(!m32.keys().any(|k| k.contains("(x86)")));

        let m64 = wine_program_files("win64", &lib);
        assert_eq!(m64.len(), 14);
        assert_eq!(
            m64.get("drive_c/program files/internet explorer/iexplore.exe"),
            Some(&lib.join("aarch64-windows/iexplore.exe"))
        );
        assert_eq!(
            m64.get("drive_c/program files (x86)/internet explorer/iexplore.exe"),
            Some(&lib.join("i386-windows/iexplore.exe"))
        );
        assert_eq!(
            m64.get("drive_c/program files (x86)/common files/system/ado/msado15.dll"),
            Some(&lib.join("i386-windows/msado15.dll"))
        );
        assert!(
            !m64.keys()
                .any(|k| k.contains("textconv") || k.contains('*') || k.contains("ntdll"))
        );

        let split_root = t.join("e-sections");
        let split_lib = engine(&split_root, b"v1");
        for name in ["only64.exe", "only32.exe", "pre.exe"] {
            for arch in ["aarch64-windows", "i386-windows"] {
                put(&split_lib.join(arch).join(name), &builtin(name.as_bytes()));
            }
        }
        put(
            &split_root.join("share/wine/wine.inf"),
            b"[FakeDllsPreInstall]\n16422,Pre,pre.exe\n\
              [FakeDllsWin64]\n16422,Only64,only64.exe\n\
              [FakeDllsWin32]\n16422,Only32,only32.exe\n",
        );
        assert_eq!(
            wine_program_files("win32", &split_lib),
            BTreeMap::from([(
                "drive_c/program files/only32/only32.exe".to_string(),
                split_lib.join("i386-windows/only32.exe"),
            )])
        );
        assert_eq!(
            wine_program_files("win64", &split_lib),
            BTreeMap::from([
                (
                    "drive_c/program files/only64/only64.exe".to_string(),
                    split_lib.join("aarch64-windows/only64.exe"),
                ),
                (
                    "drive_c/program files (x86)/only32/only32.exe".to_string(),
                    split_lib.join("i386-windows/only32.exe"),
                ),
            ])
        );

        let no_inf = engine(&t.join("noinf"), b"v1");
        assert!(wine_program_files("win64", &no_inf).is_empty());
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn a_lost_system_file_refuses_the_refresh() {
        let t = tmpdir("lost");
        let old = engine(&t.join("e1"), b"v1");
        put(&old.join("aarch64-windows/x.sys"), &builtin(b"x v1"));
        put(
            &old.join("aarch64-windows/trimmed.dll"),
            &builtin(b"trimmed v1"),
        );
        let id1 = engine_pe_id(&old, None, 1);

        let new = engine(&t.join("e2"), b"v2");
        put(&new.join("aarch64-windows/x.sys"), &builtin(b"x v2"));
        let id2 = engine_pe_id(&new, None, 2);

        // Case 1: an engine module in system32 disappears during the refresh.
        let b1 = base(&t.join("c1"), &old, &id1);
        let before1 = tree(&b1);
        let tmp1 = b1.with_file_name(".win64.tmp-lost1");
        let r1 = refresh_swap(&b1, &tmp1, &new, &id2, |tmp| {
            let v = build_like_refresh(&b1, &new)(tmp)?;
            std::fs::remove_file(tmp.join("drive_c/windows/system32/ntdll.dll")).unwrap();
            Ok(v)
        });
        assert!(
            matches!(&r1, Err(Error::HashMismatch(m)) if m.contains("ntdll.dll")),
            "{r1:?}"
        );
        assert_eq!(tree(&b1), before1);
        assert_eq!(stamp(&b1).as_deref(), Some(id1.as_str()));

        // Case 2: a shipped driver in a subfolder (system32/drivers/x.sys) disappears.
        let b2 = base(&t.join("c2"), &old, &id1);
        put(
            &b2.join("drive_c/windows/system32/drivers/x.sys"),
            &builtin(b"x v1"),
        );
        let before2 = tree(&b2);
        let tmp2 = b2.with_file_name(".win64.tmp-lost2");
        let r2 = refresh_swap(&b2, &tmp2, &new, &id2, |tmp| {
            let v = build_like_refresh(&b2, &new)(tmp)?;
            std::fs::remove_file(tmp.join("drive_c/windows/system32/drivers/x.sys")).unwrap();
            Ok(v)
        });
        assert!(
            matches!(&r2, Err(Error::HashMismatch(m)) if m.contains("drivers/x.sys")),
            "{r2:?}"
        );
        assert_eq!(tree(&b2), before2);
        assert_eq!(stamp(&b2).as_deref(), Some(id1.as_str()));

        // Case 3: a module the new engine no longer ships disappears from system32 -> Ok.
        let b3 = base(&t.join("c3"), &old, &id1);
        put(
            &b3.join("drive_c/windows/system32/trimmed.dll"),
            &builtin(b"trimmed v1"),
        );
        let tmp3 = b3.with_file_name(".win64.tmp-lost3");
        let r3 = refresh_swap(&b3, &tmp3, &new, &id2, |tmp| {
            let v = build_like_refresh(&b3, &new)(tmp)?;
            std::fs::remove_file(tmp.join("drive_c/windows/system32/trimmed.dll")).unwrap();
            Ok(v)
        });
        assert!(r3.is_ok(), "{r3:?}");
        assert_eq!(stamp(&b3).as_deref(), Some(id2.as_str()));
        assert!(!b3.join("drive_c/windows/system32/trimmed.dll").exists());

        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn a_full_disk_is_said_in_plain_words() {
        let reserve = crate::runtime::DISK_RESERVE;
        assert!(crate::runtime::check_space(reserve).is_ok());
        let e = crate::runtime::check_space(reserve - 1).unwrap_err();
        assert_eq!(
            e.to_string(),
            "disk quota: Not enough free space: VMMate needs 1.1 GB, and this Mac has 1.0 GB. Free some space and try again."
        );
    }

    #[test]
    fn update_space_check_needs_reserve_plus_engine_bytes() {
        let reserve = crate::runtime::DISK_RESERVE;
        assert!(crate::runtime::check_update_space(reserve, 0).is_ok());
        assert!(crate::runtime::check_update_space(reserve + 4096, 4096).is_ok());
        let err = crate::runtime::check_update_space(reserve + 4095, 4096).unwrap_err();
        // needed rounded up, free down: the two never read the same
        let (want_need, want_free) = ("1.1", "1.0");
        assert!(
            matches!(&err, Error::DiskQuota(m)
            if m == &format!(
                "Updating this app's Windows files needs {want_need} GB free; this Mac has {want_free} GB. Free some space and open it again."
            )),
            "{err:?}"
        );
        assert!(matches!(
            crate::runtime::check_update_space(u64::MAX - 1, u64::MAX),
            Err(Error::DiskQuota(_))
        ));
    }

    #[test]
    fn check_no_lost_system_files_reports_missing_and_passes_when_intact() {
        let t = tmpdir("r8-lost");
        let lib = engine(&t.join("e"), b"v1");
        let before = base(&t.join("before"), &lib, &engine_pe_id(&lib, None, 1));
        let after = t.join("after");
        crate::env::clone_tree(&before, &after).unwrap();

        assert!(check_no_lost_system_files(&before, &after, "win64", &lib).is_ok());

        std::fs::remove_file(after.join("drive_c/windows/system32/ntdll.dll")).unwrap();
        let err = check_no_lost_system_files(&before, &after, "win64", &lib).unwrap_err();
        assert!(
            matches!(&err, Error::HashMismatch(m)
                if m == "the refresh lost 1 system files the engine ships (first: drive_c/windows/system32/ntdll.dll)"),
            "{err:?}"
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    fn builtin_with_machine(machine: u16, body: &[u8]) -> Vec<u8> {
        let mut v = vec![0u8; 0x80];
        v[0] = b'M';
        v[1] = b'Z';
        v[0x3c..0x40].copy_from_slice(&0x60u32.to_le_bytes());
        v[0x40..0x40 + 17].copy_from_slice(b"Wine builtin DLL\0");
        v[0x60..0x64].copy_from_slice(b"PE\0\0");
        v[0x64..0x66].copy_from_slice(&machine.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    /// A Wine module cut off after its marker is renewed; a whole one, a native one with the same
    /// damage and a short file that was there before the update stay.
    #[test]
    fn mend_wine_files_renews_only_what_the_update_cut_off() {
        let t = tmpdir("mend-cut");
        let lib = engine(&t.join("e"), b"v2");
        let with_section = |marker: bool, tag: u8| {
            let mut v = builtin_with_machine(0xaa64, b"");
            if !marker {
                v[0x40..0x51].fill(b'x');
            }
            v.resize(0x400, 0);
            v[0x66..0x68].copy_from_slice(&1u16.to_le_bytes()); // one section, no optional header
            v[0x78 + 16..0x78 + 20].copy_from_slice(&0x200u32.to_le_bytes());
            v[0x78 + 20..0x78 + 24].copy_from_slice(&0x200u32.to_le_bytes());
            v[0x200..].fill(tag);
            v
        };
        for n in ["cut.dll", "whole.dll", "nat.dll", "tiny.dll"] {
            put(
                &lib.join("aarch64-windows").join(n),
                &with_section(true, b'2'),
            );
        }
        let before = base(&t.join("before"), &lib, &engine_pe_id(&lib, None, 1));
        let s32 = "drive_c/windows/system32";
        put(&before.join(s32).join("cut.dll"), &with_section(true, b'1'));
        put(
            &before.join(s32).join("whole.dll"),
            &with_section(true, b'1'),
        );
        put(
            &before.join(s32).join("nat.dll"),
            &with_section(false, b'1'),
        );
        put(&before.join(s32).join("tiny.dll"), b"mine");
        let dir = t.join("now");
        crate::env::clone_tree(&before, &dir).unwrap();
        put(
            &dir.join(s32).join("cut.dll"),
            &with_section(true, b'2')[..0x300],
        );
        put(
            &dir.join(s32).join("nat.dll"),
            &with_section(false, b'1')[..0x300],
        );
        let mended = mend_wine_files(Some(&before), &dir, "win64", &lib).unwrap();
        assert_eq!(mended, vec![format!("{s32}/cut.dll")]);
        assert_eq!(
            std::fs::read(dir.join(s32).join("cut.dll")).unwrap(),
            with_section(true, b'2')
        );
        assert_eq!(
            std::fs::read(dir.join(s32).join("tiny.dll")).unwrap(),
            b"mine"
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn mend_wine_files_repairs_short_and_missing_and_respects_arch() {
        let t = tmpdir("mend");
        let lib = engine_with_progs(&t.join("e"), b"v2");
        put(
            &lib.join("aarch64-windows/shared.dll"),
            &builtin_with_machine(0xaa64, b"a64 shared"),
        );
        put(
            &lib.join("i386-windows/shared.dll"),
            &builtin_with_machine(0x14c, b"i386 shared"),
        );
        put(
            &lib.join("aarch64-windows/only64.dll"),
            &builtin_with_machine(0xaa64, b"a64 only"),
        );

        let before = base_with_progs(&t.join("before"), &lib, &engine_pe_id(&lib, None, 1));
        put(
            &before.join("drive_c/windows/extra/shared32.dll"),
            &builtin_with_machine(0x14c, b"old32"),
        );
        put(
            &before.join("drive_c/windows/extra/shared.dll"),
            &builtin_with_machine(0x14c, b"old i386"),
        );
        put(
            &before.join("drive_c/windows/extra64/shared.dll"),
            &builtin_with_machine(0xaa64, b"old a64"),
        );
        put(
            &before.join("drive_c/windows/extra/only64.dll"),
            &builtin_with_machine(0xaa64, b"old only64"),
        );
        let native_dll = native(&[b'N'; 0x80]);
        put(
            &before.join("drive_c/windows/system32/msvcp140.dll"),
            &native_dll,
        );

        let dir = t.join("now");
        crate::env::clone_tree(&before, &dir).unwrap();
        // Truncated system32 + program file, deleted syswow64 + program file + other-folder files.
        put(&dir.join("drive_c/windows/system32/ntdll.dll"), b"");
        std::fs::remove_file(dir.join("drive_c/windows/syswow64/ntdll.dll")).unwrap();
        put(
            &dir.join("drive_c/Program Files/Internet Explorer/iexplore.exe"),
            b"MZ",
        );
        std::fs::remove_file(
            dir.join("drive_c/Program Files (x86)/Windows Media Player/wmplayer.exe"),
        )
        .unwrap();
        std::fs::remove_file(dir.join("drive_c/windows/extra/shared.dll")).unwrap();
        put(&dir.join("drive_c/windows/extra64/shared.dll"), b"");
        put(&dir.join("drive_c/windows/extra/only64.dll"), b"");

        let mended = mend_wine_files(Some(&before), &dir, "win64", &lib).unwrap();
        assert!(!mended.is_empty());
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/ntdll.dll")).unwrap(),
            std::fs::read(lib.join("aarch64-windows/ntdll.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/syswow64/ntdll.dll")).unwrap(),
            std::fs::read(lib.join("i386-windows/ntdll.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/Program Files/Internet Explorer/iexplore.exe"))
                .unwrap(),
            std::fs::read(lib.join("aarch64-windows/iexplore.exe")).unwrap()
        );
        assert_eq!(
            std::fs::read(
                dir.join("drive_c/Program Files (x86)/Windows Media Player/wmplayer.exe")
            )
            .unwrap(),
            std::fs::read(lib.join("i386-windows/wmplayer.exe")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/extra/shared.dll")).unwrap(),
            std::fs::read(lib.join("i386-windows/shared.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/extra64/shared.dll")).unwrap(),
            std::fs::read(lib.join("aarch64-windows/shared.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/extra/only64.dll")).unwrap(),
            std::fs::read(lib.join("aarch64-windows/only64.dll")).unwrap()
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/system32/msvcp140.dll")).unwrap(),
            native_dll
        );

        // Without `before`: ambiguous other-folder file skipped, single-arch other-folder file mended.
        put(&dir.join("drive_c/windows/extra64/shared.dll"), b"");
        put(&dir.join("drive_c/windows/extra/only64.dll"), b"");
        mend_wine_files(None, &dir, "win64", &lib).unwrap();
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/extra64/shared.dll")).unwrap(),
            b""
        );
        assert_eq!(
            std::fs::read(dir.join("drive_c/windows/extra/only64.dll")).unwrap(),
            std::fs::read(lib.join("aarch64-windows/only64.dll")).unwrap()
        );
        std::fs::remove_dir_all(&t).unwrap();
    }

    #[test]
    fn update_only_touched_wine_refuses_files_under_vmmate_install() {
        let t = tmpdir("only-wine-vmm");
        let lib = engine_with_progs(&t.join("e1"), b"v1");
        let before = base_with_progs(&t.join("b"), &lib, &engine_pe_id(&lib, None, 1));
        let now = t.join("now");
        crate::env::clone_tree(&before, &now).unwrap();

        // controller scratch under drive_c/vmmate/io is skipped by UserFiles, and a truncated
        // Wine builtin program file is allowed
        put(&now.join("drive_c/vmmate/io/msg.json"), b"{}");
        put(
            &now.join("drive_c/Program Files/Internet Explorer/iexplore.exe"),
            b"",
        );
        assert!(update_only_touched_wine(&before, &now, "win64", &lib));

        // a file added below drive_c/vmmate/install holds user-installed content -> false
        let installed = now.join("drive_c/vmmate/install/app.exe");
        put(&installed, &native(b"installed"));
        assert!(!update_only_touched_wine(&before, &now, "win64", &lib));
        std::fs::remove_file(&installed).unwrap();

        // drive_c/vmmate/staged is guarded too
        put(
            &now.join("drive_c/vmmate/staged/slot/setup.exe"),
            &native(b"staged"),
        );
        assert!(!update_only_touched_wine(&before, &now, "win64", &lib));

        std::fs::remove_dir_all(&t).unwrap();
    }
}
