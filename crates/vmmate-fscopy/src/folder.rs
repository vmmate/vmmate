//! Inspecting and safely copying a Windows program's folder.
//!
//! - [`too_wide`] refuses system folders, the user's home and its broad folders, volume roots,
//!   and any folder overlapping VMMate's own data homes, using stat only.
//! - [`look`] walks a folder by descriptor without opening regular files or following links,
//!   checks whether the program has companion files beside it, and enforces Windows name and
//!   size/count/depth limits.
//! - [`copy_folder`] copies the folder into a new destination with the same walk and rules,
//!   cloning files when the volume supports it and streaming with `com.apple.quarantine` kept
//!   otherwise, removing only the destination on any error, stop, or mid-copy change.

use std::collections::HashSet;
use std::ffi::{CString, OsStr};
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Maximum skipped paths kept in [`Look::skipped`].
const SKIPPED_CAP: usize = 200;

/// Extensions of regular files beside a `.exe` that do not indicate companion program files.
const IGNORED_EXTS: &[&str] = &[
    "exe", "msi", "txt", "md", "pdf", "rtf", "html", "htm", "url", "webloc", "nfo", "log", "zip",
    "7z", "rar", "dmg", "pkg", "iso",
];

/// System paths that may never be copied as a program's folder; what is below them may.
const SYSTEM_EXACT: &[&str] = &[
    "/",
    "/users",
    "/users/shared",
    "/applications",
    "/private",
    "/private/tmp",
    "/private/var",
    "/private/var/folders",
    "/volumes",
];

/// System paths of which nothing is copied, at any depth.
const SYSTEM_TREES: &[&str] = &[
    "/system",
    "/library",
    "/opt",
    "/usr",
    "/bin",
    "/sbin",
    "/etc",
    "/private/etc",
];

/// Named folders directly under the user's home that may never be copied as a whole.
const USER_WIDE: &[&str] = &[
    "desktop",
    "documents",
    "downloads",
    "movies",
    "music",
    "pictures",
    "public",
    "applications",
    "library",
    "dropbox",
    "onedrive",
    "google drive",
];

/// Subfolders directly under cloud roots that are still too wide.
const CLOUD_WIDE: &[&str] = &["desktop", "documents", "downloads"];

/// Summary of a folder looked at by [`look`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Look {
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    /// Relative paths of links and non-file/non-folder entries skipped (at most 200 kept).
    pub skipped: Vec<String>,
    pub skipped_n: u64,
    /// Whether the folder has anything beside the program that looks like companion files.
    pub needs: bool,
    /// Whether the folder is clearly the program's own: a `.dll` lies beside it.
    pub own: bool,
}

/// Why [`look`] or [`copy_folder`] refused a folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    TooManyFiles,
    TooLarge,
    TooDeep,
    NotDownloaded,
    BadName(String),
    SameName(String),
    Unreadable(String),
    Changed,
    /// Minimum free bytes needed on the destination volume.
    NoSpace(u64),
    Failed(String),
}

/// Hard caps for [`look`] and [`copy_folder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Files, folders and skipped entries together.
    pub files: u64,
    pub bytes: u64,
    pub depth: usize,
}

pub const LIMITS: Limits = Limits {
    files: 100_000,
    bytes: 16 << 30,
    depth: 32,
};

fn stat_path(p: &Path) -> Option<libc::stat> {
    let c = super::cpath(p.as_os_str()).ok()?;
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is NUL-terminated, st is valid.
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st)
}

fn lstat_path(p: &Path) -> io::Result<libc::stat> {
    let c = super::cpath(p.as_os_str())?;
    // SAFETY: zeroed stat is a valid out buffer.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is NUL-terminated, st is valid.
    super::cvt(unsafe { libc::lstat(c.as_ptr(), &mut st) })?;
    Ok(st)
}

