//! Environments: copy-on-write clones of a quiesced base bottle, plus link hygiene.
//!
//! One `clonefile(2)` call clones the whole directory tree (0.16 s for a ~1,200-file
//! base prefix). Hygiene then removes every symlink that leaves
//! the clone (z:, y:, shell folders, volume links), re-pointing `z:` at the
//! engine bundle only, because CrossOver launches its wrapper through `Z:`.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{Error, Result};

unsafe extern "C" {
    // <sys/clonefile.h>: clones files or whole directory trees on APFS.
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    fn fclonefileat(
        srcfd: libc::c_int,
        dst_dirfd: libc::c_int,
        dst: *const libc::c_char,
        flags: u32,
    ) -> libc::c_int;
}
const CLONE_NOFOLLOW: u32 = 0x0001;

/// Clone `src` to `dst` (which must not exist). Copy-on-write, metadata preserved.
pub fn clone_tree(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        return Err(Error::CloneFailed(format!(
            "{} already exists",
            dst.display()
        )));
    }
    let s = CString::new(src.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in source path".into()))?;
    let d = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in destination path".into()))?;
    // SAFETY: both pointers are valid NUL-terminated C strings that outlive the call;
    // clonefile does not retain them.
    let rc = unsafe { clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
    if rc != 0 {
        let e = std::io::Error::last_os_error();
        let why = if e.raw_os_error() == Some(libc::EXDEV) {
            " (they are on different volumes: a base and its clones share one; vmmate base-move moves a base)"
        } else {
            ""
        };
        return Err(Error::CloneFailed(format!(
            "clonefile {} -> {}: {e}{why}",
            src.display(),
            dst.display(),
        )));
    }
    Ok(())
}

/// Clone the file or folder open as `src` to `dst` (which must not exist), from the descriptor:
/// what is copied is what was opened and checked, whatever happens to its path meanwhile.
/// Links inside a folder are copied as links (hygiene removes those that leave).
///
/// A file or folder on another volume (the download and unpack caches on the external disk since
/// 2026-11-07), or on one that cannot clone (exFAT, HFS+), is streamed from the descriptor
/// instead (vmmate_fscopy: links never followed, built beside `dst` and renamed into place,
/// modes and times kept, at most `cap` bytes and never below `reserve` bytes free).
pub fn clone_fd(
    src: &std::os::fd::OwnedFd,
    dst: &Path,
    is_dir: bool,
    cap: u64,
    reserve: u64,
) -> Result<()> {
    use std::os::fd::{AsFd, AsRawFd};
    if std::fs::symlink_metadata(dst).is_ok() {
        return Err(Error::CloneFailed(format!(
            "{} already exists",
            dst.display()
        )));
    }
    let d = CString::new(dst.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in destination path".into()))?;
    let clone = |s: std::os::fd::BorrowedFd<'_>, _: &Path| {
        // SAFETY: s is an open descriptor, d a valid NUL-terminated string that outlives the call.
        if unsafe { fclonefileat(s.as_raw_fd(), libc::AT_FDCWD, d.as_ptr(), CLONE_NOFOLLOW) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    };
    match vmmate_fscopy::clone_or_copy(src.as_fd(), dst, is_dir, cap, reserve, clone) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => Err(Error::DiskQuota(format!(
            "{}: the source grew past {cap} bytes",
            dst.display()
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::StorageFull => {
            Err(Error::DiskQuota(format!("{}: {e}", dst.display())))
        }
        Err(e) => Err(Error::CloneFailed(format!(
            "clone -> {}: {}",
            dst.display(),
            e
        ))),
    }
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct HygieneReport {
    /// Relative paths of links removed or replaced, with their old targets.
    pub removed: Vec<(String, String)>,
    /// Shell-folder links replaced by empty real directories.
    pub replaced_with_dir: Vec<String>,
    /// `z:` re-pointed at the engine bundle.
    pub z_drive: Option<String>,
}

/// Remove every symlink under `root` whose target resolves outside `root`, except `z:` at
/// `z_target` and the host font links of `winfonts::host_link_ok`.
///
/// This guards the controller's own operations on the environment (its copies, deletes, snapshots
/// and the files it reads back), not the sandbox boundary: native code in the environment can make
/// host system calls, and the sandbox profile is what confines it.
/// `dosdevices/z:` is re-created pointing at `z_target` (if given); links under
/// `drive_c/users` become empty directories so apps still find their shell folders.
pub fn sanitize(root: &Path, z_target: Option<&Path>) -> Result<HygieneReport> {
    sanitize_with(root, z_target, None)
}

/// What [`sanitize_incremental`] knows of an environment's directories from its last walk: per
/// directory its device, inode and status-change time (ctime), and its subdirectories. A symlink can only
/// appear, change or go by adding or removing an entry, which updates the directory's ctime, and
/// ctime cannot be set back by a process (unlike mtime, which `utimes` can). A directory whose
/// inode and ctime are unchanged needs no new listing.
#[derive(Debug, Default)]
pub struct SanitizeCache {
    root: PathBuf,
    dirs: HashMap<PathBuf, DirStamp>,
}

#[derive(Debug, Clone)]
struct DirStamp {
    id: (u64, u64, i128),
    subdirs: Vec<PathBuf>,
    /// the links kept in it: checked again at every walk, since where a link leads can change
    /// with other links on its way (a chain), not only with its own directory
    links: Vec<PathBuf>,
}

impl SanitizeCache {
    /// How many directories the cache knows: those the last walk saw unchanged during their
    /// listing (a directory that changed while it was listed is not kept, so the next walk lists
    /// it again).
    pub fn len(&self) -> usize {
        self.dirs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.dirs.is_empty()
    }
}

/// [`sanitize`], listing only the directories that changed since the walk recorded in `cache` (a
/// `stat` per directory instead of an `lstat` per entry). The first walk of a root, or a cache of
/// another root, lists everything.
pub fn sanitize_incremental(
    root: &Path,
    z_target: Option<&Path>,
    cache: &mut SanitizeCache,
) -> Result<HygieneReport> {
    if cache.root != root {
        *cache = SanitizeCache {
            root: root.to_path_buf(),
            dirs: HashMap::new(),
        };
    }
    sanitize_with(root, z_target, Some(cache))
}

/// A directory's identity for the cache: device, inode, ctime (ns).
fn dir_stamp(meta: &std::fs::Metadata) -> (u64, u64, i128) {
    (
        meta.dev(),
        meta.ino(),
        meta.ctime() as i128 * 1_000_000_000 + meta.ctime_nsec() as i128,
    )
}

fn stamp_of(dir: &Path) -> Result<(u64, u64, i128)> {
    std::fs::symlink_metadata(dir)
        .map_err(|e| Error::io_path("lstat", dir, e))
        .map(|m| dir_stamp(&m))
}

fn sanitize_with(
    root: &Path,
    z_target: Option<&Path>,
    mut cache: Option<&mut SanitizeCache>,
) -> Result<HygieneReport> {
    // the canonical root: `..` climbs from it are what the kernel does (a symlinked parent of the
    // environment, e.g. ~/.vmmate, would make a lexical climb and the kernel's differ). A
    // consequence: an absolute link spelled through such a parent (~/.vmmate/... when ~/.vmmate
    // is a link to ~/.vmmate) does not start with the canonical root and is removed.
    let canonical =
        std::fs::canonicalize(root).map_err(|e| Error::io_path("canonicalize", root, e))?;
    let root = canonical.as_path();
    let mut report = HygieneReport::default();
    let mut stack = vec![root.to_path_buf()];
    let mut seen: HashMap<PathBuf, DirStamp> = HashMap::new();
    let keep = cache.is_some();
    // the last walk's entries are moved out as they are used (no copies); a walk that fails
    // midway leaves the cache empty, so the next one is a full walk
    let mut old = cache
        .as_deref_mut()
        .map(|c| std::mem::take(&mut c.dirs))
        .unwrap_or_default();
    while let Some(dir) = stack.pop() {
        // the stamp before the listing: a change made during it shows at the next walk
        let stamp = stamp_of(&dir)?;
        if let Some(o) = old.remove(&dir).filter(|o| o.id == stamp) {
            stack.extend(o.subdirs.iter().cloned());
            let n = o.links.len();
            let mut links = Vec::with_capacity(n);
            for l in o.links {
                if check_link(root, z_target, &l, &mut report)? {
                    links.push(l);
                }
            }
            // a removal changed the directory: the next walk lists it
            if links.len() == n || stamp_of(&dir).ok() == Some(stamp) {
                seen.insert(
                    dir,
                    DirStamp {
                        id: stamp,
                        subdirs: o.subdirs,
                        links,
                    },
                );
            }
            continue;
        }
        let mut subdirs = Vec::new();
        let mut links = Vec::new();
        let entries = std::fs::read_dir(&dir).map_err(|e| Error::io_path("read_dir", &dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| Error::io_path("read_dir entry", &dir, e))?;
            let path = entry.path();
            // the entry's type from the listing itself (d_type: no lstat per entry; std falls
            // back to lstat where a file system does not report it). As with an lstat after the
            // listing, a change made since shows at the next walk (the directory's ctime).
            let meta = entry
                .file_type()
                .map_err(|e| Error::io_path("lstat", &path, e))?;
            if meta.is_symlink() {
                if check_link(root, z_target, &path, &mut report)? {
                    links.push(path);
                }
            } else if meta.is_dir() {
                subdirs.push(path.clone());
                stack.push(path);
            }
        }
        // kept only when nothing changed it during the listing (this walk's own removals
        // included): otherwise the next walk lists it again
        if keep && stamp_of(&dir).ok() == Some(stamp) {
            seen.insert(
                dir,
                DirStamp {
                    id: stamp,
                    subdirs,
                    links,
                },
            );
        }
    }
    if let Some(c) = cache {
        // directories gone since are dropped with the old map
        c.dirs = seen;
    }
    // A bottle without z: cannot launch under CrossOver; create it if missing.
    if let Some(z) = z_target {
        let zpath = root.join("dosdevices").join("z:");
        if report.z_drive.is_none()
            && std::fs::symlink_metadata(&zpath).is_err()
            && root.join("dosdevices").is_dir()
        {
            std::os::unix::fs::symlink(z, &zpath)
                .map_err(|e| Error::io_path("symlink", &zpath, e))?;
            report.z_drive = Some(z.to_string_lossy().into_owned());
        }
    }
    Ok(report)
}

/// One link of the walk: kept (true) when it stays inside `root` by the lexical rule and by the
/// kernel's resolution; otherwise removed (and `dosdevices/z:` re-pointed at `z_target`, a shell
/// folder under `drive_c/users` replaced by an empty directory). A link gone meanwhile is fine.
fn check_link(
    root: &Path,
    z_target: Option<&Path>,
    path: &Path,
    report: &mut HygieneReport,
) -> Result<bool> {
    let target = match std::fs::read_link(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io_path("readlink", path, e)),
    };
    if link_stays_inside(root, path.parent().unwrap_or(root), &target)
        && kernel_keeps_inside(root, path)
    {
        return Ok(true); // e.g. dosdevices/c: -> ../drive_c
    }
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned();
    // the sanctioned exit: z: already pointing at the engine's z: target stays
    if rel == "dosdevices/z:" && z_target == Some(target.as_path()) {
        return Ok(true);
    }
    // and a host font link: one Mac font file the HKLM Fonts keys already name, system-owned and
    // read-only, at its mirrored name under C:\windows\Fonts\host (winfonts.rs)
    if path
        .strip_prefix(root)
        .is_ok_and(|r| crate::winfonts::host_link_ok(r, &target))
    {
        return Ok(true);
    }
    std::fs::remove_file(path).map_err(|e| Error::io_path("unlink", path, e))?;
    report
        .removed
        .push((rel.clone(), target.to_string_lossy().into_owned()));
    if rel == "dosdevices/z:" {
        if let Some(z) = z_target {
            std::os::unix::fs::symlink(z, path).map_err(|e| Error::io_path("symlink", path, e))?;
            report.z_drive = Some(z.to_string_lossy().into_owned());
        }
    } else if rel.starts_with("drive_c/users/") {
        std::fs::create_dir(path).map_err(|e| Error::io_path("mkdir", path, e))?;
        report.replaced_with_dir.push(rel);
    }
    Ok(false)
}

/// Whether the symlink target `target` of a link in the real directory `parent` stays inside
/// `root`. `Path::starts_with` compares components and does not resolve `..`, so a target is
/// accepted only in a form whose lexical resolution is what the kernel does:
/// - an absolute target with no `..` component, starting with `root`;
/// - a relative target whose `..` components all come first (they climb `parent`'s real
///   directories, as the walk only descends real directories), then no `..`, ending inside
///   `root`.
///
/// A `..` after a normal component (`sub/../x`, `<root>/../etc`) is refused: when `sub` is itself a
/// link, the kernel resolves `..` from the link's target, not lexically.
pub(crate) fn link_stays_inside(root: &Path, parent: &Path, target: &Path) -> bool {
    let mut out = if target.is_absolute() {
        PathBuf::from("/")
    } else {
        parent.to_path_buf()
    };
    let mut leading = !target.is_absolute();
    for c in target.components() {
        match c {
            Component::ParentDir if leading => {
                // a climb never leaves the root (an over-climb that comes back down is refused)
                if !out.pop() || !out.starts_with(root) {
                    return false;
                }
            }
            Component::ParentDir => return false,
            Component::CurDir => {}
            Component::Normal(p) => {
                leading = false;
                out.push(p);
            }
            Component::RootDir => {}
            Component::Prefix(_) => return false,
        }
    }
    if !out.starts_with(root) {
        return false;
    }
    // through a drive link other than c: (z: points out of the tree on purpose, and serial ports
    // at devices): the kernel follows it out
    let mut rest = out
        .strip_prefix(root)
        .map(|r| r.components())
        .into_iter()
        .flatten();
    // the volume is case-insensitive (APFS): DOSDEVICES is dosdevices
    if matches!(rest.next(), Some(Component::Normal(d)) if d.eq_ignore_ascii_case("dosdevices"))
        && let Some(Component::Normal(drive)) = rest.next()
        && !drive.eq_ignore_ascii_case("c:")
    {
        return false;
    }
    true
}

/// The kernel as the oracle: a link that resolves (every link on the way followed, as the kernel
/// does) to a path outside `root` goes, whatever its text says (chains of in-tree links, a drive
/// link reached under another spelling).
///
/// A dangling or looping link can come alive later (the controller creates `dosdevices/z:` and
/// `comN`, a guest creates a directory on its way): outside `dosdevices` it goes (real prefixes
/// have none); in `dosdevices` (a drive letter of an absent volume) the lexical rule decides, which
/// already refuses any path through another drive link. Any other error removes the link.
fn kernel_keeps_inside(root: &Path, link: &Path) -> bool {
    match std::fs::canonicalize(link) {
        Ok(r) => r.starts_with(root),
        Err(e)
            if e.kind() == std::io::ErrorKind::NotFound
                || e.raw_os_error() == Some(libc::ELOOP) =>
        {
            link.parent() == Some(root.join("dosdevices").as_path())
        }
        Err(_) => false,
    }
}

/// Refuses `p` (inside `root`) when a component between `root` and `p`'s last one is a symbolic
/// link: an operation on `p` would follow it, wherever it leads. The last component itself may
/// be a link (a delete removes the link, a copy replaces it). Missing components end the check.
pub fn no_symlinks_in_parents(root: &Path, p: &Path) -> Result<()> {
    let rel = p.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!("{} is not inside {}", p.display(), root.display()))
    })?;
    let comps: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    for (i, c) in comps.iter().enumerate() {
        let Component::Normal(n) = c else {
            return Err(Error::PolicyViolation(format!(
                "{} has a {c:?} component",
                p.display()
            )));
        };
        cur.push(n);
        if i + 1 == comps.len() {
            break;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::PolicyViolation(format!(
                    "{} is a symbolic link: refusing to work through it",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io_path("lstat", &cur, e)),
        }
    }
    Ok(())
}

/// Whether `p` (inside `root`) is a regular file, reached without following any link the guest
/// could have made: every component is lstat'ed from `root` down. A link as the last component
/// or anything missing is `false`. A link on the way is refused, except one `allowed_link` names
/// (a permission grant's), and then only once: nothing below it may be a link either.
pub fn real_file_through(
    root: &Path,
    p: &Path,
    allowed_link: &dyn Fn(&Path) -> bool,
) -> Result<bool> {
    let rel = p.strip_prefix(root).map_err(|_| {
        Error::PolicyViolation(format!("{} is not inside {}", p.display(), root.display()))
    })?;
    let comps: Vec<_> = rel.components().collect();
    let mut cur = root.to_path_buf();
    let mut through_allowed = false;
    for (i, c) in comps.iter().enumerate() {
        let Component::Normal(n) = c else {
            return Err(Error::PolicyViolation(format!(
                "{} has a {c:?} component",
                p.display()
            )));
        };
        cur.push(n);
        let last = i + 1 == comps.len();
        let md = match std::fs::symlink_metadata(&cur) {
            Ok(m) => m,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ENOTDIR) =>
            {
                return Ok(false);
            }
            Err(e) => return Err(Error::io_path("lstat", &cur, e)),
        };
        if last {
            return Ok(md.is_file());
        }
        if md.file_type().is_symlink() {
            if through_allowed || !allowed_link(&cur) {
                return Err(Error::PolicyViolation(format!(
                    "{} is a symbolic link: refusing to work through it",
                    cur.display()
                )));
            }
            through_allowed = true;
        }
    }
    Ok(false)
}

#[cfg(test)]
thread_local! {
    /// Runs between `safe_remove_under`'s path check and its removal (the race a test plays).
    static REMOVE_RACE: std::cell::Cell<Option<fn()>> = const { std::cell::Cell::new(None) };
}

/// Removes `root/rel` (a directory tree, a file or a link: never what a link points to), refusing
/// a path that passes through a symbolic link below `root`. A missing path is fine.
///
/// The removal itself goes by descriptor (fix-ctl, review P3): the parent is opened from `root`
/// one component at a time with `O_NOFOLLOW` (`guestfs::open_dir`) and the entry removed relative
/// to it (`guestfs::remove_tree_at`), so a component a surviving guest process swaps for a link
/// after the check is refused, never followed (a path-based `remove_dir_all` resolved it again).
pub fn safe_remove_under(root: &Path, rel: &str) -> Result<()> {
    let p = root.join(rel);
    no_symlinks_in_parents(root, &p)?;
    #[cfg(test)]
    if let Some(f) = REMOVE_RACE.with(|c| c.get()) {
        f();
    }
    let (Some(parent), Some(name)) = (p.parent(), p.file_name()) else {
        return Err(Error::InvalidArgument(format!(
            "{} has no parent",
            p.display()
        )));
    };
    let dir = match crate::guestfs::open_dir(root, parent) {
        Ok(d) => d,
        Err(Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    crate::guestfs::remove_tree_at(&dir, name, &p)
}

/// Wine's per-prefix server directory: `/private/tmp/.wine-<uid>/server-<dev>-<ino>`.
pub fn wine_server_dir(prefix: &Path) -> Result<PathBuf> {
    let m = std::fs::metadata(prefix).map_err(|e| Error::io_path("stat", prefix, e))?;
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    Ok(PathBuf::from(format!(
        "/private/tmp/.wine-{uid}/server-{:x}-{:x}",
        m.dev(),
        m.ino()
    )))
}

/// Make Wine's per-user server root `/private/tmp/.wine-<uid>` usable before a wineserver
/// starts: wineserver refuses to run ("has bad permissions") unless it is a directory owned by
/// this user with no group/other bits. After a reboot /tmp is empty and a tool with a looser
/// umask can recreate it 0755; VMMate repairs the mode of its own user's directory and
/// refuses anything else (a symlink, a file, another owner) instead of following it.
pub fn ensure_wine_tmp_root() -> Result<()> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    ensure_private_dir(Path::new(&format!("/private/tmp/.wine-{uid}")), uid)
}

/// An environment's wineserver directory (`wine_server_dir`), made (0700, ours) if missing:
/// the sandbox sweep asks a process's profile about it, which needs it to exist. It carries the
/// controller's mark (`srvdir::mark_owned`), so the start-up sweep can remove it once dead, also
/// after its environment is gone.
pub fn ensure_server_dir(prefix: &Path) -> Result<PathBuf> {
    ensure_wine_tmp_root()?;
    let sd = wine_server_dir(prefix)?;
    // SAFETY: getuid has no preconditions and cannot fail.
    ensure_private_dir(&sd, unsafe { libc::getuid() })?;
    crate::srvdir::mark_owned(&sd);
    Ok(sd)
}

pub(crate) fn ensure_private_dir(dir: &Path, uid: u32) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        // Created now, or by another launch in between: checked below either way.
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(Error::io_path("create", dir, e)),
    }
    // Checked and fixed through one descriptor opened without following a link: a guest can
    // replace its server dir, and a chmod by path would follow a link swapped in after the check.
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let c = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // SAFETY: c is a valid NUL-terminated path.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    let bad = || {
        Error::SandboxUnavailable(format!(
            "{} is not a directory owned by uid {uid}; remove it and retry",
            dir.display()
        ))
    };
    if fd < 0 {
        return Err(bad());
    }
    // SAFETY: fd was just opened and is owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let m = std::fs::File::from(fd.try_clone().map_err(|e| Error::io("dup", e))?)
        .metadata()
        .map_err(|e| Error::io_path("stat", dir, e))?;
    if !m.file_type().is_dir() || m.uid() != uid {
        return Err(bad());
    }
    if m.permissions().mode() & 0o7777 != 0o700 {
        // SAFETY: fd is an open directory of ours.
        if unsafe { libc::fchmod(fd.as_raw_fd(), 0o700) } != 0 {
            return Err(Error::io_path(
                "chmod 700",
                dir,
                std::io::Error::last_os_error(),
            ));
        }
    }
    Ok(())
}

