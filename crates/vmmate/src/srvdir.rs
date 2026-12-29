//! Wine server directories left behind by servers that are gone.
//!
//! Every wineserver works in `/private/tmp/.wine-<uid>/server-<dev>-<ino>` (the prefix's device
//! and inode). The engine's server puts its shared files there (`vmmate-handles`,
//! `-registry`, `-ring`, `-views`, `-user`, `-user-rw`: patches 0040, 0046, 0049, 0065, 0077;
//! with `VMMATE_SRV_SHM=1`, CON3, the handle mirror, its doorbell and the views are shared memory
//! instead and leave no file),
//! 25-90 MB of allocated blocks per server, and removes the previous server's copies only when
//! the next server of the same prefix starts. An environment's prefix is a fresh clone (a new
//! inode) and is never started again once destroyed, so each environment left its directory
//! behind: 1,661 of them, 62 GiB, on the lane host on 2026-10-21.
//!
//! What removes them:
//! - `env_destroy` and `env_reset` remove the environment's own directory once its server is
//!   stopped, before the prefix itself goes (so its inode, and the directory's name, cannot be
//!   reused meanwhile); that directory is ours by its name alone (`discard`), also when its
//!   server left no engine file in it (rc6 QA F6: a 20 KB `lock`, `lo/`, `tmpmap-*` per
//!   destroyed environment);
//! - the controller marks every server directory it makes for an environment (`OWNER_MARK`), so
//!   one orphaned by a destroy that could not remove it (its server still running then, a
//!   controller killed meanwhile) is ours for the sweep too;
//! - the controller sweeps the root at start, in the background, for directories older than
//!   `SWEEP_MIN_AGE` (`VMMATE_SRVDIR_SWEEP=0` turns the sweep off).
//!
//! A directory is **live**, and never touched, when its `lock` file has a POSIX lock (Wine's
//! server holds one for its whole life, `server/request.c` `open_master_socket`; checked with
//! `F_GETLK`, which never takes a lock) or when any process of this user has its working
//! directory inside it (the server and its clients chdir there), or when any process of this user
//! has a file or a socket open in it (the environment host's egress proxy listens on
//! `vmmate-egress` there and can outlive the server). Open files and sockets are read from the
//! kernel's per-process descriptor records (`proc_pidinfo`/`proc_pidfdinfo`), which nobody
//! notices; only when that record cannot be read for some process is a socket tested by
//! connecting to it, and that connection is closed at once without sending anything. Only directories holding at
//! least one `vmmate-*` file are candidates: another Wine's (CrossOver's, a user's own) are
//! left alone even when dead. The removal takes the lock itself, checks for users once more and
//! renames the directory out of Wine's namespace before emptying it (see `remove_dead`).

use std::ffi::{CStr, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The background sweep's age margin: a directory modified more recently is left for the next
/// sweep (covers a server between creating its directory and taking its lock).
pub const SWEEP_MIN_AGE: Duration = Duration::from_secs(3600);

/// The switch that turns the start-up sweep off.
pub const ENV_SWEEP: &str = "VMMATE_SRVDIR_SWEEP";

/// `/private/tmp/.wine-<uid>`.
pub fn wine_tmp_root() -> PathBuf {
    // SAFETY: getuid has no preconditions and cannot fail.
    PathBuf::from(format!("/private/tmp/.wine-{}", unsafe { libc::getuid() }))
}

/// What a server directory is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Its server (or a client) is running: never touched.
    Live,
    /// Not a server directory of ours (name, type, owner, or no VMMate file in it).
    NotOurs,
    /// Dead, but modified within the age margin.
    Young,
    /// Dead and ours: may be removed.
    Dead,
}

/// `server-<hex>-<hex>`.
pub fn is_server_dir_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("server-") else {
        return false;
    };
    let mut parts = rest.split('-');
    let hex = |s: Option<&str>| {
        s.is_some_and(|s| {
            !s.is_empty() && s.len() <= 16 && s.bytes().all(|b| b.is_ascii_hexdigit())
        })
    };
    hex(parts.next()) && hex(parts.next()) && parts.next().is_none()
}

/// Open `name` under the directory `dfd` without following a link and without blocking (a FIFO
/// put in place of `lock` must not hang the controller), and only if it is a regular file.
/// `Err(true)`: missing; `Err(false)`: anything else (not regular, or an error).
fn open_regular(dfd: libc::c_int, name: &CStr, flags: libc::c_int) -> Result<OwnedFd, bool> {
    // SAFETY: dfd is an open directory (or AT_FDCWD); name is NUL-terminated.
    let fd = unsafe {
        libc::openat(
            dfd,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT));
    }
    // SAFETY: fd was just opened and is owned from here.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: st is plain data; fd is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open; `st` a local out-buffer
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0
        || st.st_mode & libc::S_IFMT != libc::S_IFREG
    {
        return Err(false);
    }
    Ok(fd)
}

/// True when another process holds a POSIX lock on `lock` (`F_GETLK`: reports a conflicting
/// lock without taking one; a lock of this process never counts, as POSIX defines it). A
/// missing file is no lock; anything that is not a regular file, and any failure, counts as
/// locked (the safe side: the directory is left alone).
pub fn lock_held(lock: &Path) -> bool {
    let _one = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    lock_held_unguarded(lock)
}

/// Whether another process holds the lock of a wineserver's `lock` file; None when there is no
/// such regular file. A failure to read it counts as held, as in [`lock_held`].
pub fn server_lock(lock: &Path) -> Option<bool> {
    let _one = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::symlink_metadata(lock)
        .is_ok_and(|m| m.file_type().is_file())
        .then(|| lock_held_unguarded(lock))
}

/// `lock_held` for a caller that holds `REMOVING`.
fn lock_held_unguarded(lock: &Path) -> bool {
    let Ok(c) = CString::new(lock.as_os_str().as_bytes()) else {
        return true;
    };
    let fd = match open_regular(libc::AT_FDCWD, &c, libc::O_RDONLY) {
        Ok(fd) => fd,
        Err(missing) => return !missing,
    };
    // SAFETY: flock is plain data; zeroed is a valid value.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: fd is open; fl is a valid, writable flock.
    let r = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETLK, &mut fl) };
    r != 0 || fl.l_type != libc::F_UNLCK as libc::c_short
}

/// What this user's processes have under a root: their working directories and the paths of
/// the files and sockets they hold open there. `complete` is false when some live process's
/// descriptor records could not be read (a sandboxed process can refuse them): what was read
/// still counts, and sockets are then also tested by connecting, the fallback.
#[derive(Debug, Default, Clone)]
pub struct Procs {
    pub cwds: Vec<PathBuf>,
    pub open: Vec<Vec<u8>>,
    pub complete: bool,
}