/// Normalize a canonical path: strip a leading `/System/Volumes/Data` (case-insensitively),
/// collapse separators, and ASCII-lowercase.
fn norm_path(p: &Path) -> PathBuf {
    let collapsed: PathBuf = p.components().collect();
    let lower = PathBuf::from(collapsed.to_string_lossy().to_ascii_lowercase());
    if let Ok(rest) = lower.strip_prefix("/system/volumes/data") {
        if rest.as_os_str().is_empty() {
            return PathBuf::from("/");
        }
        return Path::new("/").join(rest);
    }
    lower
}

/// True when `dir` may never be copied as a program's folder. All paths are canonical; uses
/// `stat` only (no directory listing).
pub fn too_wide(dir: &Path, user: &Path, vmmate: &[PathBuf]) -> bool {
    let Some(st) = stat_path(dir) else {
        return true;
    };
    if st.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return true;
    }

    let dir_norm = norm_path(dir);
    let user_norm = norm_path(user);
    if dir_norm.as_os_str().is_empty() || user_norm.as_os_str().is_empty() {
        return true;
    }

    if SYSTEM_EXACT.iter().any(|p| dir_norm == Path::new(p))
        || SYSTEM_TREES.iter().any(|p| dir_norm.starts_with(p))
    {
        return true;
    }
    // The system's own data, except the accounts' temporary folders.
    if dir_norm.starts_with("/private/var") && !dir_norm.starts_with("/private/var/folders") {
        return true;
    }
    // Another account's home folder and all of it. This account's under a spelling that doesn't
    // match counts as one too: refusing is the safe side.
    if dir_norm.starts_with("/users")
        && !dir_norm.starts_with(&user_norm)
        && !dir_norm.starts_with("/users/shared")
    {
        return true;
    }

    // A volume's top folder: parent is /Volumes, or st_dev differs from parent's.
    let Some(parent) = dir.parent() else {
        return true;
    };
    let parent_norm = norm_path(parent);
    if parent_norm.as_os_str().is_empty() || parent_norm == Path::new("/volumes") {
        return true;
    }
    let Some(pst) = stat_path(parent) else {
        return true;
    };
    if st.st_dev != pst.st_dev {
        return true;
    }

    // User home itself and every folder above it.
    if user_norm.starts_with(&dir_norm) {
        return true;
    }

    // Named folders directly below user home, and user/Library rules.
    if let Ok(rel) = dir_norm.strip_prefix(&user_norm) {
        let comps: Vec<&str> = rel
            .components()
            .filter_map(|c| c.as_os_str().to_str())
            .collect();
        if let Some(&first) = comps.first() {
            if comps.len() == 1 && USER_WIDE.contains(&first) {
                return true;
            }
            if first == "library" {
                let allowed_cloud = match comps.get(1).copied() {
                    Some("mobile documents")
                        if comps.get(2).copied() == Some("com~apple~clouddocs") =>
                    {
                        comps.len() >= 4 && !(comps.len() == 4 && CLOUD_WIDE.contains(&comps[3]))
                    }
                    Some("cloudstorage") => {
                        comps.len() >= 4 && !(comps.len() == 4 && CLOUD_WIDE.contains(&comps[3]))
                    }
                    _ => false,
                };
                if !allowed_cloud {
                    return true;
                }
            }
        }
    }

    // VMMate data homes: refuse dir == vm, dir inside vm, or dir containing vm.
    for vm in vmmate {
        let vm_norm = norm_path(vm);
        if !vm_norm.as_os_str().is_empty()
            && (dir_norm.starts_with(&vm_norm) || vm_norm.starts_with(&dir_norm))
        {
            return true;
        }
    }

    // Identity check (st_dev, st_ino) so alternate spellings cannot bypass path checks.
    let dir_id = (st.st_dev, st.st_ino);
    let same_id = |p: &Path| stat_path(p).is_some_and(|s| (s.st_dev, s.st_ino) == dir_id);

    for anc in user.ancestors() {
        if same_id(anc) {
            return true;
        }
    }
    for sub in [
        "Desktop",
        "Documents",
        "Downloads",
        "Movies",
        "Music",
        "Pictures",
        "Public",
        "Applications",
        "Library",
    ] {
        if same_id(&user.join(sub)) {
            return true;
        }
    }
    let vm_ids: Vec<_> = vmmate
        .iter()
        .filter_map(|vm| stat_path(vm).map(|s| (s.st_dev, s.st_ino)))
        .collect();
    for vm in vmmate {
        for anc in vm.ancestors() {
            if same_id(anc) {
                return true;
            }
        }
    }
    if !vm_ids.is_empty() {
        for anc in dir.ancestors() {
            if let Some(ast) = stat_path(anc)
                && vm_ids.contains(&(ast.st_dev, ast.st_ino))
            {
                return true;
            }
        }
    }

    false
}