/// An environment's own temp dir (`<env>/.vmmate-tmpdir`, 0700, ours, never a link): every
/// confined process's TMPDIR (policy.rs `child_env`: the lock dir's parent). Inside the
/// environment, so the profile needs no rule for it, and private to it: anything a process makes
/// in TMPDIR stays out of the user's shared `T/`. MPSGraph's LLVM temporaries
/// (`payload-XXXXXX.bin`) do not follow TMPDIR: they go to the Darwin user temp dir
/// `T/<suffix>/`, which policy.rs's profile opens for that name only (NGXPROBE3, 2026-11-27).
pub const ENV_TMP_DIR: &str = ".vmmate-tmpdir";

/// Directory holding CrossOver's `bottle-<dev>-<ino>.lock` of the environment at `env`:
/// `<env>/.vmmate-tmpdir/.wine-<uid>`, made (0700, ours, no link followed) before any
/// guest runs; a link a guest left in place of either is removed, never followed (the profile,
/// not this check, keeps a later swap inside the environment). Every spawn of this environment
/// gets the lock dir's parent as TMPDIR (`child_env`); the wineserver socket stays in
/// `/private/tmp/.wine-<uid>` ([`wine_server_dir`]), so `wineserver -k` is unchanged.
pub fn wine_lock_dir(env: &Path) -> Result<PathBuf> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let tmp = crate::policy::real_path(env).join(ENV_TMP_DIR);
    let lock = tmp.join(format!(".wine-{uid}"));
    for d in [&tmp, &lock] {
        if std::fs::symlink_metadata(d).is_ok_and(|m| m.file_type().is_symlink()) {
            std::fs::remove_file(d).map_err(|e| Error::io(d.display().to_string(), e))?;
        }
        ensure_private_dir(d, uid)?;
    }
    Ok(lock)
}