impl Procs {
    /// One snapshot of every process of this user, keeping the open paths under `root` (also
    /// when a record names it through the /tmp link).
    pub fn snapshot(root: &Path) -> Procs {
        Self::snapshot_of(root, own_pids())
    }

    /// The same, without this process, for `in_use` (`remove_dead`, `remove_leftover`):
    /// `remove_dead` re-checks with its own descriptor on the directory open, which would
    /// otherwise always count as a user (so no directory was ever removed: 4,140 left, 36 GB,
    /// 2026-10-27).
    fn snapshot_others(root: &Path) -> Procs {
        let me = std::process::id() as i32;
        Self::snapshot_of(root, own_pids().into_iter().filter(|&p| p != me).collect())
    }

    fn snapshot_of(root: &Path, pids: Vec<i32>) -> Procs {
        let cwds = pids
            .iter()
            .filter_map(|&p| crate::run::process_cwd(p))
            .collect();
        let pats = root_forms(root);
        let mut open = Vec::new();
        let mut complete = true;
        for &p in &pids {
            match open_paths(p, &pats) {
                Ok(mut v) => open.append(&mut v),
                // gone meanwhile, or a zombie (ESRCH): nothing of it is open any more
                Err(e) if e == libc::ESRCH || !pid_alive(p) => {}
                Err(_) => complete = false,
            }
        }
        Procs {
            cwds,
            open,
            complete,
        }
    }

    /// True when a process whose records were read holds a file or socket inside `dir`.
    fn holds_inside(&self, dir: &Path) -> bool {
        let forms = root_forms(dir);
        self.open.iter().any(|p| {
            forms
                .iter()
                .any(|r| p.starts_with(r) && (p.len() == r.len() || p[r.len()] == b'/'))
        })
    }
}

/// The process snapshot, taken only when a directory needs it (the cheap checks come first:
/// most directories are decided by their name, owner, lock, files or age).
pub struct LazyProcs {
    root: PathBuf,
    procs: Option<Procs>,
}

impl LazyProcs {
    pub fn new(root: &Path) -> LazyProcs {
        LazyProcs {
            root: root.to_path_buf(),
            procs: None,
        }
    }
    /// A fixed snapshot (tests).
    pub fn with(procs: Procs) -> LazyProcs {
        LazyProcs {
            root: PathBuf::new(),
            procs: Some(procs),
        }
    }
    fn get(&mut self) -> &Procs {
        let root = &self.root;
        self.procs.get_or_insert_with(|| Procs::snapshot(root))
    }
}

/// A path and, for one under /private, the same path through the /tmp (or /var) link.
fn root_forms(root: &Path) -> Vec<Vec<u8>> {
    let r = root.as_os_str().as_bytes().to_vec();
    let mut v = vec![r.clone()];
    if let Some(short) = r.strip_prefix(b"/private") {
        v.push(short.to_vec());
    }
    v
}

fn own_pids() -> Vec<i32> {
    const PROC_UID_ONLY: u32 = 4; // <libproc.h>
    let mut pids = vec![0i32; 16384];
    // SAFETY: getuid has no preconditions; pids is writable for its byte size.
    let n = unsafe {
        libc::proc_listpids(
            PROC_UID_ONLY,
            libc::getuid(),
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as libc::c_int,
        )
    };
    if n <= 0 {
        return vec![];
    }
    pids[..(n as usize / 4)]
        .iter()
        .copied()
        .filter(|&p| p > 0)
        .collect()
}

fn pid_alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    (unsafe { libc::kill(pid, 0) } == 0)
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// The paths under one of `roots` that a process holds open (vnodes, and bound or connected
/// Unix sockets) as its descriptor records name them; None if its records cannot be read (a
/// process without descriptors, a zombie, has an empty table).
fn open_paths(pid: i32, roots: &[Vec<u8>]) -> Result<Vec<Vec<u8>>, i32> {
    const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2; // <sys/proc_info.h>
    const PROC_PIDFDSOCKETINFO: libc::c_int = 3;
    const PROX_FDTYPE_SOCKET: libc::c_int = 2;
    let fdsz = std::mem::size_of::<libc::proc_fdinfo>();
    let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(256);
    loop {
        let cap = fds.capacity();
        // errno cleared first: 0 with no error is an empty table (a zombie), 0 with one a failure
        // SAFETY: __error returns this thread's errno slot.
        unsafe { *libc::__error() = 0 };
        // SAFETY: the buffer holds `cap` proc_fdinfo records; the kernel writes at most that many bytes.
        let n = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (cap * fdsz) as libc::c_int,
            )
        };
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if n < 0 || (n == 0 && err != 0) {
            return Err(err);
        }
        let got = n as usize / fdsz;
        if got < cap {
            // SAFETY: the kernel filled `got` records.
            unsafe { fds.set_len(got) };
            break;
        }
        fds.reserve(cap * 2);
    }
    let mut out = Vec::new();
    let mut buf = vec![0u8; 4096];
    for f in &fds {
        let flavor = match f.proc_fdtype as libc::c_int {
            libc::PROX_FDTYPE_VNODE => PROC_PIDFDVNODEPATHINFO,
            PROX_FDTYPE_SOCKET => PROC_PIDFDSOCKETINFO,
            _ => continue,
        };
        // SAFETY: buf is writable for its length.
        let n = unsafe {
            libc::proc_pidfdinfo(
                pid,
                f.proc_fd,
                flavor,
                buf.as_mut_ptr().cast(),
                buf.len() as libc::c_int,
            )
        };
        if n > 0 {
            collect_paths(&buf[..(n as usize).min(buf.len())], roots, &mut out);
        }
    }
    Ok(out)
}

/// Every NUL-terminated path under one of `roots` in a kernel record (the vnode path and a Unix
/// socket's addresses sit at fixed offsets there; searching avoids depending on the records'
/// private layouts). A root found inside a longer path (`/tmp/...` within `/private/tmp/...`)
/// is not counted twice.
fn collect_paths(rec: &[u8], roots: &[Vec<u8>], out: &mut Vec<Vec<u8>>) {
    for root in roots {
        if root.is_empty() {
            continue;
        }
        let mut i = 0;
        while i + root.len() <= rec.len() {
            let Some(at) = rec[i..]
                .windows(root.len())
                .position(|w| w == root.as_slice())
            else {
                break;
            };
            let start = i + at;
            let end = rec[start..]
                .iter()
                .position(|&b| b == 0)
                .map_or(rec.len(), |e| start + e);
            // (the byte before a socket path is sockaddr_un's sun_family, so only the "/private"
            // prefix marks a match as part of a longer path)
            let inside_private = start >= 8 && &rec[start - 8..start] == b"/private";
            if !inside_private {
                out.push(rec[start..end].to_vec());
            }
            i = end.max(start + 1);
        }
    }
}