#[cfg(target_vendor = "apple")]
fn is_dataless(st: &libc::stat) -> bool {
    const SF_DATALESS: u32 = 0x4000_0000;
    st.st_flags & SF_DATALESS != 0
}

#[cfg(not(target_vendor = "apple"))]
fn is_dataless(_st: &libc::stat) -> bool {
    false
}

fn silent_skip(name: &[u8]) -> bool {
    name == b".DS_Store" || name == b"Icon\r" || name.starts_with(b"._")
}

fn is_perm_err(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(c) if c == libc::EPERM || c == libc::EACCES)
}

fn is_changed_open_err(e: &io::Error) -> bool {
    if e.kind() == io::ErrorKind::NotFound || e.kind() == io::ErrorKind::Other {
        return true;
    }
    matches!(
        e.raw_os_error(),
        Some(c) if c == libc::ELOOP || c == libc::ENOTDIR || c == libc::EISDIR
    )
}

fn io_refusal(e: io::Error, rel: &str) -> Refusal {
    if is_perm_err(&e) {
        Refusal::Unreadable(rel.to_string())
    } else {
        Refusal::Failed(format!("{rel}: {e}"))
    }
}

fn dir_label(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dir.display().to_string())
}

fn join_rel(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn is_reserved_device(stem: &str) -> bool {
    let b = stem.as_bytes();
    match b.len() {
        3 => {
            b.eq_ignore_ascii_case(b"CON")
                || b.eq_ignore_ascii_case(b"PRN")
                || b.eq_ignore_ascii_case(b"AUX")
                || b.eq_ignore_ascii_case(b"NUL")
        }
        4 => {
            (b[..3].eq_ignore_ascii_case(b"COM") || b[..3].eq_ignore_ascii_case(b"LPT"))
                && (b'1'..=b'9').contains(&b[3])
        }
        _ => false,
    }
}

/// True when `raw` is a valid filename on Windows.
pub(crate) fn valid_windows_name(raw: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(raw) else {
        return false;
    };
    if s.is_empty() || s.encode_utf16().count() > 255 {
        return false;
    }
    if s.ends_with('.') || s.ends_with(' ') {
        return false;
    }
    for c in s.chars() {
        if (c as u32) < 0x20 || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            return false;
        }
    }
    let stem = s.split('.').next().unwrap_or(s).trim_end_matches(' ');
    !is_reserved_device(stem)
}

/// Check a folder's entry names for case-insensitive collisions (using `to_lowercase`).
/// Returns the first colliding name.
pub(crate) fn check_case_collisions<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> Option<&'a str> {
    let mut seen = HashSet::new();
    names
        .into_iter()
        .find(|name| !seen.insert(name.to_lowercase()))
}

fn ext_ascii_lower(name: &[u8]) -> Option<String> {
    Path::new(OsStr::from_bytes(name))
        .extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
}