/// True while a wineserver exists for this prefix: another process holds the lock of its server
/// directory, which a wineserver takes before it listens and keeps until it has exited (its
/// registry written). Nothing is sent to the server: a refused connection proves nothing, since
/// macOS also refuses while the server's queue (5 long) is full.
///
/// Without a usable lock file (`/tmp` cleaned, a program replaced it) a server that answers
/// counts. A stale socket file left by a crash does not, nor a link put in its place.
pub fn prefix_is_running(prefix: &Path) -> bool {
    let Ok(dir) = wine_server_dir(prefix) else {
        return false;
    };
    match crate::srvdir::server_lock(&dir.join("lock")) {
        Some(true) => true,
        // no lock was ever seen on it: no server, unless one answers
        Some(false) => connect_server(&dir).is_ok(),
        None => answers_within(&dir, BUSY_SERVER_WAIT, || true),
    }
}

/// True once the prefix's wineserver takes a connection, so a client started now joins it. A
/// server that exists but refuses (its queue is full, or it is shutting down and a client would
/// start a new one) is asked again for up to [`BUSY_SERVER_WAIT`].
pub fn server_answers(prefix: &Path) -> bool {
    wine_server_dir(prefix).is_ok_and(|dir| {
        answers_within(&dir, BUSY_SERVER_WAIT, || {
            crate::srvdir::server_lock(&dir.join("lock")) != Some(false)
        })
    })
}