/// The controller's mark in each server directory it makes for an environment
/// (`env::ensure_server_dir`): an environment's directory is ours even when its server exited
/// before writing any engine file (rc6 QA F6), so the sweep takes it once it is dead and old,
/// also after its environment is gone (its prefix deleted, its name no longer derivable).
pub const OWNER_MARK: &CStr = c"vmmate-env";

/// Put `OWNER_MARK` in `dir` (an empty file, made through a descriptor on `dir` opened without
/// following a link; never follows or truncates whatever a guest put under that name). Best
/// effort: without it only the sweep misses the directory, `env_destroy` still removes it.
pub fn mark_owned(dir: &Path) {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return;
    };
    // SAFETY: c is NUL-terminated.
    let dfd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return;
    }
    // SAFETY: dfd was just opened and is owned here.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    // SAFETY: openat relative to the opened directory; O_NOFOLLOW refuses a link, O_NONBLOCK a
    // FIFO without a reader, no O_TRUNC.
    let fd = unsafe {
        libc::openat(
            dfd.as_raw_fd(),
            OWNER_MARK.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd >= 0 {
        // SAFETY: fd was just opened here and is closed once.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
    }
}

/// A file only VMMate's engine leaves in a server directory: its shared files (`vmmate-*`),
/// and the server's and detached processes' stderr log (`wineserver.log`, engine patch 0086;
/// another Wine's server writes no file of that name). A server that exits cleanly leaves only
/// `lock`, `tmpmap-*` and that log: those directories were never removed (1,045 logs on the lane
/// host, 2026-10-26). Named mapping files (`tmpmap-*`) do not count: Wine servers with named
/// mapping files keep them by name too, so a directory holding only those may be another Wine's
/// and is left alone (inside one of ours they are removed with the rest).
fn is_engine_file(name: &[u8]) -> bool {
    name.starts_with(b"vmmate-") || name == SERVER_LOG.to_bytes()
}

/// The server directory's stderr log (engine patch 0086), opened O_APPEND and never truncated.
const SERVER_LOG: &CStr = c"wineserver.log";

/// Remove `dir`'s `wineserver.log` if it is a plain file larger than `over` bytes (0: any size),
/// through a descriptor on `dir` opened without following a link: the directory is writable to
/// the environment's guest, so the name may be a link, which is unlinked itself and never
/// followed, or a directory, which is left. Only the name goes: a server still writing keeps its
/// descriptor. True when it was removed.
pub fn drop_log(dir: &Path, over: u64) -> bool {
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: c is NUL-terminated.
    let dfd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return false;
    }
    // SAFETY: dfd was just opened and is owned here.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    let Some(st) = lstat_at(dfd.as_raw_fd(), SERVER_LOG) else {
        return false;
    };
    let kind = st.st_mode & libc::S_IFMT;
    let big = kind == libc::S_IFREG && st.st_size as u64 > over;
    // SAFETY: unlinkat relative to the opened directory; a link is removed, never followed.
    (big || kind == libc::S_IFLNK)
        && unsafe { libc::unlinkat(dfd.as_raw_fd(), SERVER_LOG.as_ptr(), 0) } == 0
}

/// Judge one directory (`dir` = root/name). The process snapshot is taken only for a directory
/// that the cheap checks leave as a candidate.
pub fn judge(dir: &Path, procs: &mut LazyProcs, min_age: Duration, now: SystemTime) -> Verdict {
    judge_as(dir, procs, min_age, now, false)
}

/// `judge`; with `own`, `dir` is known to be one of our environments' server directories (named
/// from its prefix's device and inode while that prefix exists, `env::wine_server_dir`), so it
/// needs no engine file to count as ours: a server that exits cleanly before writing any (rc6
/// QA F6) leaves only `lock`, `lo/` and `tmpmap-*`. Every liveness check still applies.
fn judge_as(
    dir: &Path,
    procs: &mut LazyProcs,
    min_age: Duration,
    now: SystemTime,
    own: bool,
) -> Verdict {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return Verdict::NotOurs;
    };
    if !is_server_dir_name(name) {
        return Verdict::NotOurs;
    }
    let Ok(m) = std::fs::symlink_metadata(dir) else {
        return Verdict::NotOurs;
    };
    // SAFETY: getuid has no preconditions and cannot fail.
    if !m.file_type().is_dir() || m.uid() != unsafe { libc::getuid() } {
        return Verdict::NotOurs;
    }
    if lock_held(&dir.join("lock")) {
        return Verdict::Live;
    }
    // (names and types only: a live `DirEntry` keeps the directory stream, an open descriptor
    // inside `dir`, which the snapshot below would count)
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Verdict::NotOurs;
    };
    let entries: Vec<(PathBuf, bool)> = rd
        .flatten()
        .map(|e| {
            use std::os::unix::fs::FileTypeExt;
            (e.path(), e.file_type().is_ok_and(|t| t.is_socket()))
        })
        .collect();
    if !own
        && !entries
            .iter()
            .any(|(p, _)| p.file_name().is_some_and(|n| is_engine_file(n.as_bytes())))
    {
        return Verdict::NotOurs;
    }
    let modified = m.modified().unwrap_or(now);
    if now.duration_since(modified).unwrap_or_default() < min_age {
        return Verdict::Young;
    }
    let procs = procs.get();
    if procs.cwds.iter().any(|c| c.starts_with(dir)) || procs.holds_inside(dir) {
        return Verdict::Live;
    }
    // only when a descriptor record could not be read: does a socket accept a connection?
    // (closed at once, nothing sent)
    let listening = !procs.complete
        && entries
            .iter()
            .any(|(p, socket)| *socket && std::os::unix::net::UnixStream::connect(p).is_ok());
    if listening {
        return Verdict::Live;
    }
    Verdict::Dead
}

/// The names in the directory `dfd` (a duplicate is read, `dfd` stays open), without `.`/`..`.
fn names_in(dfd: libc::c_int) -> Vec<CString> {
    // SAFETY: dup of an open descriptor; fdopendir takes ownership of the duplicate.
    let dup = unsafe { libc::dup(dfd) };
    if dup < 0 {
        return vec![];
    }
    // SAFETY: dup is an open directory descriptor.
    let d = unsafe { libc::fdopendir(dup) };
    if d.is_null() {
        // SAFETY: fdopendir failed, dup is still ours.
        unsafe { libc::close(dup) };
        return vec![];
    }
    let mut out = Vec::new();
    loop {
        // SAFETY: d is an open DIR stream.
        let e = unsafe { libc::readdir(d) };
        if e.is_null() {
            break;
        }
        // SAFETY: readdir returned a valid dirent with a NUL-terminated d_name.
        let name = unsafe { CStr::from_ptr((*e).d_name.as_ptr()) };
        if name.to_bytes() != b"." && name.to_bytes() != b".." {
            out.push(name.to_owned());
        }
    }
    // SAFETY: d is open; closing it closes dup.
    unsafe { libc::closedir(d) };
    out
}