fn open_root(dir: &Path) -> Result<(OwnedFd, libc::stat), Refusal> {
    let label = dir_label(dir);
    let lst = lstat_path(dir).map_err(|e| io_refusal(e, &label))?;
    if lst.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(Refusal::Failed(format!("{label} is not a folder")));
    }
    if is_dataless(&lst) {
        return Err(Refusal::NotDownloaded);
    }
    let cdir = super::cpath(dir.as_os_str()).map_err(|e| Refusal::Failed(e.to_string()))?;
    let fd = super::open_at(libc::AT_FDCWD, &cdir, libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(|e| io_refusal(e, &label))?;
    let fst = super::fstat(super::f_borrow(&fd)).map_err(|e| io_refusal(e, &label))?;
    if fst.st_mode & libc::S_IFMT != libc::S_IFDIR
        || fst.st_dev != lst.st_dev
        || fst.st_ino != lst.st_ino
    {
        return Err(Refusal::Changed);
    }
    if is_dataless(&fst) {
        return Err(Refusal::NotDownloaded);
    }
    Ok((fd, fst))
}

fn list_and_stat(
    dir_fd: BorrowedFd<'_>,
    rel_prefix: &str,
    dir_name: &str,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Vec<(CString, libc::stat)>>, Refusal> {
    if stop() {
        return Ok(None);
    }
    let list_fd = super::open_at(dir_fd.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)
        .map_err(|e| io_refusal(e, dir_name))?;
    let mut entries = super::read_dir(list_fd).map_err(|e| io_refusal(e, dir_name))?;
    entries.retain(|e| !silent_skip(e.to_bytes()));
    entries.sort_by(|a, b| a.to_bytes().cmp(b.to_bytes()));

    let mut out = Vec::with_capacity(entries.len());
    for entry in entries {
        if stop() {
            return Ok(None);
        }
        let rel = join_rel(rel_prefix, &String::from_utf8_lossy(entry.to_bytes()));
        // SAFETY: zeroed stat is a valid out buffer.
        let mut est: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: dir_fd open, entry NUL-terminated, est valid; links not followed.
        let rc = unsafe {
            libc::fstatat(
                dir_fd.as_raw_fd(),
                entry.as_ptr(),
                &mut est,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::NotFound {
                return Err(Refusal::Changed);
            }
            return Err(io_refusal(e, &rel));
        }
        out.push((entry, est));
    }
    Ok(Some(out))
}

/// Inspect `dir` beside `program` by descriptor, never opening regular files or following links.
/// Returns `Ok(None)` when `stop()` became true.
pub fn look(
    dir: &Path,
    program: &OsStr,
    limits: &Limits,
    stop: &dyn Fn() -> bool,
) -> Result<Option<Look>, Refusal> {
    if stop() {
        return Ok(None);
    }
    let label = dir_label(dir);
    let (root_fd, _) = open_root(dir)?;
    let Some(top) = list_and_stat(super::f_borrow(&root_fd), "", &label, stop)? else {
        return Ok(None);
    };

    // Top-level pass: decide `needs` and `own` before walking or checking names/limits.
    let mut needs = false;
    let mut own = false;
    for (entry, est) in &top {
        match est.st_mode & libc::S_IFMT {
            libc::S_IFDIR => {
                let raw = entry.to_bytes();
                needs |= !raw.starts_with(b".") && raw != b"__MACOSX";
            }
            libc::S_IFREG => {
                let raw = entry.to_bytes();
                let ext = ext_ascii_lower(raw);
                if ext.as_deref() == Some("dll") {
                    own = true;
                }
                if raw != program.as_bytes()
                    && !raw.starts_with(b".")
                    && raw != b"Icon\r"
                    && !raw.eq_ignore_ascii_case(b"desktop.ini")
                    && !raw.eq_ignore_ascii_case(b"thumbs.db")
                    && !ext.as_deref().is_some_and(|e| IGNORED_EXTS.contains(&e))
                {
                    needs = true;
                }
            }
            _ => {}
        }
    }
    if !needs {
        return Ok(Some(Look {
            files: 0,
            folders: 0,
            bytes: 0,
            skipped: Vec::new(),
            skipped_n: 0,
            needs: false,
            own,
        }));
    }

    if let Some(name) = dir.file_name()
        && !valid_windows_name(name.as_bytes())
    {
        return Err(Refusal::BadName(label));
    }

    let mut acc = Look {
        files: 0,
        folders: 0,
        bytes: 0,
        skipped: Vec::new(),
        skipped_n: 0,
        needs: true,
        own,
    };
    if !look_entries(
        super::f_borrow(&root_fd),
        "",
        &top,
        0,
        limits,
        stop,
        &mut acc,
    )? {
        return Ok(None);
    }
    Ok(Some(acc))
}

/// The kind of an entry; a folder where another volume is mounted counts as neither file nor
/// folder, so it is left out like a link.
fn kind_on(dev: libc::dev_t, st: &libc::stat) -> libc::mode_t {
    match st.st_mode & libc::S_IFMT {
        libc::S_IFDIR if st.st_dev != dev => 0,
        kind => kind,
    }
}

fn check_entries_meta(entries: &[(CString, libc::stat)], rel_prefix: &str) -> Result<(), Refusal> {
    let mut folder_names: Vec<&str> = Vec::with_capacity(entries.len());
    for (entry, est) in entries {
        let fmt = est.st_mode & libc::S_IFMT;
        if fmt != libc::S_IFREG && fmt != libc::S_IFDIR {
            continue;
        }
        if is_dataless(est) {
            return Err(Refusal::NotDownloaded);
        }
        let raw = entry.to_bytes();
        let rel = join_rel(rel_prefix, &String::from_utf8_lossy(raw));
        if !valid_windows_name(raw) {
            return Err(Refusal::BadName(rel));
        }
        // valid_windows_name already checked UTF-8.
        if let Ok(s) = std::str::from_utf8(raw) {
            folder_names.push(s);
        }
    }
    if let Some(dup) = check_case_collisions(folder_names) {
        return Err(Refusal::SameName(join_rel(rel_prefix, dup)));
    }
    Ok(())
}

fn look_entries(
    dir_fd: BorrowedFd<'_>,
    rel_prefix: &str,
    entries: &[(CString, libc::stat)],
    depth: usize,
    limits: &Limits,
    stop: &dyn Fn() -> bool,
    acc: &mut Look,
) -> Result<bool, Refusal> {
    if stop() {
        return Ok(false);
    }
    check_entries_meta(entries, rel_prefix)?;
    let dev = super::fstat(dir_fd)
        .map_err(|e| io_refusal(e, rel_prefix))?
        .st_dev;

    for (entry, est) in entries {
        if stop() {
            return Ok(false);
        }
        let rel = join_rel(rel_prefix, &String::from_utf8_lossy(entry.to_bytes()));
        if acc.files + acc.folders + acc.skipped_n >= limits.files {
            return Err(Refusal::TooManyFiles);
        }
        match kind_on(dev, est) {
            libc::S_IFREG => {
                acc.files += 1;
                let sz = u64::try_from(est.st_size).unwrap_or(0);
                acc.bytes = acc.bytes.saturating_add(sz);
                if acc.bytes > limits.bytes {
                    return Err(Refusal::TooLarge);
                }
            }
            libc::S_IFDIR => {
                acc.folders += 1;
                if depth >= limits.depth {
                    return Err(Refusal::TooDeep);
                }
                let child_fd =
                    super::open_child(dir_fd, entry, libc::O_RDONLY | libc::O_DIRECTORY, est)
                        .map_err(|e| {
                            if is_perm_err(&e) {
                                Refusal::Unreadable(rel.clone())
                            } else if is_changed_open_err(&e) {
                                Refusal::Changed
                            } else {
                                Refusal::Failed(format!("{rel}: {e}"))
                            }
                        })?;
                let Some(sub_entries) =
                    list_and_stat(super::f_borrow(&child_fd), &rel, &rel, stop)?
                else {
                    return Ok(false);
                };
                if !look_entries(
                    super::f_borrow(&child_fd),
                    &rel,
                    &sub_entries,
                    depth + 1,
                    limits,
                    stop,
                    acc,
                )? {
                    return Ok(false);
                }
            }
            _ => {
                acc.skipped_n = acc.skipped_n.saturating_add(1);
                if acc.skipped.len() < SKIPPED_CAP {
                    acc.skipped.push(rel);
                }
            }
        }
    }
    Ok(true)
}

struct CopyState<'a> {
    files: u64,
    folders: u64,
    bytes: u64,
    skipped_n: u64,
    budget: super::Budget,
    limits: &'a Limits,
    reserve: u64,
    stop: &'a dyn Fn() -> bool,
}

/// Copy `dir` into the new folder `dst` (must not exist, created mode `0700`) using the same
/// walk and rules as [`look`]. Returns `Ok(false)` if stopped. Any error, stop, or mismatch with
/// `agreed` removes only `dst` and leaves the source untouched.
pub fn copy_folder(
    dir: &Path,
    dst: &Path,
    agreed: &Look,
    limits: &Limits,
    reserve: u64,
    stop: &dyn Fn() -> bool,
) -> Result<bool, Refusal> {
    if stop() {
        return Ok(false);
    }
    let dst_name = dst
        .file_name()
        .ok_or_else(|| Refusal::Failed("destination has no name".into()))?;
    let dst_parent = match dst.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(Refusal::Failed(format!("{} already exists", dst.display())));
    }

    let label = dir_label(dir);
    let (src_fd, src_st) = open_root(dir)?;
    let dst_pfd = super::open_at(
        libc::AT_FDCWD,
        &super::cpath(dst_parent.as_os_str()).map_err(|e| Refusal::Failed(e.to_string()))?,
        libc::O_RDONLY | libc::O_DIRECTORY,
    )
    .map_err(|e| Refusal::Failed(format!("{}: {e}", dst_parent.display())))?;
    let dst_pst = super::fstat(super::f_borrow(&dst_pfd))
        .map_err(|e| Refusal::Failed(format!("{}: {e}", dst_parent.display())))?;

    // Cross-volume copy: check free space up front before creating destination.
    if src_st.st_dev != dst_pst.st_dev {
        // SAFETY: zeroed statvfs is a valid out buffer.
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: dst_pfd open, vfs valid.
        super::cvt(unsafe { libc::fstatvfs(dst_pfd.as_raw_fd(), &mut vfs) })
            .map_err(|e| Refusal::Failed(format!("statvfs: {e}")))?;
        let free = (vfs.f_bavail as u64).saturating_mul(vfs.f_frsize as u64);
        let needed = agreed.bytes.saturating_add(reserve);
        if free < needed {
            return Err(Refusal::NoSpace(needed));
        }
    }

    let c_dst_name = super::cpath(dst_name).map_err(|e| Refusal::Failed(e.to_string()))?;
    // SAFETY: dst_pfd open, c_dst_name NUL-terminated.
    super::cvt(unsafe { libc::mkdirat(dst_pfd.as_raw_fd(), c_dst_name.as_ptr(), 0o700) })
        .map_err(|e| Refusal::Failed(format!("{}: {e}", dst.display())))?;

    // From this point on, `dst` is ours and must be removed on any error or stop.
    let res = (|| -> Result<bool, Refusal> {
        let out_fd = super::open_at(
            dst_pfd.as_raw_fd(),
            &c_dst_name,
            libc::O_RDONLY | libc::O_DIRECTORY,
        )
        .map_err(|e| Refusal::Failed(format!("{}: {e}", dst.display())))?;
        let mut state = CopyState {
            files: 0,
            folders: 0,
            bytes: 0,
            skipped_n: 0,
            budget: super::Budget {
                cap: limits.bytes,
                reserve,
                copied: 0,
            },
            limits,
            reserve,
            stop,
        };
        let completed =
            copy_dir_entries(super::f_borrow(&src_fd), &out_fd, "", &label, 0, &mut state)?;
        if !completed {
            return Ok(false);
        }
        if state.files != agreed.files
            || state.folders != agreed.folders
            || state.bytes != agreed.bytes
            || state.skipped_n != agreed.skipped_n
        {
            return Err(Refusal::Changed);
        }
        Ok(true)
    })();

    if !matches!(res, Ok(true)) {
        let _ = super::remove_tree(&dst.to_path_buf());
    }
    res
}