/// How long a server that exists and refuses connections is asked again.
pub(crate) const BUSY_SERVER_WAIT: Duration = Duration::from_secs(1);

fn connect_server(dir: &Path) -> std::io::Result<()> {
    let s = dir.join("socket");
    if !std::fs::symlink_metadata(&s)?.file_type().is_socket() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    UnixStream::connect(&s).map(|_| ())
}

fn answers_within(dir: &Path, wait: Duration, exists: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        match connect_server(dir) {
            Ok(()) => return true,
            Err(e) if e.kind() != std::io::ErrorKind::ConnectionRefused => return false,
            Err(_) if !exists() || Instant::now() >= deadline => return false,
            Err(_) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// Random lowercase hex id (8 bytes from the kernel CSPRNG).
pub fn new_id() -> String {
    let mut b = [0u8; 8];
    // SAFETY: b is a valid 8-byte buffer; arc4random_buf fills it and cannot fail.
    unsafe { libc::arc4random_buf(b.as_mut_ptr().cast(), b.len()) };
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn real_file_through_follows_only_the_allowed_link() {
        let base = std::env::temp_dir().join(format!("vmm-realfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("env");
        let out = base.join("out");
        std::fs::create_dir_all(root.join("drive_c/app")).unwrap();
        std::fs::create_dir_all(out.join("sub")).unwrap();
        std::fs::write(root.join("drive_c/app/a.exe"), b"MZ").unwrap();
        std::fs::write(out.join("a.exe"), b"MZ").unwrap();
        std::fs::write(out.join("sub/a.exe"), b"MZ").unwrap();
        symlink(&out, root.join("drive_c/link")).unwrap();
        symlink(out.join("a.exe"), root.join("drive_c/app/l.exe")).unwrap();
        symlink(out.join("sub"), out.join("inner")).unwrap();
        let none = |_: &Path| false;
        let grant = root.join("drive_c/link");
        let the_grant = |l: &Path| l == grant;
        let r = |p: &str, f: &dyn Fn(&Path) -> bool| real_file_through(&root, &root.join(p), f);

        assert!(r("drive_c/app/a.exe", &none).unwrap());
        assert!(!r("drive_c/app/none.exe", &none).unwrap());
        assert!(!r("drive_c/none/a.exe", &none).unwrap());
        assert!(!r("drive_c/app", &none).unwrap(), "a folder");
        assert!(!r("drive_c/app/a.exe/x", &none).unwrap(), "under a file");
        // a link as the last component is no file, whatever it points to
        assert!(!r("drive_c/app/l.exe", &none).unwrap());
        assert!(!r("drive_c/link", &the_grant).unwrap());
        // a link on the way is refused, unless it is the allowed one
        let e = r("drive_c/link/a.exe", &none).unwrap_err();
        assert_eq!(e.kind(), "policy_violation");
        assert!(r("drive_c/link/a.exe", &the_grant).unwrap());
        assert!(r("drive_c/link/sub/a.exe", &the_grant).unwrap());
        // nothing below the allowed link goes through another link
        let e = r("drive_c/link/inner/a.exe", &the_grant).unwrap_err();
        assert_eq!(e.kind(), "policy_violation");
        // outside the root, or climbing out of it
        assert!(real_file_through(&root, &out.join("a.exe"), &none).is_err());
        assert!(r("drive_c/../../out/a.exe", &none).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// The copy fallback (another volume) copies what the descriptor names, from its start,
    /// and never writes through a link at the destination.
    #[test]
    fn copy_fd_copies_from_the_descriptor() {
        let d = std::env::temp_dir().join(format!("vmm-copyfd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let src = d.join("src");
        let data: Vec<u8> = (0..3_000_000u32).map(|i| i as u8).collect();
        std::fs::write(&src, &data).unwrap();
        let f = std::fs::File::open(&src).unwrap();
        let fd = std::os::fd::OwnedFd::from(f);
        // the path changes after the open: the copy is still the opened file
        std::fs::rename(&src, d.join("moved")).unwrap();
        std::fs::write(&src, b"other").unwrap();
        use std::os::fd::AsFd;
        let copy_fd = |dst: &Path, cap| vmmate_fscopy::copy(fd.as_fd(), dst, false, cap, 0);
        copy_fd(&d.join("out"), u64::MAX).unwrap();
        assert_eq!(
            copy_fd(&d.join("out2"), 1000).unwrap_err().kind(),
            std::io::ErrorKind::FileTooLarge
        );
        assert_eq!(std::fs::read(d.join("out")).unwrap(), data);
        symlink(d.join("victim"), d.join("link")).unwrap();
        assert!(copy_fd(&d.join("link"), u64::MAX).is_err());
        assert!(!d.join("victim").exists());
        // clone_fd of a file clones the same object
        clone_fd(&fd, &d.join("clone"), false, u64::MAX, 0).unwrap();
        assert_eq!(std::fs::read(d.join("clone")).unwrap(), data);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn incremental_sanitize_lists_only_changed_directories_and_misses_nothing() {
        let root = tmpdir("sanitize-inc");
        fake_bottle(&root);
        for i in 0..20 {
            std::fs::create_dir_all(root.join(format!("drive_c/deep/a{i}/b/c"))).unwrap();
        }
        let mut cache = SanitizeCache::default();
        let full = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert!(!full.removed.is_empty(), "the first walk is a full one");
        assert!(cache.len() > 60);
        // nothing changed: nothing to remove
        let again = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert!(again.removed.is_empty());
        // a new outward link deep down is found; its directory's mtime set back does not hide it
        let deep = root.join("drive_c/deep/a7/b/c");
        let m = std::fs::metadata(&deep).unwrap();
        symlink("/etc", deep.join("escape")).unwrap();
        let t = libc::timespec {
            tv_sec: m.mtime(),
            tv_nsec: m.mtime_nsec(),
        };
        let c = CString::new(deep.as_os_str().as_bytes()).unwrap();
        // SAFETY: utimensat with a NUL-terminated path and two timespecs.
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), 0) };
        let found = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert_eq!(found.removed.len(), 1);
        assert!(found.removed[0].0.ends_with("drive_c/deep/a7/b/c/escape"));
        assert!(std::fs::symlink_metadata(deep.join("escape")).is_err());
        // a directory replaced by an outward link, and a removed directory
        std::fs::remove_dir_all(root.join("drive_c/deep/a3")).unwrap();
        symlink("/tmp", root.join("drive_c/deep/a3")).unwrap();
        std::fs::remove_dir_all(root.join("drive_c/deep/a4")).unwrap();
        let swapped = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert_eq!(swapped.removed.len(), 1);
        assert!(swapped.removed[0].0.ends_with("drive_c/deep/a3"));
        // a subtree moved in from outside the root, with an outward link deep inside
        let outside = tmpdir("sanitize-out");
        std::fs::create_dir_all(outside.join("m/n")).unwrap();
        symlink("/etc", outside.join("m/n/out")).unwrap();
        std::fs::rename(outside.join("m"), root.join("drive_c/deep/a9/b/m")).unwrap();
        let moved = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert_eq!(moved.removed.len(), 1);
        assert!(moved.removed[0].0.ends_with("drive_c/deep/a9/b/m/n/out"));
        // a directory swapped onto a cached path: a5 replaced by a6, which gained an outward link
        // after the last walk (its directory's mtime set back)
        let inner = root.join("drive_c/deep/a6/b/c");
        let m6 = std::fs::metadata(&inner).unwrap();
        symlink("/usr", inner.join("swapped")).unwrap();
        let t6 = libc::timespec {
            tv_sec: m6.mtime(),
            tv_nsec: m6.mtime_nsec(),
        };
        let c6 = CString::new(inner.as_os_str().as_bytes()).unwrap();
        // SAFETY: as above.
        unsafe { libc::utimensat(libc::AT_FDCWD, c6.as_ptr(), [t6, t6].as_ptr(), 0) };
        std::fs::remove_dir_all(root.join("drive_c/deep/a5")).unwrap();
        std::fs::rename(root.join("drive_c/deep/a6"), root.join("drive_c/deep/a5")).unwrap();
        let swap = sanitize_incremental(&root, None, &mut cache).unwrap();
        assert_eq!(swap.removed.len(), 1);
        assert!(swap.removed[0].0.ends_with("drive_c/deep/a5/b/c/swapped"));
        std::fs::remove_dir_all(&outside).unwrap();
        // a chain whose target changes elsewhere: chain -> hop/z:/etc stays inside while hop is a
        // real directory (with a z: directory in it); replacing hop with a link to dosdevices
        // makes the unchanged chain lead out through z: (the engine's z: target, kept)
        let zdir = tmpdir("sanitize-z");
        std::fs::create_dir_all(zdir.join("etc")).unwrap();
        let z = Some(zdir.as_path());
        std::fs::create_dir_all(root.join("drive_c/hop/z:/etc")).unwrap();
        std::fs::create_dir_all(root.join("drive_c/still")).unwrap();
        symlink("../hop/z:/etc", root.join("drive_c/still/chain")).unwrap();
        assert!(
            sanitize_incremental(&root, None, &mut cache)
                .unwrap()
                .removed
                .is_empty()
        );
        std::fs::remove_dir_all(root.join("drive_c/hop")).unwrap();
        symlink("../dosdevices", root.join("drive_c/hop")).unwrap();
        symlink(&zdir, root.join("dosdevices/z:")).unwrap();
        let chain = sanitize_incremental(&root, z, &mut cache).unwrap();
        let gone: Vec<&str> = chain.removed.iter().map(|(p, _)| p.as_str()).collect();
        assert!(
            gone.iter().any(|p| p.ends_with("drive_c/still/chain")),
            "{gone:?}"
        );
        assert!(
            std::fs::read_link(root.join("dosdevices/z:")).is_ok(),
            "z: kept"
        );
        // the incremental walk agrees with a full one
        assert!(sanitize(&root, z).unwrap().removed.is_empty());
        std::fs::remove_dir_all(&zdir).unwrap();
        // another root starts over
        let other = tmpdir("sanitize-inc2");
        fake_bottle(&other);
        let o = sanitize_incremental(&other, None, &mut cache).unwrap();
        assert!(!o.removed.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn dot_dot_cannot_take_a_link_out() {
        let root = tmpdir("dotdot");
        std::fs::create_dir_all(root.join("drive_c/a/b")).unwrap();
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        symlink(
            format!("{}/../../../etc", root.display()),
            root.join("drive_c/x"),
        )
        .unwrap();
        symlink(
            format!("{}/drive_c/../../..", root.display()),
            root.join("drive_c/home"),
        )
        .unwrap();
        symlink("../../../../../../etc", root.join("drive_c/a/b/rel")).unwrap();
        // a link inside the root, then `..` after it: the kernel resolves from the link's target
        symlink("/", root.join("drive_c/a/slash")).unwrap();
        symlink("slash/../etc", root.join("drive_c/a/through")).unwrap();
        // kept: `..` that stays inside, an absolute target inside
        symlink("../drive_c", root.join("dosdevices/c:")).unwrap();
        symlink("../../a", root.join("drive_c/a/b/up")).unwrap();
        symlink(root.join("drive_c/a"), root.join("drive_c/abs-in")).unwrap();
        let r = sanitize(&root, None).unwrap();
        let mut gone: Vec<&str> = r.removed.iter().map(|(p, _)| p.as_str()).collect();
        gone.sort();
        assert_eq!(
            gone,
            [
                "drive_c/a/b/rel",
                "drive_c/a/slash",
                "drive_c/a/through",
                "drive_c/home",
                "drive_c/x"
            ]
        );
        for kept in ["dosdevices/c:", "drive_c/a/b/up", "drive_c/abs-in"] {
            assert!(
                std::fs::symlink_metadata(root.join(kept)).is_ok(),
                "{kept} kept"
            );
        }
        assert!(outward_links(&root).is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_climb_through_a_symlinked_parent_cannot_leave() {
        // the environment reached through a link (as ~/.vmmate may be): lnk -> real/deep/store
        let b = tmpdir("overclimb");
        std::fs::create_dir_all(b.join("real/deep/store/e/drive_c")).unwrap();
        symlink(b.join("real/deep/store"), b.join("lnk")).unwrap();
        // a replica outside the real root, at the place a lexical climb would reach
        std::fs::create_dir_all(b.join("real/deep/lnk/e/x")).unwrap();
        let root = b.join("lnk/e");
        symlink("../../../lnk/e/x", root.join("drive_c/esc")).unwrap();
        // an over-climb that comes back down into the root is refused too
        symlink("../../e/drive_c", root.join("drive_c/back")).unwrap();
        let r = sanitize(&root, None).unwrap();
        let mut gone: Vec<&str> = r.removed.iter().map(|(p, _)| p.as_str()).collect();
        gone.sort();
        assert_eq!(gone, ["drive_c/back", "drive_c/esc"]);
        assert!(outward_links(&root).is_empty());
        std::fs::remove_dir_all(&b).unwrap();
    }

    #[test]
    fn links_through_a_drive_other_than_c_are_removed() {
        let root = tmpdir("viadrive");
        std::fs::create_dir_all(root.join("drive_c/vmmate")).unwrap();
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        symlink("../drive_c", root.join("dosdevices/c:")).unwrap();
        symlink("/", root.join("dosdevices/z:")).unwrap();
        // a guest-planted way out through z:, and a harmless one through c:
        symlink("../dosdevices/z:/etc", root.join("drive_c/out")).unwrap();
        symlink("../../dosdevices/Z:", root.join("drive_c/vmmate/io")).unwrap();
        symlink("../dosdevices/c:/vmmate", root.join("drive_c/in")).unwrap();
        let z = Path::new("/Applications");
        // a chain of in-tree links: each passes the lexical rule, the kernel follows them out
        symlink("../dosdevices", root.join("drive_c/a")).unwrap();
        symlink("a/z:/etc", root.join("drive_c/b")).unwrap();
        // the drive directory under another spelling (case-insensitive volume)
        symlink("../DOSDEVICES/z:/etc", root.join("drive_c/upper")).unwrap();
        // dangling: outside dosdevices it goes (it could come alive), a drive letter of an absent
        // volume inside the tree stays
        symlink("../later/x", root.join("drive_c/dangling")).unwrap();
        symlink("../drive_e", root.join("dosdevices/e:")).unwrap();
        // a loop outside dosdevices goes too
        symlink("loop2", root.join("drive_c/loop1")).unwrap();
        symlink("loop1", root.join("drive_c/loop2")).unwrap();
        let r = sanitize(&root, Some(z)).unwrap();
        let gone: std::collections::BTreeSet<&str> =
            r.removed.iter().map(|(p, _)| p.as_str()).collect();
        assert!(gone.contains("drive_c/dangling"), "dangling: {gone:?}");
        assert!(
            gone.contains("drive_c/loop1") && gone.contains("drive_c/loop2"),
            "loop: {gone:?}"
        );
        assert!(!gone.contains("dosdevices/e:"), "absent volume: {gone:?}");
        assert!(gone.contains("drive_c/b"), "the chain: {gone:?}");
        assert!(gone.contains("drive_c/upper"), "the case variant: {gone:?}");
        assert!(
            outward_links(&root)
                .iter()
                .all(|p| p.ends_with("dosdevices/z:")),
            "only the re-pointed z: leads out: {:?}",
            outward_links(&root)
        );
        assert!(
            gone.contains("drive_c/out") && gone.contains("drive_c/vmmate/io"),
            "{gone:?}"
        );
        assert!(std::fs::symlink_metadata(root.join("drive_c/in")).is_ok());
        // the only dangling link left is the absent volume's drive letter
        std::fs::remove_file(root.join("dosdevices/e:")).unwrap();
        assert_eq!(dangling_links(&root), 0);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_link_made_before_its_in_tree_target_exists_is_removed() {
        // A guest's `mklink` to a target it has not created yet (an installer
        // linking ahead, a build tree) is dangling at the next walk and goes, although its text
        // stays inside drive_c; the same link with its target present stays
        let root = tmpdir("mklink-ahead");
        std::fs::create_dir_all(root.join("drive_c/app")).unwrap();
        symlink("data", root.join("drive_c/app/ahead")).unwrap();
        symlink("present", root.join("drive_c/app/kept")).unwrap();
        std::fs::create_dir(root.join("drive_c/app/present")).unwrap();
        let r = sanitize(&root, None).unwrap();
        let gone: Vec<&str> = r.removed.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(gone, ["drive_c/app/ahead"]);
        assert!(std::fs::symlink_metadata(root.join("drive_c/app/ahead")).is_err());
        assert!(std::fs::symlink_metadata(root.join("drive_c/app/kept")).is_ok());
        // created later, the target finds no link
        std::fs::create_dir(root.join("drive_c/app/data")).unwrap();
        assert!(std::fs::symlink_metadata(root.join("drive_c/app/ahead")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn deletes_and_copies_refuse_a_symlink_below_the_root() {
        let root = tmpdir("saferm");
        let outside = tmpdir("saferm-out");
        std::fs::create_dir_all(outside.join("io")).unwrap();
        std::fs::write(outside.join("io/keep"), b"x").unwrap();
        std::fs::create_dir_all(root.join("drive_c")).unwrap();
        symlink(&outside, root.join("drive_c/vmmate")).unwrap();
        assert!(safe_remove_under(&root, "drive_c/vmmate/io").is_err());
        assert!(outside.join("io/keep").exists(), "nothing outside deleted");
        assert!(no_symlinks_in_parents(&root, &root.join("drive_c/vmmate/x.dll")).is_err());
        // the link itself as the last component is removed, not followed
        assert!(safe_remove_under(&root, "drive_c/vmmate").is_ok());
        assert!(outside.join("io/keep").exists());
        assert!(std::fs::symlink_metadata(root.join("drive_c/vmmate")).is_err());
        // real directories are removed; missing ones are fine
        std::fs::create_dir_all(root.join("drive_c/vmmate/io/sub")).unwrap();
        assert!(safe_remove_under(&root, "drive_c/vmmate/io").is_ok());
        assert!(!root.join("drive_c/vmmate/io").exists());
        assert!(safe_remove_under(&root, "drive_c/none/at/all").is_ok());
        assert!(no_symlinks_in_parents(&root, Path::new("/elsewhere/x")).is_err());
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    /// fix-ctl (review P3): a component swapped for a link between the check and the removal is
    /// refused at the removal, never followed.
    #[test]
    fn a_link_swapped_in_after_the_check_is_not_followed() {
        thread_local! {
            static SWAP: std::cell::RefCell<Option<(PathBuf, PathBuf)>> =
                const { std::cell::RefCell::new(None) };
        }
        let root = tmpdir("saferm-race");
        let outside = tmpdir("saferm-race-out");
        std::fs::create_dir_all(outside.join("staged")).unwrap();
        std::fs::write(outside.join("staged/keep"), b"x").unwrap();
        std::fs::create_dir_all(root.join("drive_c/vmmate/staged")).unwrap();
        SWAP.with(|s| {
            *s.borrow_mut() = Some((root.join("drive_c/vmmate"), outside.clone()));
        });
        fn swap() {
            SWAP.with(|s| {
                let (dir, outside) = s.borrow().clone().unwrap();
                std::fs::rename(&dir, dir.with_extension("old")).unwrap();
                symlink(&outside, &dir).unwrap();
            });
        }
        REMOVE_RACE.with(|c| c.set(Some(swap)));
        let r = safe_remove_under(&root, "drive_c/vmmate/staged");
        REMOVE_RACE.with(|c| c.set(None));
        assert!(r.is_err(), "the swapped-in link is refused");
        assert!(
            outside.join("staged/keep").exists(),
            "nothing outside the environment is deleted"
        );
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&outside).unwrap();
    }

    #[test]
    fn link_targets_resolve_as_the_kernel_would() {
        let root = Path::new("/envs/e");
        let parent = Path::new("/envs/e/drive_c/a");
        assert!(link_stays_inside(root, parent, Path::new("../b")));
        assert!(link_stays_inside(root, parent, Path::new("./b/./c")));
        assert!(link_stays_inside(
            root,
            parent,
            Path::new("/envs/e/drive_c")
        ));
        assert!(!link_stays_inside(root, parent, Path::new("../../../x")));
        assert!(!link_stays_inside(root, parent, Path::new("/envs/e/../f")));
        assert!(!link_stays_inside(root, parent, Path::new("b/../../c")));
        assert!(!link_stays_inside(root, parent, Path::new("/envs/ef")));
        assert!(!link_stays_inside(root, parent, Path::new("/etc")));
        // over-climb and back down; through a drive other than c:
        assert!(!link_stays_inside(
            root,
            parent,
            Path::new("../../../e/drive_c")
        ));
        assert!(!link_stays_inside(
            root,
            parent,
            Path::new("../../dosdevices/z:/etc")
        ));
        assert!(!link_stays_inside(
            root,
            parent,
            Path::new("/envs/e/dosdevices/d:")
        ));
        assert!(link_stays_inside(
            root,
            parent,
            Path::new("../../dosdevices/C:/x")
        ));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-{tag}-{}", new_id()));
        std::fs::create_dir_all(&d).unwrap();
        crate::policy::real_path(&d)
    }

    /// Typical bottle layout (E-2): 8 outward links, 1 inward.
    fn fake_bottle(root: &Path) {
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        std::fs::create_dir_all(root.join("drive_c/users/vmmate/Desktop")).unwrap();
        symlink("../drive_c", root.join("dosdevices/c:")).unwrap();
        symlink("/", root.join("dosdevices/z:")).unwrap();
        symlink("/Users/nobody", root.join("dosdevices/y:")).unwrap();
        symlink("/Volumes/Some Disk", root.join("dosdevices/d:")).unwrap();
        symlink("/dev/rdisk6s2", root.join("dosdevices/d::")).unwrap();
        for (n, t) in [
            ("Music", "/Users/nobody/Music"),
            ("Documents", "/Users/nobody/Documents"),
            ("Downloads", "/Users/nobody/Downloads"),
        ] {
            symlink(t, root.join("drive_c/users/vmmate").join(n)).unwrap();
        }
        symlink(
            "/Users/nobody/Desktop",
            root.join("drive_c/users/vmmate/Desktop/My Mac Desktop"),
        )
        .unwrap();
        // Relative link that climbs out of the clone: lexical resolution must catch it.
        symlink("../../../../etc", root.join("drive_c/users/vmmate/sneaky")).unwrap();
    }

    /// Links that the kernel resolves outside `root` (independent of the rule under test: each
    /// resolvable link is canonicalized and compared with the canonical root). Dangling and
    /// looping links are not outward by this measure; `dangling_links` counts them.
    fn outward_links(root: &Path) -> Vec<PathBuf> {
        let real_root = std::fs::canonicalize(root).unwrap();
        links_under(root)
            .into_iter()
            .filter(|p| std::fs::canonicalize(p).is_ok_and(|r| !r.starts_with(&real_root)))
            .collect()
    }

    fn dangling_links(root: &Path) -> usize {
        links_under(root)
            .into_iter()
            .filter(|p| std::fs::canonicalize(p).is_err())
            .count()
    }

    fn links_under(root: &Path) -> Vec<PathBuf> {
        let mut out = vec![];
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                let m = std::fs::symlink_metadata(&p).unwrap();
                if m.file_type().is_symlink() {
                    out.push(p);
                } else if m.is_dir() {
                    stack.push(p);
                }
            }
        }
        out
    }

    #[test]
    fn sanitize_removes_every_outward_link_and_keeps_c_drive() {
        let root = tmpdir("hyg");
        fake_bottle(&root);
        let r = sanitize(&root, None).unwrap();
        assert_eq!(r.removed.len(), 9, "{r:?}");
        assert!(outward_links(&root).is_empty());
        assert_eq!(
            std::fs::read_link(root.join("dosdevices/c:")).unwrap(),
            PathBuf::from("../drive_c")
        );
        assert!(root.join("drive_c/users/vmmate/Documents").is_dir());
        assert!(!root.join("drive_c/users/vmmate/Documents").is_symlink());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sanitize_points_z_at_engine_bundle_only() {
        let root = tmpdir("hygz");
        fake_bottle(&root);
        let r = sanitize(&root, Some(Path::new("/Applications/CrossOver.app"))).unwrap();
        assert_eq!(r.z_drive.as_deref(), Some("/Applications/CrossOver.app"));
        assert_eq!(
            std::fs::read_link(root.join("dosdevices/z:")).unwrap(),
            PathBuf::from("/Applications/CrossOver.app")
        );
        // Only the engine-bundle z: may leave the clone after hygiene.
        let left: Vec<_> = outward_links(&root);
        assert_eq!(left, vec![root.join("dosdevices/z:")]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sanitize_creates_missing_z_drive() {
        let root = tmpdir("hygnoz");
        std::fs::create_dir_all(root.join("dosdevices")).unwrap();
        let r = sanitize(&root, Some(Path::new("/Applications/CrossOver.app"))).unwrap();
        assert!(r.z_drive.is_some());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn clone_tree_copies_and_refuses_existing_destination() {
        let root = tmpdir("clone");
        let src = root.join("src");
        fake_bottle(&src);
        std::fs::write(src.join("drive_c/file.txt"), b"hello").unwrap();
        let dst = root.join("dst");
        clone_tree(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read(dst.join("drive_c/file.txt")).unwrap(),
            b"hello"
        );
        // Symlinks are cloned as links, not followed.
        assert!(dst.join("dosdevices/z:").is_symlink());
        assert!(matches!(clone_tree(&src, &dst), Err(Error::CloneFailed(_))));
        // Writing to the clone never changes the source.
        std::fs::write(dst.join("drive_c/file.txt"), b"changed").unwrap();
        assert_eq!(
            std::fs::read(src.join("drive_c/file.txt")).unwrap(),
            b"hello"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn wine_tmp_root_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = tmpdir("winetmp");
        // SAFETY: getuid has no preconditions and cannot fail
        let uid = unsafe { libc::getuid() };
        let d = base.join(".wine-x");
        ensure_private_dir(&d, uid).unwrap();
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o755)).unwrap();
        ensure_private_dir(&d, uid).unwrap();
        assert_eq!(
            std::fs::metadata(&d).unwrap().permissions().mode() & 0o7777,
            0o700
        );
        // A symlink is refused, never followed or chmod-ed.
        let l = base.join(".wine-link");
        symlink(&d, &l).unwrap();
        assert!(ensure_private_dir(&l, uid).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_full_connection_queue_never_makes_a_server_look_stopped() {
        use crate::srvdir::tests::{hold_lock, reap};
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixListener;

        let root = tmpdir("busy-server");
        let dir = ensure_server_dir(&root).unwrap();
        let (socket, lock) = (dir.join("socket"), dir.join("lock"));
        std::fs::write(&lock, b"").unwrap();
        let holder = hold_lock(&lock);
        let listener = UnixListener::bind(&socket).unwrap();
        // SAFETY: a listening socket of ours; the queue length a wineserver asks for.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 5) }, 0);
        let mut queued = Vec::new();
        let refused = loop {
            match UnixStream::connect(&socket) {
                Ok(c) => queued.push(c),
                Err(e) => break e.kind(),
            }
            assert!(queued.len() < 200, "the queue never fills");
        };
        assert_eq!(refused, std::io::ErrorKind::ConnectionRefused);

        // Sixteen at once: all running, none waits for the server.
        let t = Instant::now();
        std::thread::scope(|s| {
            let all: Vec<_> = (0..16)
                .map(|_| s.spawn(|| prefix_is_running(&root)))
                .collect();
            assert!(all.into_iter().all(|r| r.join().unwrap()));
        });
        assert!(t.elapsed() < BUSY_SERVER_WAIT, "{:?}", t.elapsed());

        // It answers once it takes connections again.
        std::thread::scope(|s| {
            let ask = s.spawn(|| server_answers(&root));
            std::thread::sleep(Duration::from_millis(50));
            listener.set_nonblocking(true).unwrap();
            while !ask.is_finished() {
                let _ = listener.accept();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(ask.join().unwrap());
        });

        // Shutting down: it no longer listens but still holds its lock (its files are not
        // free yet), and a client must not start a new one.
        drop(queued);
        drop(listener);
        std::fs::remove_file(&socket).unwrap();
        assert!(prefix_is_running(&root));
        assert!(!server_answers(&root));

        // Gone, with a stale socket file: neither.
        reap(holder);
        drop(UnixListener::bind(&socket).unwrap());
        assert!(!prefix_is_running(&root));
        assert!(!server_answers(&root));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn server_dir_matches_dev_and_inode_hex() {
        let root = tmpdir("srv");
        let m = std::fs::metadata(&root).unwrap();
        let d = wine_server_dir(&root).unwrap();
        assert!(
            d.to_string_lossy()
                .ends_with(&format!("server-{:x}-{:x}", m.dev(), m.ino()))
        );
        assert!(!prefix_is_running(&root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn lock_dir_is_private_to_the_environment() {
        use std::os::unix::fs::PermissionsExt;
        let env = tmpdir("lockdir");
        let d = wine_lock_dir(&env).unwrap();
        let real = crate::policy::real_path(&env);
        assert!(d.starts_with(real.join(ENV_TMP_DIR)), "{d:?}");
        // SAFETY: getuid has no preconditions and cannot fail
        let uid = unsafe { libc::getuid() };
        assert_eq!(d.file_name().unwrap(), format!(".wine-{uid}").as_str());
        for p in [d.parent().unwrap(), d.as_path()] {
            assert_eq!(
                std::fs::metadata(p).unwrap().permissions().mode() & 0o7777,
                0o700
            );
        }
        assert_eq!(wine_lock_dir(&env).unwrap(), d, "stable");
        // a guest-made link in its place is removed, never followed
        let outside = tmpdir("lockdir-outside");
        std::fs::remove_dir_all(real.join(ENV_TMP_DIR)).unwrap();
        symlink(&outside, real.join(ENV_TMP_DIR)).unwrap();
        assert_eq!(wine_lock_dir(&env).unwrap(), d);
        assert!(
            !std::fs::symlink_metadata(real.join(ENV_TMP_DIR))
                .unwrap()
                .is_symlink()
        );
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        // and at the inner .wine-<uid>
        std::fs::remove_dir(&d).unwrap();
        symlink(&outside, &d).unwrap();
        assert_eq!(wine_lock_dir(&env).unwrap(), d);
        assert!(!std::fs::symlink_metadata(&d).unwrap().is_symlink());
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        std::fs::remove_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(&env).unwrap();
    }

    #[test]
    fn ids_are_16_hex_and_unique() {
        let a = new_id();
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, new_id());
    }
}