fn lstat_at(dfd: libc::c_int, name: &CStr) -> Option<libc::stat> {
    // SAFETY: st is plain data; dfd/name are valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dfd` and `name` are valid (caller); `st` a local out-buffer
    (unsafe { libc::fstatat(dfd, name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } == 0)
        .then_some(st)
}

/// Processes of this user (other than this one) whose working directory, root or an open file is
/// the vnode `dir` itself, asked of the kernel in one call (`proc_listpidspath`, what `fuser`
/// uses; an exact match, not a subtree: see `in_use`).
fn users_of(dir: &Path) -> Option<usize> {
    unsafe extern "C" {
        fn proc_listpidspath(
            kind: u32,
            typeinfo: u32,
            path: *const libc::c_char,
            pathflags: u32,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    const PROC_UID_ONLY: u32 = 4; // <libproc.h>
    let c = CString::new(dir.as_os_str().as_bytes()).ok()?;
    let mut pids = vec![0i32; 4096];
    // SAFETY: c is NUL-terminated; pids is writable for its byte size.
    let n = unsafe {
        proc_listpidspath(
            PROC_UID_ONLY,
            libc::getuid(),
            c.as_ptr(),
            0,
            pids.as_mut_ptr().cast(),
            (pids.len() * 4) as libc::c_int,
        )
    };
    if n < 0 {
        return None;
    }
    let me = std::process::id() as i32;
    Some(
        pids[..(n as usize / 4).min(pids.len())]
            .iter()
            .filter(|&&p| p > 0 && p != me)
            .count(),
    )
}

/// One holder of a `lock` file descriptor at a time in this process (a removal's lock up to its
/// rename, a lock check): POSIX locks belong to the process, so
/// two threads (the sweep and an environment's trash thread) would both "hold" the same `lock`,
/// and a `close` of any descriptor of it in this process drops the lock. (The controller's
/// `run::server_lock_owner` also opens `lock` files, of live environments' servers, which are
/// never removed; a close there could only shorten a removal's microseconds of locking.)
static REMOVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Prefix of a server directory being removed (renamed out of Wine's namespace first).
const REMOVING_PREFIX: &str = ".vmmate-removing-";

/// Whether another process uses `dir` right now: a fresh snapshot without this process
/// (working directories, files and sockets open inside it) and the kernel's own vnode match on
/// the directory (`users_of`). Taken right before a removal, so a sweep's earlier snapshot
/// cannot be stale for it. This process's own users were seen by `judge`'s full snapshot.
fn in_use(dir: &Path) -> bool {
    let root = dir.parent().unwrap_or(dir);
    let procs = Procs::snapshot_others(root);
    procs.cwds.iter().any(|c| c.starts_with(dir))
        || procs.holds_inside(dir)
        || users_of(dir) != Some(0)
}

/// Remove a directory judged dead. Checked once more for other processes' users (`in_use`), then under our own
/// write lock on its `lock` (created if missing) it is renamed out of Wine's namespace
/// (`.vmmate-removing-*`) and the lock released at once: a wineserver starting for that prefix
/// from then on makes a new directory and never meets this one, and the lock is ours only for
/// the rename (a `wineserver -k` of that prefix signals the lock's owner). The contents then go
/// through descriptors, so no link is ever followed: files, fifos and sockets, the entries of
/// subdirectories one level down (the sandbox's loopback sockets, `lo/`), then the directories;
/// anything deeper leaves the directory in place. Returns the allocated bytes freed.
fn remove_dead(dir: &Path) -> u64 {
    let (Some(parent), Ok(c)) = (dir.parent(), CString::new(dir.as_os_str().as_bytes())) else {
        return 0;
    };
    // SAFETY: c is NUL-terminated.
    let dfd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return 0;
    }
    // SAFETY: dfd was just opened and is owned here.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    // users that appeared since the judgement (a client that chdir'd in, a fresh egress proxy),
    // before the lock is taken: the lock is held only around the rename
    if in_use(dir) {
        return 0;
    }
    // `REMOVING` from here on only: it guards this process's descriptors of `lock` files, and
    // `in_use`'s snapshot of every process opens none of them but can take seconds at load,
    // which every other lock check of the controller would wait out
    let _one = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    let lock_name = c"lock";
    let lock = match open_regular(dfd.as_raw_fd(), lock_name, libc::O_RDWR) {
        Ok(fd) => fd,
        Err(true) => {
            // no lock file (rare: engine servers leave theirs): make one, exclusively
            // SAFETY: openat relative to the opened directory; O_EXCL|O_NOFOLLOW.
            let fd = unsafe {
                libc::openat(
                    dfd.as_raw_fd(),
                    lock_name.as_ptr(),
                    libc::O_RDWR
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if fd < 0 {
                return 0;
            }
            // SAFETY: just opened.
            unsafe { OwnedFd::from_raw_fd(fd) }
        }
        Err(false) => return 0,
    };
    // SAFETY: flock is plain data.
    let mut fl: libc::flock = unsafe { std::mem::zeroed() };
    fl.l_type = libc::F_WRLCK as libc::c_short;
    fl.l_whence = libc::SEEK_SET as libc::c_short;
    // SAFETY: lock is open; F_SETLK never blocks.
    if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETLK, &fl) } != 0 {
        return 0; // a server has it
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let gone = parent.join(format!(
        "{REMOVING_PREFIX}{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // the name still names the directory we opened (not one swapped in since)
    if !same_inode(dfd.as_raw_fd(), dir) || std::fs::rename(dir, &gone).is_err() {
        return 0;
    }
    drop(lock);
    // no descriptor of a `lock` file of ours is left: the removal runs outside `REMOVING`
    drop(_one);
    // what was renamed must be the directory we hold (only this user can write the root)
    if !same_inode(dfd.as_raw_fd(), &gone) {
        return 0;
    }
    let freed = remove_contents(dfd.as_raw_fd());
    let _ = std::fs::remove_dir(&gone);
    freed
}

fn same_inode(fd: libc::c_int, path: &Path) -> bool {
    // SAFETY: st is plain data; fd is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: fd is open (caller); `st` a local out-buffer
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return false;
    }
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| m.dev() == st.st_dev as u64 && m.ino() == st.st_ino)
}

/// Everything in the directory `dfd` one level down, through descriptors (see `remove_dead`).
fn remove_contents(dfd: libc::c_int) -> u64 {
    let mut freed = 0;
    for n in names_in(dfd) {
        let Some(st) = lstat_at(dfd, &n) else {
            continue;
        };
        if st.st_mode & libc::S_IFMT == libc::S_IFDIR {
            // SAFETY: n is NUL-terminated; O_NOFOLLOW refuses a link swapped in meanwhile.
            let sub = unsafe {
                libc::openat(
                    dfd,
                    n.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if sub < 0 {
                continue;
            }
            // SAFETY: sub was just opened.
            let sub = unsafe { OwnedFd::from_raw_fd(sub) };
            for f in names_in(sub.as_raw_fd()) {
                if let Some(fs) = lstat_at(sub.as_raw_fd(), &f)
                    && fs.st_mode & libc::S_IFMT != libc::S_IFDIR
                    // SAFETY: unlinkat relative to the opened subdirectory.
                    && unsafe { libc::unlinkat(sub.as_raw_fd(), f.as_ptr(), 0) } == 0
                {
                    freed += fs.st_blocks as u64 * 512;
                }
            }
            // SAFETY: as above; fails harmlessly if something deeper is left.
            unsafe { libc::unlinkat(dfd, n.as_ptr(), libc::AT_REMOVEDIR) };
            continue;
        }
        // SAFETY: unlinkat relative to the opened directory (a link is removed, never followed).
        if unsafe { libc::unlinkat(dfd, n.as_ptr(), 0) } == 0 {
            freed += st.st_blocks as u64 * 512;
        }
    }
    freed
}

/// A removal cut short (the controller exited mid-way) leaves a `.vmmate-removing-*` directory,
/// out of Wine's namespace: emptied and removed, unless the controller that renamed it still runs
/// (its pid is in the name) or something still uses it (a server that entered it just before the
/// rename and took its lock, a client in it).
fn remove_leftover(dir: &Path) -> u64 {
    let owner = dir
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(REMOVING_PREFIX))
        .and_then(|r| r.split('-').next())
        .and_then(|p| p.parse::<i32>().ok());
    if owner.is_some_and(|p| p != std::process::id() as i32 && p > 0 && pid_alive(p)) {
        return 0;
    }
    // the snapshot outside `REMOVING`, as in `remove_dead`
    if in_use(dir) {
        return 0;
    }
    let one = REMOVING.lock().unwrap_or_else(|e| e.into_inner());
    if lock_held_unguarded(&dir.join("lock")) {
        return 0;
    }
    // its descriptor of `lock` is closed: the removal runs outside `REMOVING`
    drop(one);
    let Ok(c) = CString::new(dir.as_os_str().as_bytes()) else {
        return 0;
    };
    // SAFETY: c is NUL-terminated.
    let dfd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd < 0 {
        return 0;
    }
    // SAFETY: dfd was just opened.
    let dfd = unsafe { OwnedFd::from_raw_fd(dfd) };
    let freed = remove_contents(dfd.as_raw_fd());
    let _ = std::fs::remove_dir(dir);
    freed
}

/// Remove `dir` if it is a dead server directory of ours older than `min_age`.
pub fn remove_if_dead(dir: &Path, min_age: Duration) -> u64 {
    let root = dir.parent().unwrap_or(dir);
    match judge(dir, &mut LazyProcs::new(root), min_age, SystemTime::now()) {
        Verdict::Dead => remove_dead(dir),
        _ => 0,
    }
}

/// An environment's server directory once its server was stopped: a server still exiting
/// (its lock still held) gets up to `grace`; anything else is judged once, as ours (`judge_as`:
/// the caller named `dir` from the environment's prefix, `env::wine_server_dir`, which still
/// exists), and removed when no server or other process uses it.
pub fn discard(dir: &Path, grace: Duration) -> u64 {
    let end = std::time::Instant::now() + grace;
    while dir.exists() && lock_held(&dir.join("lock")) && std::time::Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !dir.exists() {
        return 0;
    }
    let root = dir.parent().unwrap_or(dir);
    let freed = match judge_as(
        dir,
        &mut LazyProcs::new(root),
        Duration::ZERO,
        SystemTime::now(),
        true,
    ) {
        Verdict::Dead => remove_dead(dir),
        _ => 0,
    };
    // kept (still in use): at least its log's name goes, it grows without bound otherwise;
    // a server still running keeps its descriptor, so the space returns at its exit
    if dir.exists() {
        drop_log(dir, 0);
    }
    freed
}

/// Counts of one sweep.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Swept {
    pub live: usize,
    pub young: usize,
    pub removed: usize,
    pub freed_bytes: u64,
}

/// The root a sweep may work in: a directory (not a link) of this user that nobody else can
/// write (Wine's own rule for it, `env::ensure_wine_tmp_root`).
fn root_ok(root: &Path) -> bool {
    std::fs::symlink_metadata(root).is_ok_and(|m| {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: getuid has no preconditions.
        m.file_type().is_dir()
            && m.uid() == unsafe { libc::getuid() }
            && m.permissions().mode() & 0o022 == 0
    })
}

/// Sweep every server directory under `root`.
pub fn sweep(root: &Path, min_age: Duration) -> Swept {
    let mut s = Swept::default();
    if !root_ok(root) {
        return s;
    }
    let Ok(rd) = std::fs::read_dir(root) else {
        return s;
    };
    let mut dirs = Vec::new();
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if is_server_dir_name(&name) {
            dirs.push(e.path());
        } else if name.starts_with(REMOVING_PREFIX)
            && std::fs::symlink_metadata(e.path()).is_ok_and(|m| {
                // SAFETY: getuid has no preconditions.
                m.file_type().is_dir() && m.uid() == unsafe { libc::getuid() }
            })
        {
            s.freed_bytes += remove_leftover(&e.path());
        }
    }
    let mut procs = LazyProcs::new(root);
    let now = SystemTime::now();
    for d in dirs {
        match judge(&d, &mut procs, min_age, now) {
            Verdict::Live => s.live += 1,
            Verdict::Young => s.young += 1,
            Verdict::Dead => {
                s.removed += 1;
                s.freed_bytes += remove_dead(&d);
            }
            Verdict::NotOurs => {}
        }
    }
    s
}

/// The start-up sweep is on unless `VMMATE_SRVDIR_SWEEP` is `0`.
pub fn sweep_enabled() -> bool {
    vmmate_brand::var_os(ENV_SWEEP).is_none_or(|v| v != "0")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::process::{Child, Command};

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmm-srvdir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // the kernel names open files by their real path (/private/var/..., not the /var link):
        // the real root is what production sees (`wine_tmp_root` is /private/tmp/.wine-<uid>)
        d.canonicalize().unwrap()
    }

    fn server_dir(root: &Path, name: &str, vmmate: bool) -> PathBuf {
        let d = root.join(name);
        std::fs::create_dir(&d).unwrap();
        std::fs::write(d.join("lock"), b"").unwrap();
        if vmmate {
            std::fs::write(d.join("vmmate-registry"), vec![1u8; 8192]).unwrap();
            std::fs::write(d.join("vmmate-ring"), b"x").unwrap();
        }
        d
    }

    /// A child that holds a POSIX write lock on `lock` until killed (a real wineserver's
    /// state). `/usr/bin/lockf` takes flock locks, which F_GETLK does not see on macOS, so
    /// the child is this test binary's own fork.
    pub(crate) fn hold_lock(lock: &Path) -> i32 {
        let c = CString::new(lock.as_os_str().as_bytes()).unwrap();
        let mut ready = [0i32; 2];
        // SAFETY: ready is a valid 2-int array.
        assert_eq!(unsafe { libc::pipe(ready.as_mut_ptr()) }, 0);
        // SAFETY: getdtablesize has no preconditions.
        let max = unsafe { libc::getdtablesize() };
        // SAFETY: the child only calls async-signal-safe functions, then waits to be killed.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            // SAFETY: as above; all plain syscalls on valid arguments.
            unsafe {
                // the fork copied every descriptor other tests had open at that moment; kept
                // until this child is killed, one inside their directories makes them look live
                for fd in 3..max {
                    if fd != ready[1] {
                        libc::close(fd);
                    }
                }
                let fd = libc::open(c.as_ptr(), libc::O_RDWR);
                let mut fl: libc::flock = std::mem::zeroed();
                fl.l_type = libc::F_WRLCK as libc::c_short;
                fl.l_whence = libc::SEEK_SET as libc::c_short;
                let ok = fd >= 0 && libc::fcntl(fd, libc::F_SETLK, &fl) == 0;
                let b = [ok as u8];
                libc::write(ready[1], b.as_ptr().cast(), 1);
                loop {
                    libc::pause();
                }
            }
        }
        let mut b = [0u8; 1];
        // SAFETY: ready[0] is the pipe's read end.
        unsafe {
            libc::close(ready[1]);
            assert_eq!(libc::read(ready[0], b.as_mut_ptr().cast(), 1), 1);
            libc::close(ready[0]);
        }
        assert_eq!(b[0], 1, "child could not take the lock");
        pid
    }

    pub(crate) fn reap(pid: i32) {
        // SAFETY: pid is our own forked child.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
            libc::waitpid(pid, std::ptr::null_mut(), 0);
        }
    }

    fn old() -> SystemTime {
        SystemTime::now() + Duration::from_secs(7200)
    }

    /// The cost of one process snapshot on this host (`--ignored`; printed).
    #[test]
    #[ignore]
    fn snapshot_cost() {
        let root = wine_tmp_root();
        let t = std::time::Instant::now();
        let s = Procs::snapshot(&root);
        eprintln!(
            "snapshot: {:?}, {} cwds, {} open paths under {}, complete {}",
            t.elapsed(),
            s.cwds.len(),
            s.open.len(),
            root.display(),
            s.complete
        );
    }

    #[test]
    fn names() {
        assert!(is_server_dir_name("server-1000012-1a7327a5"));
        assert!(!is_server_dir_name("server-1000012"));
        assert!(!is_server_dir_name("server-1-2-3"));
        assert!(!is_server_dir_name("server-xyz-1"));
        assert!(!is_server_dir_name("bottle-1-2"));
        assert!(!is_server_dir_name("server--1"));
    }

    #[test]
    fn dead_ours_is_removed_and_others_kept() {
        let root = tmp("dead");
        let dead = server_dir(&root, "server-1-a", true);
        std::fs::create_dir(dead.join("lo")).unwrap();
        std::fs::write(dead.join("lo").join("u-sink"), b"").unwrap();
        std::fs::write(dead.join("tmpmap-05c21b97"), vec![3u8; 4096]).unwrap();
        let tmpmaps = server_dir(&root, "server-1-e", false);
        std::fs::write(tmpmaps.join("tmpmap-0a738513"), vec![2u8; 4096]).unwrap();
        let foreign = server_dir(&root, "server-1-b", false);
        std::fs::write(foreign.join("socket"), b"").unwrap();
        let young = server_dir(&root, "server-1-c", true);
        let notdir = root.join("server-1-d");
        std::fs::write(&notdir, b"").unwrap();
        let mut cwds = LazyProcs::with(Procs {
            cwds: vec![],
            open: vec![],
            complete: true,
        });
        assert_eq!(judge(&dead, &mut cwds, SWEEP_MIN_AGE, old()), Verdict::Dead);
        assert_eq!(
            judge(&foreign, &mut cwds, SWEEP_MIN_AGE, old()),
            Verdict::NotOurs
        );
        assert_eq!(
            judge(&young, &mut cwds, SWEEP_MIN_AGE, SystemTime::now()),
            Verdict::Young
        );
        assert_eq!(
            judge(&notdir, &mut cwds, SWEEP_MIN_AGE, old()),
            Verdict::NotOurs
        );
        let s = sweep(&root, Duration::ZERO);
        assert_eq!(s.removed, 2, "{s:?}"); // dead and young (no margin)
        assert!(!dead.exists() && !young.exists());
        // tmpmap files alone do not make a directory ours (other Wine servers keep them too)
        assert_eq!(
            judge(&tmpmaps, &mut cwds, SWEEP_MIN_AGE, old()),
            Verdict::NotOurs
        );
        assert!(tmpmaps.join("tmpmap-0a738513").exists());
        assert!(foreign.join("lock").exists() && notdir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A server that exits cleanly leaves `lock`, `tmpmap-*` and its stderr
    /// log; the log (engine patch 0086's, a name only our engine writes) makes it ours.
    #[test]
    fn a_dir_with_only_the_server_log_is_ours() {
        let root = tmp("srvlog");
        let d = server_dir(&root, "server-3-a", false);
        std::fs::write(d.join("tmpmap-1a2b3c4d"), vec![1u8; 4096]).unwrap();
        std::fs::write(d.join("wineserver.log"), b"msync: up and running.\n").unwrap();
        let mut none = LazyProcs::with(Procs {
            cwds: vec![],
            open: vec![],
            complete: true,
        });
        assert_eq!(judge(&d, &mut none, SWEEP_MIN_AGE, old()), Verdict::Dead);
        // a log of another name is not
        let e = server_dir(&root, "server-3-b", false);
        std::fs::write(e.join("wineserver.log.1"), b"x").unwrap();
        assert_eq!(judge(&e, &mut none, SWEEP_MIN_AGE, old()), Verdict::NotOurs);
        assert!(discard(&d, Duration::ZERO) > 0);
        assert!(!d.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The log's removal: a plain file over the cap goes, one under it stays; a link is removed
    /// itself (its target untouched); a directory of that name stays.
    #[test]
    fn the_server_log_is_dropped_without_following_links() {
        let root = tmp("droplog");
        let d = server_dir(&root, "server-4-a", true);
        let log = d.join("wineserver.log");
        std::fs::write(&log, vec![b'x'; 100]).unwrap();
        assert!(!drop_log(&d, 100));
        assert!(log.exists());
        assert!(drop_log(&d, 99));
        assert!(!log.exists());
        assert!(!drop_log(&d, 0), "nothing left to drop");
        let target = root.join("precious");
        std::fs::write(&target, vec![b'y'; 4096]).unwrap();
        std::os::unix::fs::symlink(&target, &log).unwrap();
        assert!(drop_log(&d, 0));
        assert!(std::fs::symlink_metadata(&log).is_err());
        assert_eq!(std::fs::read(&target).unwrap().len(), 4096);
        std::fs::create_dir(&log).unwrap();
        assert!(!drop_log(&d, 0));
        assert!(log.is_dir());
        // a link in place of the directory itself is never entered
        std::fs::remove_dir(&log).unwrap();
        std::fs::write(&log, b"0123456789").unwrap();
        let link = root.join("server-4-b");
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(!drop_log(&link, 0));
        assert!(log.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_locked_server_dir_is_never_touched() {
        let root = tmp("lock");
        let live = server_dir(&root, "server-2-a", true);
        let pid = hold_lock(&live.join("lock"));
        assert!(lock_held(&live.join("lock")));
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(Procs {
                    cwds: vec![],
                    open: vec![],
                    complete: true
                }),
                Duration::ZERO,
                old()
            ),
            Verdict::Live
        );
        let s = sweep(&root, Duration::ZERO);
        assert_eq!((s.live, s.removed), (1, 0));
        assert_eq!(remove_if_dead(&live, Duration::ZERO), 0);
        assert!(live.join("vmmate-registry").exists() && live.join("lock").exists());
        reap(pid);
        // the lock goes with its holder: now it is dead
        assert!(!lock_held(&live.join("lock")));
        assert!(remove_if_dead(&live, Duration::ZERO) > 0);
        assert!(!live.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// What a destroyed environment's server left (rc6 QA F6): `lock`, `lo/` and `tmpmap-*`, no
    /// engine file. The sweep leaves such a directory alone (it may be another Wine's), but
    /// `discard`, given the environment's own directory, removes it, and only once no server
    /// holds its lock.
    #[test]
    fn an_environments_own_dir_without_engine_files_is_discarded() {
        let root = tmp("own");
        let d = server_dir(&root, "server-3-b", false);
        std::fs::create_dir(d.join("lo")).unwrap();
        std::fs::write(d.join("lo").join("s1"), b"").unwrap();
        std::fs::write(d.join("tmpmap-1"), vec![0u8; 4096]).unwrap();
        let mut none = LazyProcs::with(Procs {
            cwds: vec![],
            open: vec![],
            complete: true,
        });
        assert_eq!(
            judge(&d, &mut none, Duration::ZERO, old()),
            Verdict::NotOurs
        );
        assert_eq!(sweep(&root, Duration::ZERO).removed, 0);
        assert!(d.exists());
        // its server still running: kept, by discard too
        let pid = hold_lock(&d.join("lock"));
        assert_eq!(discard(&d, Duration::from_millis(50)), 0);
        assert!(d.join("tmpmap-1").exists() && d.join("lock").exists());
        reap(pid);
        assert!(discard(&d, Duration::ZERO) > 0);
        assert!(!d.exists());
        assert!(
            std::fs::read_dir(&root).unwrap().next().is_none(),
            "nothing left"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The controller's mark makes a server directory ours for the sweep (one orphaned by its
    /// environment's destroy), and is made without following a link put in its place.
    #[test]
    fn the_owner_mark_makes_an_orphan_ours() {
        let root = tmp("mark");
        let d = server_dir(&root, "server-4-c", false);
        std::fs::write(d.join("tmpmap-2"), b"x").unwrap();
        mark_owned(&d);
        mark_owned(&d); // again: kept as it is
        let m = d.join(OWNER_MARK.to_str().unwrap());
        assert!(std::fs::symlink_metadata(&m).unwrap().file_type().is_file());
        let mut none = LazyProcs::with(Procs {
            cwds: vec![],
            open: vec![],
            complete: true,
        });
        assert_eq!(judge(&d, &mut none, SWEEP_MIN_AGE, old()), Verdict::Dead);
        // younger than the sweep's margin: left for a later sweep
        assert_eq!(sweep(&root, SWEEP_MIN_AGE).young, 1);
        let s = sweep(&root, Duration::ZERO);
        assert_eq!(s.removed, 1);
        assert!(!d.exists());

        // a link in the mark's place is not followed (its target is not created)
        let e = server_dir(&root, "server-4-d", false);
        let outside = root.join("outside");
        std::os::unix::fs::symlink(&outside, e.join(OWNER_MARK.to_str().unwrap())).unwrap();
        mark_owned(&e);
        assert!(!outside.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A user that appears after `judge` (a process that entered the directory meanwhile) stops
    /// `remove_dead` itself: its re-check sees other processes while ignoring its own descriptor.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a host /bin/sleep as the dir's user, never an engine process"
    )]
    fn a_user_after_the_judgement_stops_the_removal() {
        let root = tmp("late");
        let d = server_dir(&root, "server-5-a", true);
        let mut none = LazyProcs::with(Procs {
            cwds: vec![],
            open: vec![],
            complete: true,
        });
        assert_eq!(judge(&d, &mut none, SWEEP_MIN_AGE, old()), Verdict::Dead);
        let mut child: Child = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&d)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::run::process_cwd(child.id() as i32).is_none_or(|c| !c.starts_with(&d))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(remove_dead(&d), 0);
        assert!(d.join("vmmate-ring").exists());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(remove_dead(&d) > 0);
        assert!(!d.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a host /bin/sleep as the dir's user, never an engine process"
    )]
    fn a_process_working_inside_keeps_it() {
        let root = tmp("cwd");
        let live = server_dir(&root, "server-3-a", true);
        let mut child: Child = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(&live)
            .spawn()
            .unwrap();
        // wait until the kernel reports the child's cwd
        let real = std::fs::canonicalize(&live).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::run::process_cwd(child.id() as i32).is_none_or(|c| !c.starts_with(&real))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let rroot = std::fs::canonicalize(&root).unwrap();
        let s = sweep(&rroot, Duration::ZERO);
        assert_eq!((s.live, s.removed), (1, 0), "{s:?}");
        assert!(live.join("vmmate-ring").exists());
        child.kill().unwrap();
        child.wait().unwrap();
        let s2 = sweep(&rroot, Duration::ZERO);
        assert_eq!(s2.removed, 1, "{s2:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_listening_socket_keeps_it() {
        // a short root: a socket path has at most 104 bytes
        let short = PathBuf::from(format!("/tmp/vmmsd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&short);
        std::fs::create_dir_all(&short).unwrap();
        let root = std::fs::canonicalize(&short).unwrap();
        let live = server_dir(&root, "server-5-a", true);
        let sock = live.join("vmmate-egress");
        let l = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        // the descriptor records show the bound socket (this test process holds it): no
        // connection is made to find out
        let snap = Procs::snapshot(&root);
        let p = sock.as_os_str().as_bytes();
        assert!(snap.open.iter().any(|x| x == p), "{snap:?}");
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(snap.clone()),
                Duration::ZERO,
                old()
            ),
            Verdict::Live
        );
        // the fallback (a record that could not be read): the socket accepts a connection
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(Procs::default()),
                Duration::ZERO,
                old()
            ),
            Verdict::Live
        );
        // with every record read and none holding it, no connection is tried: dead
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(Procs {
                    cwds: vec![],
                    open: vec![],
                    complete: true
                }),
                Duration::ZERO,
                old()
            ),
            Verdict::Dead
        );
        assert_eq!(sweep(&root, Duration::ZERO).removed, 0);
        assert!(sock.exists());
        drop(l);
        // the listener is gone: nothing holds the socket, and it refuses connections
        assert_eq!(
            judge(&live, &mut LazyProcs::new(&root), Duration::ZERO, old()),
            Verdict::Dead
        );
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(Procs::default()),
                Duration::ZERO,
                old()
            ),
            Verdict::Dead
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_fifo_lock_neither_blocks_nor_is_removed() {
        let root = tmp("fifo");
        let d = server_dir(&root, "server-7-a", true);
        std::fs::remove_file(d.join("lock")).unwrap();
        let c = CString::new(d.join("lock").as_os_str().as_bytes()).unwrap();
        // SAFETY: c is NUL-terminated.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // a guest could put a FIFO there: opening it must not wait for a writer
        let t = std::time::Instant::now();
        assert!(
            lock_held(&d.join("lock")),
            "a lock that is not a regular file counts as held"
        );
        assert_eq!(remove_if_dead(&d, Duration::ZERO), 0);
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(d.join("vmmate-registry").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn lockless_and_cut_short_removals() {
        let root = tmp("lockless");
        let d = server_dir(&root, "server-8-a", true);
        std::fs::remove_file(d.join("lock")).unwrap();
        assert!(
            remove_if_dead(&d, Duration::ZERO) > 0,
            "a directory without a lock is still ours to remove"
        );
        assert!(!d.exists());
        // a removal cut short leaves a renamed directory: the sweep empties and removes it
        let gone = root.join(format!("{REMOVING_PREFIX}{}-99", std::process::id()));
        // (another live controller's leftover, launchd's pid 1 here, is left to it)
        let other = root.join(format!("{REMOVING_PREFIX}1-2"));
        std::fs::create_dir(&other).unwrap();
        std::fs::create_dir(&gone).unwrap();
        std::fs::write(gone.join("vmmate-ring"), vec![1u8; 8192]).unwrap();
        std::fs::create_dir(gone.join("lo")).unwrap();
        std::fs::write(gone.join("lo").join("u-sink"), b"").unwrap();
        let s = sweep(&root, Duration::ZERO);
        assert!(s.freed_bytes > 0 && !gone.exists(), "{s:?}");
        assert!(other.exists());
        std::fs::remove_dir(&other).unwrap();
        // nothing of ours is left behind by a normal removal either
        let left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(left.is_empty(), "{left:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_open_file_keeps_it() {
        let root = std::fs::canonicalize(tmp("open")).unwrap();
        let live = server_dir(&root, "server-6-a", true);
        let f = std::fs::File::open(live.join("vmmate-registry")).unwrap();
        let snap = Procs::snapshot(&root);
        assert_eq!(
            judge(
                &live,
                &mut LazyProcs::with(snap.clone()),
                Duration::ZERO,
                old()
            ),
            Verdict::Live
        );
        assert_eq!(sweep(&root, Duration::ZERO).removed, 0);
        drop(f);
        assert_eq!(
            judge(&live, &mut LazyProcs::new(&root), Duration::ZERO, old()),
            Verdict::Dead
        );
        // the record search: the /tmp form of a /private path, a sibling with a longer name
        let mut out = Vec::new();
        let roots = root_forms(Path::new("/private/tmp/.wine-501"));
        collect_paths(b"xx\0/private/tmp/.wine-501/server-1-2/vmmate-ring\0yy\x01/tmp/.wine-501/server-3-4/socket\0", &roots, &mut out);
        assert_eq!(
            out,
            vec![
                b"/private/tmp/.wine-501/server-1-2/vmmate-ring".to_vec(),
                b"/tmp/.wine-501/server-3-4/socket".to_vec()
            ]
        );
        let snap = Procs {
            cwds: vec![],
            open: vec![b"/tmp/.wine-501/server-1-2/vmmate-ring".to_vec()],
            complete: true,
        };
        assert!(snap.holds_inside(Path::new("/private/tmp/.wine-501/server-1-2")));
        assert!(!snap.holds_inside(Path::new("/private/tmp/.wine-501/server-1-22")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_symlinked_entry_is_not_followed() {
        let root = tmp("link");
        let outside = root.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), b"k").unwrap();
        let dead = server_dir(&root, "server-4-a", true);
        std::os::unix::fs::symlink(&outside, dead.join("vmmate-views")).unwrap();
        // a symlinked server dir itself is not ours
        std::os::unix::fs::symlink(&outside, root.join("server-4-b")).unwrap();
        let s = sweep(&root, Duration::ZERO);
        assert_eq!(s.removed, 1);
        assert!(outside.join("keep").exists());
        assert!(root.join("server-4-b").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