fn copy_dir_entries(
    src_fd: BorrowedFd<'_>,
    out_fd: &OwnedFd,
    rel_prefix: &str,
    dir_name: &str,
    depth: usize,
    state: &mut CopyState<'_>,
) -> Result<bool, Refusal> {
    let Some(entries) = list_and_stat(src_fd, rel_prefix, dir_name, state.stop)? else {
        return Ok(false);
    };
    check_entries_meta(&entries, rel_prefix)?;
    let dev = super::fstat(src_fd)
        .map_err(|e| io_refusal(e, dir_name))?
        .st_dev;

    for (entry, est) in &entries {
        if (state.stop)() {
            return Ok(false);
        }
        let rel = join_rel(rel_prefix, &String::from_utf8_lossy(entry.to_bytes()));
        if state.files + state.folders + state.skipped_n >= state.limits.files {
            return Err(Refusal::TooManyFiles);
        }
        match kind_on(dev, est) {
            libc::S_IFREG => {
                state.files += 1;
                let f = super::open_child(src_fd, entry, libc::O_RDONLY | libc::O_NONBLOCK, est)
                    .map_err(|e| {
                        if is_perm_err(&e) {
                            Refusal::Unreadable(rel.clone())
                        } else if is_changed_open_err(&e) {
                            Refusal::Changed
                        } else {
                            Refusal::Failed(format!("{rel}: {e}"))
                        }
                    })?;
                let fst = super::fstat(super::f_borrow(&f)).map_err(|e| io_refusal(e, &rel))?;
                if fst.st_mode & libc::S_IFMT != libc::S_IFREG {
                    return Err(Refusal::Changed);
                }
                if is_dataless(&fst) {
                    return Err(Refusal::NotDownloaded);
                }

                let cloned = clone_file_if_supported(
                    super::f_borrow(&f),
                    out_fd,
                    entry,
                    &rel,
                    &fst,
                    state.reserve,
                )?;
                if cloned {
                    // SAFETY: zeroed stat is a valid out buffer.
                    let mut cst: libc::stat = unsafe { std::mem::zeroed() };
                    // SAFETY: out_fd open, entry NUL-terminated, cst valid.
                    super::cvt(unsafe {
                        libc::fstatat(
                            out_fd.as_raw_fd(),
                            entry.as_ptr(),
                            &mut cst,
                            libc::AT_SYMLINK_NOFOLLOW,
                        )
                    })
                    .map_err(|e| Refusal::Failed(format!("{rel}: {e}")))?;
                    let sz = u64::try_from(cst.st_size).unwrap_or(0);
                    state.bytes = state.bytes.saturating_add(sz);
                    state.budget.copied = state.bytes;
                } else {
                    let before = state.budget.copied;
                    super::copy_file(super::f_borrow(&f), out_fd, entry, &fst, &mut state.budget)
                        .map_err(|e| match e.kind() {
                        io::ErrorKind::FileTooLarge => Refusal::TooLarge,
                        io::ErrorKind::StorageFull => Refusal::NoSpace(
                            u64::try_from(fst.st_size)
                                .unwrap_or(0)
                                .saturating_add(state.reserve),
                        ),
                        _ if is_perm_err(&e) => Refusal::Unreadable(rel.clone()),
                        _ => Refusal::Failed(format!("{rel}: {e}")),
                    })?;
                    let wrote = state.budget.copied.saturating_sub(before);
                    state.bytes = state.bytes.saturating_add(wrote);
                    state.budget.copied = state.bytes;
                }
                if state.bytes > state.limits.bytes {
                    return Err(Refusal::TooLarge);
                }
            }
            libc::S_IFDIR => {
                state.folders += 1;
                if depth >= state.limits.depth {
                    return Err(Refusal::TooDeep);
                }
                let child_src =
                    super::open_child(src_fd, entry, libc::O_RDONLY | libc::O_DIRECTORY, est)
                        .map_err(|e| {
                            if is_perm_err(&e) {
                                Refusal::Unreadable(rel.clone())
                            } else if is_changed_open_err(&e) {
                                Refusal::Changed
                            } else {
                                Refusal::Failed(format!("{rel}: {e}"))
                            }
                        })?;
                // SAFETY: out_fd open, entry NUL-terminated.
                super::cvt(unsafe { libc::mkdirat(out_fd.as_raw_fd(), entry.as_ptr(), 0o700) })
                    .map_err(|e| Refusal::Failed(format!("{rel}: {e}")))?;
                let child_out = super::open_at(
                    out_fd.as_raw_fd(),
                    entry,
                    libc::O_RDONLY | libc::O_DIRECTORY,
                )
                .map_err(|e| Refusal::Failed(format!("{rel}: {e}")))?;
                let completed = copy_dir_entries(
                    super::f_borrow(&child_src),
                    &child_out,
                    &rel,
                    &rel,
                    depth + 1,
                    state,
                )?;
                if !completed {
                    return Ok(false);
                }
                // Keep owner rwx so cleanup and controller reads always work; never setuid/sticky.
                let mode = 0o700 | super::perm(est);
                // SAFETY: child_out open.
                super::cvt(unsafe { libc::fchmod(child_out.as_raw_fd(), mode) })
                    .map_err(|e| Refusal::Failed(format!("{rel}: {e}")))?;
                let _ = super::set_times(&child_out, est);
            }
            _ => {
                state.skipped_n = state.skipped_n.saturating_add(1);
            }
        }
    }
    Ok(true)
}

#[cfg(target_vendor = "apple")]
fn clone_file_if_supported(
    src: BorrowedFd<'_>,
    out_dir: &OwnedFd,
    name: &std::ffi::CStr,
    rel: &str,
    fst: &libc::stat,
    reserve: u64,
) -> Result<bool, Refusal> {
    // SAFETY: src and out_dir open, name NUL-terminated.
    let rc = unsafe { libc::fclonefileat(src.as_raw_fd(), out_dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc == 0 {
        unlock(out_dir, name).map_err(|e| Refusal::Failed(format!("{rel}: {e}")))?;
        return Ok(true);
    }
    let e = io::Error::last_os_error();
    if super::needs_copy(&e) {
        return Ok(false);
    }
    if e.raw_os_error() == Some(libc::ENOSPC) {
        return Err(Refusal::NoSpace(
            u64::try_from(fst.st_size)
                .unwrap_or(0)
                .saturating_add(reserve),
        ));
    }
    Err(io_refusal(e, rel))
}

/// A clone keeps the Finder's "Locked" mark (and append-only), which would keep Windows and the
/// removal of the copy from working.
#[cfg(target_vendor = "apple")]
fn unlock(out_dir: &OwnedFd, name: &std::ffi::CStr) -> io::Result<()> {
    let lock = libc::UF_IMMUTABLE | libc::UF_APPEND;
    let f = super::open_at(out_dir.as_raw_fd(), name, libc::O_RDONLY | libc::O_NONBLOCK)?;
    let flags = super::fstat(super::f_borrow(&f))?.st_flags;
    if flags & lock == 0 {
        return Ok(());
    }
    // SAFETY: f open.
    super::cvt(unsafe { libc::fchflags(f.as_raw_fd(), flags & !lock & 0xffff) })
}

#[cfg(not(target_vendor = "apple"))]
fn clone_file_if_supported(
    _src: BorrowedFd<'_>,
    _out_dir: &OwnedFd,
    _name: &std::ffi::CStr,
    _rel: &str,
    _fst: &libc::stat,
    _reserve: u64,
) -> Result<bool, Refusal> {
    Ok(false)
}

#[cfg(test)]
#[path = "folder_tests.rs"]
mod tests;
