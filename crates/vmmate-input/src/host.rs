//! The service's side of the pad table: the two files under the environment's `drive_c`
//! (`pads.bin`, the state, mode 0444, which Windows processes map read-only; `rumble.bin`, the
//! rumble records they write).
//!
//! The prefix is Windows-writable: any program in it could plant a symlink at
//! `drive_c/windows/vmmate` or at a table file to make the service create, resize or write a Mac
//! file elsewhere. So nothing here follows a link: each directory below the prefix is opened with
//! `openat(O_NOFOLLOW | O_DIRECTORY)` relative to its parent's descriptor (created with
//! `mkdirat` when missing), and each file is replaced by `unlinkat` + `openat(O_CREAT | O_EXCL |
//! O_NOFOLLOW)`, so the service only ever maps a regular file it has just created itself. One
//! service per prefix: an exclusive `flock` on the `input` directory, held for the service's
//! life.
//!
//! A program in the prefix can also change the files under the service (Win32 only: a program
//! that makes raw host system calls can kill the service anyway, and every program in the prefix
//! can already read and write the other games' memory through Wine):
//! - **truncate them** (SetFileAttributesW without READONLY makes Wine add the write bits back,
//!   then SetEndOfFile). Games are safe: Wine refuses to shrink a file any Windows process maps
//!   (STATUS_USER_MAPPED_FILE), and a game maps only a file of full size. The service's mapping
//!   is invisible to Wine, so:
//!   - `rumble.bin` is never mapped by the service: [`TableFile::read_rumble`] reads it with
//!     `pread` (a short file reads as no request), and the service never writes it;
//!   - `pads.bin` must be mapped (the service writes the seqlocked state that games map): a
//!     `SIGBUS`/`SIGSEGV` handler ([`guard`]) replaces a faulting page of that mapping with
//!     anonymous memory, so the write lands there instead of killing the service;
//! - **make `pads.bin` writable and write into it**, or **replace either file** (delete or
//!   rename, then plant a fake table).
//!
//! The service checks both files every half second ([`TableFile::check`]: no fault; every state
//! word as the service wrote it, so a write or a shrink-and-regrow that restores inode, size and
//! mode is still seen; same inode under the name; mode 0444, unchanged since creation (st_ctime)
//! and full size for the state; full size for the rumble file) and on any change replaces both
//! with fresh files mapped at the same address ([`TableFile::renew`]), closes the old state
//! (games drop a closed table at their next call) and republishes the pads. Renewals are rate
//! limited ([`RenewLimiter`]): a program forcing them in a loop gets a few a minute. Games also
//! re-check once a second that the file they map is still the one at the path
//! (crates/vmmate-xinput), so a fake table or an old file a program keeps "live" is left within
//! about a second, and they unmap a superseded view once no call reads it (at most 8 views). Not covered: a fake table planted while no service runs for the prefix (games
//! cannot tell it from the service's: anything they can read, a program in the prefix can read
//! and copy), and a program that renames `C:\windows\vmmate` (games then fall back to Wine).

use crate::{FILE_BYTES, RUMBLE_BYTES, RUMBLE_NAME, RumbleRecords, STATE_NAME, TABLE_BYTES, Table};
use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU32;

const STATE_MODE: libc::mode_t = 0o444;
const RUMBLE_MODE: libc::mode_t = 0o600;

/// The table files and the state mapping; unmapped (and the files removed) on drop.
pub struct TableFile {
    /// The `input` directory (holds the single-instance lock).
    dir: OwnedFd,
    path: PathBuf,
    /// The state mapping (FILE_BYTES, read-write, shared): the same address for the service's
    /// life, a renewed file is mapped over it.
    base: *mut u8,
    /// This mapping's slot in the fault guard.
    guard: usize,
    state: Created,
    rumble: Created,
    /// The rumble words of the service's [`Table`] view: private (the service reads the rumble
    /// file with [`TableFile::read_rumble`]; [`Table::init`] clears these, nothing else uses them).
    scratch: Box<[AtomicU32]>,
}

/// A file this service created.
struct Created {
    name: &'static str,
    fd: OwnedFd,
    /// (st_dev, st_ino), so a check sees a replacement and drop removes only this file.
    id: (u64, u64),
    /// st_ctime (s, ns) after creation: a later chmod moves it past st_mtime (the service's own
    /// writes, flushed from the mapping, move both to the same instant).
    ctime: (i64, i64),
}

fn cstr(s: &[u8]) -> io::Result<CString> {
    CString::new(s).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))
}

fn check(r: libc::c_int) -> io::Result<libc::c_int> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(r)
    }
}

/// `name` in `dir`, a directory, never through a symlink; created (0755) when missing.
fn open_subdir(dir: &OwnedFd, name: &str) -> io::Result<OwnedFd> {
    let c = cstr(name.as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    for _ in 0..2 {
        // SAFETY: a NUL-terminated name relative to an open directory descriptor.
        let fd = unsafe { libc::openat(dir.as_raw_fd(), c.as_ptr(), flags) };
        if fd >= 0 {
            // SAFETY: a descriptor just returned by openat, owned here.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOENT) {
            // ELOOP (a symlink), ENOTDIR (a file): refused
            return Err(e);
        }
        // SAFETY: as above.
        let r = unsafe { libc::mkdirat(dir.as_raw_fd(), c.as_ptr(), 0o755) };
        if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EEXIST) {
            return Err(io::Error::last_os_error());
        }
    }
    Err(io::Error::from(io::ErrorKind::NotFound))
}

fn fstat(fd: &OwnedFd) -> io::Result<libc::stat> {
    // SAFETY: an all-zero stat is a valid out buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: an open descriptor and a stat buffer.
    check(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
    Ok(st)
}

/// (st_dev, st_ino) of `name` in `dir` itself (a link is not followed); None when absent.
fn name_id(dir: &OwnedFd, name: &str) -> Option<(u64, u64)> {
    let c = cstr(name.as_bytes()).ok()?;
    // SAFETY: an all-zero stat is a valid out buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: a name relative to an open directory descriptor, no link followed.
    let r = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            c.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    (r == 0).then_some((st.st_dev as u64, st.st_ino))
}

impl Created {
    /// Replaces `name` in `dir` with a fresh regular file of FILE_BYTES (mode `mode`, applied
    /// after opening: the service's descriptor stays read-write).
    fn new(dir: &OwnedFd, name: &'static str, mode: libc::mode_t) -> io::Result<Self> {
        let c = cstr(name.as_bytes())?;
        // whatever is there (a stale table, a planted symlink: the link itself goes, never its
        // target); a directory is refused
        // SAFETY: a NUL-terminated name relative to an open directory descriptor.
        if unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) } < 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ENOENT) {
                return Err(e);
            }
        }
        // SAFETY: as above; O_EXCL | O_NOFOLLOW: only a file this call creates.
        let fd = check(unsafe {
            libc::openat(
                dir.as_raw_fd(),
                c.as_ptr(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        })?;
        // SAFETY: a descriptor just returned by openat, owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let f = Self {
            name,
            id: (0, 0),
            ctime: (0, 0),
            fd,
        };
        let set_up = || -> io::Result<((u64, u64), (i64, i64))> {
            // SAFETY: the open descriptor.
            check(unsafe { libc::ftruncate(f.fd.as_raw_fd(), FILE_BYTES as libc::off_t) })?;
            // SAFETY: the open descriptor.
            check(unsafe { libc::fchmod(f.fd.as_raw_fd(), mode) })?;
            let st = fstat(&f.fd)?;
            Ok((
                (st.st_dev as u64, st.st_ino),
                (st.st_ctime, st.st_ctime_nsec),
            ))
        };
        match set_up() {
            Ok((id, ctime)) => Ok(Self { id, ctime, ..f }),
            Err(e) => {
                // SAFETY: as above (the file just created, nothing maps it).
                unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
                Err(e)
            }
        }
    }

    /// What is wrong with the file now, if anything: replaced or gone under its name, shrunk,
    /// or (`mode`) given other permissions or had them changed at all since its creation (a chmod
    /// +w, write, chmod back between two checks leaves st_ctime past st_mtime).
    fn problem(&self, dir: &OwnedFd, mode: Option<libc::mode_t>) -> Option<&'static str> {
        if name_id(dir, self.name) != Some(self.id) {
            return Some("replaced or removed");
        }
        let Ok(st) = fstat(&self.fd) else {
            return Some("fstat failed");
        };
        if st.st_size != FILE_BYTES as libc::off_t {
            return Some("resized");
        }
        if let Some(m) = mode {
            if st.st_mode & 0o7777 != m {
                return Some("permissions changed");
            }
            let c = (st.st_ctime, st.st_ctime_nsec);
            if c != self.ctime && c != (st.st_mtime, st.st_mtime_nsec) {
                return Some("status changed (permissions changed and restored)");
            }
        }
        None
    }

    /// Removes the file if `dir` still holds this one (not a replacement).
    fn remove(&self, dir: &OwnedFd) {
        if name_id(dir, self.name) == Some(self.id)
            && let Ok(c) = cstr(self.name.as_bytes())
        {
            // SAFETY: a name relative to an open directory descriptor.
            unsafe { libc::unlinkat(dir.as_raw_fd(), c.as_ptr(), 0) };
        }
    }
}

/// Maps `fd` (FILE_BYTES, read-write, shared) at `at` (MAP_FIXED) or anywhere (null).
fn map_state(fd: &OwnedFd, at: *mut u8) -> io::Result<*mut u8> {
    let fixed = if at.is_null() { 0 } else { libc::MAP_FIXED };
    // SAFETY: a regular file of FILE_BYTES opened read-write; with MAP_FIXED, `at` is this
    // service's own state mapping of FILE_BYTES (replaced atomically).
    let p = unsafe {
        libc::mmap(
            at.cast(),
            FILE_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | fixed,
            fd.as_raw_fd(),
            0,
        )
    };
    if p == libc::MAP_FAILED {
        Err(io::Error::last_os_error())
    } else {
        Ok(p.cast())
    }
}

impl TableFile {
    /// `<prefix>/drive_c/windows/vmmate/input/{pads,rumble}.bin`, created afresh, the state
    /// mapped. The caller then writes the header ([`Table::init`]). Fails with `WouldBlock` when
    /// another service already serves this prefix, and with `ENOTDIR` (macOS) / `ELOOP` when a
    /// component below the prefix is a symlink or not a directory.
    pub fn create(prefix: &Path) -> io::Result<Self> {
        let p = cstr(prefix.as_os_str().as_bytes())?;
        // the prefix itself is the caller's (it may legitimately be reached through a link)
        // SAFETY: a NUL-terminated path.
        let fd = check(unsafe {
            libc::open(
                p.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: a descriptor just returned by open, owned here.
        let mut dir = unsafe { OwnedFd::from_raw_fd(fd) };
        // drive_c must exist (a prefix), the rest is created
        {
            let c = cstr(b"drive_c")?;
            // SAFETY: as in open_subdir.
            let fd = check(unsafe {
                libc::openat(
                    dir.as_raw_fd(),
                    c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            })?;
            // SAFETY: a descriptor just returned by openat, owned here.
            dir = unsafe { OwnedFd::from_raw_fd(fd) };
        }
        for name in crate::DIR_COMPONENTS {
            dir = open_subdir(&dir, name)?;
        }
        // one service per prefix (released when `dir` closes, also on a crash)
        // SAFETY: an open descriptor.
        if unsafe { libc::flock(dir.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // rumble first: the state's magic (written by init) is what readers wait for
        let rumble = Created::new(&dir, RUMBLE_NAME, RUMBLE_MODE)?;
        let state = match Created::new(&dir, STATE_NAME, STATE_MODE) {
            Ok(s) => s,
            Err(e) => {
                rumble.remove(&dir);
                return Err(e);
            }
        };
        let base = match map_state(&state.fd, core::ptr::null_mut()) {
            Ok(b) => b,
            Err(e) => {
                state.remove(&dir);
                rumble.remove(&dir);
                return Err(e);
            }
        };
        const { assert!(TABLE_BYTES <= FILE_BYTES && RUMBLE_BYTES <= FILE_BYTES) };
        Ok(Self {
            dir,
            path: prefix.join("drive_c").join(crate::STATE_FILE),
            base,
            guard: guard::register(base as usize),
            state,
            rumble,
            scratch: (0..crate::RUMBLE_WORDS)
                .map(|_| AtomicU32::new(0))
                .collect(),
        })
    }

    #[must_use]
    pub fn table(&self) -> Table {
        // SAFETY: the page-aligned shared read-write state mapping of FILE_BYTES at a fixed
        // address while self lives (a fault in it is absorbed by the guard), and the private
        // scratch words; Windows processes use atomic word accesses only.
        unsafe { Table::from_ptrs(self.base, self.scratch.as_ptr().cast_mut().cast()) }
    }

    /// The state file (`pads.bin`).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The rumble records now, read from `rumble.bin` with `pread` (no mapping: a program that
    /// truncates the file cannot fault the service; missing words read as no request).
    #[must_use]
    pub fn read_rumble(&self) -> RumbleRecords {
        let mut b = [0u8; RUMBLE_BYTES];
        // SAFETY: the open descriptor and a buffer of the length given.
        let n = unsafe {
            libc::pread(
                self.rumble.fd.as_raw_fd(),
                b.as_mut_ptr().cast(),
                b.len(),
                0,
            )
        };
        let n = usize::try_from(n).unwrap_or(0).min(b.len());
        RumbleRecords::from_bytes(&b[..n])
    }

    /// Why the files must be renewed, if they must: a fault in the state mapping (the file was
    /// shrunk under it), a state word the service did not write ([`Table::verify`] against `w`,
    /// this process's id and the last heartbeat `beat`: written into, or shrunk and grown back),
    /// a file replaced or removed under its name, resized, or the state's permissions changed or
    /// changed and restored. A few system calls and a scan of the table; the service calls it
    /// every half second, from the thread that writes the table (no write in between).
    #[must_use]
    pub fn check(&self, w: &crate::SlotWriter, beat: u32) -> Option<String> {
        if guard::faulted(self.guard) {
            return Some("pads.bin: fault in the mapping (file shrunk)".into());
        }
        if let Some(p) = self.table().verify(w, std::process::id(), beat) {
            return Some(format!("pads.bin: {p} not as written"));
        }
        if let Some(p) = self.state.problem(&self.dir, Some(STATE_MODE)) {
            return Some(format!("{}: {p}", self.state.name));
        }
        if let Some(p) = self.rumble.problem(&self.dir, None) {
            return Some(format!("{}: {p}", self.rumble.name));
        }
        None
    }

    /// Replaces both files with fresh ones, the new state mapped at the same address (every
    /// [`Table`] of this file stays valid). The old state is closed first, so games drop it at
    /// their next call and open the new files. The caller then writes the header
    /// ([`Table::init`]) and the pads again (`SlotWriter::republish`). On an error nothing has
    /// changed but the old state is closed (the service should stop).
    pub fn renew(&mut self) -> io::Result<()> {
        self.table().close();
        let rumble = Created::new(&self.dir, RUMBLE_NAME, RUMBLE_MODE)?;
        let state = match Created::new(&self.dir, STATE_NAME, STATE_MODE) {
            Ok(s) => s,
            Err(e) => {
                rumble.remove(&self.dir);
                return Err(e);
            }
        };
        // single writer: the table is written only by the thread that calls check and renew (the
        // service's main thread), so no write of ours runs between the clear and the remap; a
        // fault before the remap lands in the anonymous memory the remap replaces
        guard::clear(self.guard);
        if let Err(e) = map_state(&state.fd, self.base) {
            state.remove(&self.dir);
            rumble.remove(&self.dir);
            return Err(e);
        }
        // the old files' descriptors close here (their names are already gone)
        self.state = state;
        self.rumble = rumble;
        Ok(())
    }
}

impl Drop for TableFile {
    fn drop(&mut self) {
        // readers that still map it see the closed header and fall back to Wine
        self.table().close();
        guard::unregister(self.guard);
        // SAFETY: the mapping made in create, not used after this.
        unsafe { libc::munmap(self.base.cast(), FILE_BYTES) };
        self.state.remove(&self.dir);
        self.rumble.remove(&self.dir);
        // Unlock instead of leaving it to the close: a child forked by another thread shares the
        // description until its exec, and would keep the prefix locked for that long.
        // SAFETY: an open descriptor.
        unsafe { libc::flock(self.dir.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// How often the files may be renewed: freely 3 times a minute, then at most once per back-off
/// delay, which starts at 5 s and doubles (to 80 s) with each renewal while renewals keep coming;
/// it resets after a quiet minute. A program in the prefix that tampers with the files in a
/// loop then costs each game one leaked view per renewal at most that often (games also reuse
/// their old views, crates/vmmate-xinput), and the service logs each deferral once.
#[derive(Debug, Default)]
pub struct RenewLimiter {
    recent: std::collections::VecDeque<std::time::Instant>,
    delay: std::time::Duration,
}

impl RenewLimiter {
    const FREE: usize = 3;
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
    const FIRST: std::time::Duration = std::time::Duration::from_secs(5);
    const MAX: std::time::Duration = std::time::Duration::from_secs(80);

    /// Ok: renew now (counted). Err(wait): not before `wait` from `now`.
    pub fn allow(&mut self, now: std::time::Instant) -> Result<(), std::time::Duration> {
        while self
            .recent
            .front()
            .is_some_and(|&t| now.duration_since(t) >= Self::WINDOW)
        {
            self.recent.pop_front();
        }
        if self.recent.is_empty() {
            self.delay = std::time::Duration::ZERO;
        }
        if self.recent.len() >= Self::FREE {
            let last = *self.recent.back().unwrap_or(&now);
            let since = now.duration_since(last);
            if since < self.delay {
                return Err(self.delay - since);
            }
            self.delay = (self.delay * 2).clamp(Self::FIRST, Self::MAX);
        } else if self.recent.len() + 1 == Self::FREE {
            self.delay = Self::FIRST;
        }
        self.recent.push_back(now);
        Ok(())
    }
}

/// Unix seconds (the heartbeat clock; Windows processes read the same clock).
#[must_use]
pub fn now_secs() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0)
}

/// The fault guard: a `SIGBUS`/`SIGSEGV` handler that, for a fault inside a registered state
/// mapping (its file was shrunk under it, which macOS reports as `SIGBUS`), maps anonymous memory
/// over that mapping and lets the faulting access run again (as Wayland compositors do for client
/// buffers). The service's writes then land in private memory until [`TableFile::renew`] maps a
/// fresh file over it; [`TableFile::check`] reports the fault. Any other fault goes to the
/// previous handler (Rust's stack-overflow report) or the default action.
pub mod guard {
    use super::FILE_BYTES;
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const RANGES: usize = 16;
    static BASE: [AtomicUsize; RANGES] = [const { AtomicUsize::new(0) }; RANGES];
    static FAULTED: [AtomicBool; RANGES] = [const { AtomicBool::new(false) }; RANGES];
    /// The handlers that were installed before ours (SIGBUS, SIGSEGV), written once before ours
    /// is installed.
    static mut PREV: [core::mem::MaybeUninit<libc::sigaction>; 2] = [
        core::mem::MaybeUninit::zeroed(),
        core::mem::MaybeUninit::zeroed(),
    ];
    static INSTALL: Once = Once::new();
    const SIGNALS: [libc::c_int; 2] = [libc::SIGBUS, libc::SIGSEGV];

    extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        // SAFETY: the kernel's siginfo for a synchronous fault.
        let addr = unsafe { (*info).si_addr } as usize;
        for i in 0..RANGES {
            let b = BASE[i].load(Ordering::Acquire);
            if b != 0 && addr >= b && addr < b + FILE_BYTES {
                // SAFETY: replaces our own mapping of FILE_BYTES at `b` (MAP_FIXED), from a
                // signal handler: mmap is a plain system call.
                let p = unsafe {
                    libc::mmap(
                        b as *mut libc::c_void,
                        FILE_BYTES,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON,
                        -1,
                        0,
                    )
                };
                if p != libc::MAP_FAILED {
                    FAULTED[i].store(true, Ordering::Release);
                    return;
                }
            }
        }
        let k = usize::from(sig == libc::SIGSEGV);
        // SAFETY: PREV was written before this handler was installed and never again.
        let prev = unsafe { (*core::ptr::addr_of!(PREV))[k].assume_init() };
        let h = prev.sa_sigaction;
        if h == libc::SIG_DFL || h == libc::SIG_IGN {
            // the default action (also for an ignored fault signal: returning to an ignored
            // fault would rerun the access forever): restore it and return, the access faults
            // again and kills the process
            // SAFETY: an all-zero sigaction is SIG_DFL with an empty mask and no flags.
            let dfl: libc::sigaction = unsafe { core::mem::zeroed() };
            // SAFETY: a valid sigaction value.
            unsafe { libc::sigaction(sig, &dfl, core::ptr::null_mut()) };
        } else if prev.sa_flags & libc::SA_SIGINFO != 0 {
            // SAFETY: an SA_SIGINFO handler's signature.
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                unsafe { core::mem::transmute(h) };
            f(sig, info, ctx);
        } else {
            // SAFETY: a plain handler's signature.
            let f: extern "C" fn(libc::c_int) = unsafe { core::mem::transmute(h) };
            f(sig);
        }
    }

    fn install() {
        INSTALL.call_once(|| {
            for (k, sig) in SIGNALS.into_iter().enumerate() {
                // SAFETY: an all-zero sigaction is a valid value to fill.
                let mut sa: libc::sigaction = unsafe { core::mem::zeroed() };
                sa.sa_sigaction = on_fault as *const () as libc::sighandler_t;
                sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
                // SAFETY: an empty mask on a valid sigset.
                unsafe { libc::sigemptyset(&mut sa.sa_mask) };
                // SAFETY: Once: PREV is written here only, before our handler can run; the
                // previous action is stored by the same call that installs ours.
                unsafe {
                    let prev = (*core::ptr::addr_of_mut!(PREV))[k].as_mut_ptr();
                    libc::sigaction(sig, &sa, prev);
                }
            }
        });
    }

    /// Guards `[base, base + FILE_BYTES)`; the slot to pass to the other functions.
    ///
    /// # Panics
    /// When more than 16 mappings are guarded at once.
    pub fn register(base: usize) -> usize {
        install();
        for i in 0..RANGES {
            if BASE[i]
                .compare_exchange(0, base, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                FAULTED[i].store(false, Ordering::Release);
                return i;
            }
        }
        panic!("vmmate-input: more than {RANGES} table mappings");
    }

    pub fn unregister(i: usize) {
        BASE[i].store(0, Ordering::Release);
    }

    /// A fault was absorbed in slot `i`'s mapping since it was registered or cleared.
    #[must_use]
    pub fn faulted(i: usize) -> bool {
        FAULTED[i].load(Ordering::Acquire)
    }

    pub fn clear(i: usize) {
        FAULTED[i].store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{F_CONNECTED, Pad, SlotWriter};
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("vmmate-input-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("prefix/drive_c/windows")).unwrap();
        d
    }

    #[test]
    fn creates_maps_and_removes() {
        let d = scratch("create");
        let prefix = d.join("prefix");
        let input = prefix.join("drive_c/windows/vmmate/input");
        {
            let f = TableFile::create(&prefix).unwrap();
            let t = f.table();
            t.init(1, now_secs());
            t.write(
                0,
                &Pad {
                    flags: F_CONNECTED,
                    packet: 5,
                    ..Pad::default()
                },
            );
            // the state is read-only to everyone else
            let m = fs::metadata(input.join("pads.bin")).unwrap();
            assert!(m.is_file() && m.len() == FILE_BYTES as u64);
            assert_eq!(m.permissions().mode() & 0o777, 0o444);
            assert!(
                fs::OpenOptions::new()
                    .write(true)
                    .open(input.join("pads.bin"))
                    .is_err()
            );
            // a reader's read-only view sees the service's writes
            let st = fs::File::open(input.join("pads.bin")).unwrap();
            let rf = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(input.join("rumble.bin"))
                .unwrap();
            // SAFETY: read-only and read-write shared maps of the two files, unmapped below.
            let (sp, rp) = unsafe {
                let sp = libc::mmap(
                    core::ptr::null_mut(),
                    FILE_BYTES,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    st.as_raw_fd(),
                    0,
                );
                let rp = libc::mmap(
                    core::ptr::null_mut(),
                    FILE_BYTES,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    rf.as_raw_fd(),
                    0,
                );
                assert!(sp != libc::MAP_FAILED && rp != libc::MAP_FAILED);
                (sp, rp)
            };
            // SAFETY: the mappings above.
            let r = unsafe { Table::from_ptrs(sp.cast(), rp.cast()) };
            assert!(r.live(now_secs()));
            assert_eq!(r.read(0).map(|p| p.packet), Some(5));
            r.set_rumble(0, 100, 200, 9);
            assert_eq!(
                f.read_rumble().speeds(0),
                (100, 200),
                "the service sees the reader's rumble"
            );
            // SAFETY: the mappings above, no longer used.
            unsafe {
                libc::munmap(sp, FILE_BYTES);
                libc::munmap(rp, FILE_BYTES);
            }
            // one service per prefix
            let e = TableFile::create(&prefix).err().unwrap();
            assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
        }
        assert!(!input.join("pads.bin").exists() && !input.join("rumble.bin").exists());
        // the lock went with the first service
        drop(TableFile::create(&prefix).unwrap());
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn planted_symlinks_are_refused_or_replaced() {
        let d = scratch("symlink");
        let prefix = d.join("prefix");
        let outside = d.join("outside");
        fs::create_dir_all(&outside).unwrap();
        // a directory component that is a link: refused, nothing created outside
        symlink(&outside, prefix.join("drive_c/windows/vmmate")).unwrap();
        // (macOS answers O_NOFOLLOW | O_DIRECTORY on a link with ENOTDIR, Linux with ELOOP)
        let e = TableFile::create(&prefix).err().unwrap();
        assert!(
            matches!(e.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)),
            "{e}"
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_file(prefix.join("drive_c/windows/vmmate")).unwrap();
        // a component that is a file: refused
        fs::write(prefix.join("drive_c/windows/vmmate"), b"x").unwrap();
        let e = TableFile::create(&prefix).err().unwrap();
        assert_eq!(e.raw_os_error(), Some(libc::ENOTDIR));
        fs::remove_file(prefix.join("drive_c/windows/vmmate")).unwrap();
        // the table files as links to a Mac file: the links are replaced, the target untouched
        let input = prefix.join("drive_c/windows/vmmate/input");
        fs::create_dir_all(&input).unwrap();
        let victim = outside.join("victim.txt");
        fs::write(&victim, b"precious").unwrap();
        symlink(&victim, input.join("pads.bin")).unwrap();
        symlink(&victim, input.join("rumble.bin")).unwrap();
        {
            let f = TableFile::create(&prefix).unwrap();
            f.table().init(1, now_secs());
            for n in ["pads.bin", "rumble.bin"] {
                let m = fs::symlink_metadata(input.join(n)).unwrap();
                assert!(m.file_type().is_file(), "{n} is a fresh regular file");
            }
        }
        assert_eq!(fs::read(&victim).unwrap(), b"precious");
        // a directory planted as a table file: refused
        fs::create_dir(input.join("pads.bin")).unwrap();
        assert!(TableFile::create(&prefix).is_err());
        assert!(
            !input.join("rumble.bin").exists(),
            "cleaned up after the failure"
        );
        fs::remove_dir_all(&d).unwrap();
    }

    fn connected(packet: u32) -> Pad {
        Pad {
            flags: F_CONNECTED,
            packet,
            ..Pad::default()
        }
    }

    /// A read-only shared map of the state file (what a game has), as a [`Table`] with a
    /// private rumble view.
    struct Reader {
        p: *mut libc::c_void,
        _r: crate::HeapTable,
        t: Table,
    }

    impl Reader {
        fn open(path: &Path) -> Self {
            let f = fs::File::open(path).unwrap();
            assert_eq!(f.metadata().unwrap().len(), FILE_BYTES as u64);
            // SAFETY: a read-only shared map of a full-size file, unmapped on drop.
            let p = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    FILE_BYTES,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    f.as_raw_fd(),
                    0,
                )
            };
            assert!(p != libc::MAP_FAILED);
            let r = crate::HeapTable::new();
            // SAFETY: the mapping above and the heap rumble words, alive while self is.
            let t = unsafe { Table::from_ptrs(p.cast(), r.table().rumble_ptr()) };
            Self { p, _r: r, t }
        }
    }

    impl Drop for Reader {
        fn drop(&mut self) {
            // SAFETY: the mapping made in open.
            unsafe { libc::munmap(self.p, FILE_BYTES) };
        }
    }

    /// What a Windows program can do once it clears the read-only attribute (Wine adds the
    /// write bits back): make the file writable and shrink it.
    fn shrink(path: &Path, len: u64) {
        fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(len)
            .unwrap();
    }

    /// pads.bin shrunk under the service: its next writes fault (SIGBUS), the guard absorbs
    /// them, the check reports it, renew maps a fresh file at the same address and the pads are
    /// republished; a reader of the new file sees them.
    #[test]
    fn shrunk_state_does_not_kill_the_service() {
        let d = scratch("shrink");
        let prefix = d.join("prefix");
        let state = prefix.join("drive_c").join(crate::STATE_FILE);
        let mut f = TableFile::create(&prefix).unwrap();
        let t = f.table();
        let b = now_secs();
        t.init(std::process::id(), b);
        let mut w = SlotWriter::default();
        w.update(&t, 2, connected(0));
        assert_eq!(f.check(&w, b), None);
        shrink(&state, 0);
        // every write and read below hits the truncated pages
        for i in 0..100u32 {
            w.update(
                &t,
                2,
                Pad {
                    flags: F_CONNECTED,
                    gamepad: crate::Gamepad {
                        buttons: i as u16,
                        ..crate::Gamepad::default()
                    },
                    ..Pad::default()
                },
            );
            t.heartbeat(b);
            assert!(t.read(2).is_some());
        }
        let why = f.check(&w, b).expect("the fault is reported");
        assert!(why.contains("fault"), "{why}");
        let old_id = fs::metadata(&state).unwrap().ino();
        f.renew().unwrap();
        assert_eq!(f.table().state_ptr(), t.state_ptr(), "same address");
        t.init(std::process::id(), b);
        w.republish(&t);
        assert_eq!(f.check(&w, b), None);
        let m = fs::metadata(&state).unwrap();
        assert_ne!(m.ino(), old_id, "a fresh file");
        assert_eq!(
            (m.len(), m.permissions().mode() & 0o777),
            (FILE_BYTES as u64, 0o444)
        );
        let r = Reader::open(&state);
        assert!(r.t.live(now_secs()));
        let p = r.t.read(2).unwrap();
        assert!(p.connected() && p.gamepad.buttons == 99, "{p:?}");
        // the service keeps writing into the new file
        w.update(&t, 3, connected(0));
        assert!(r.t.read(3).unwrap().connected());
        drop(r);
        drop(f);
        assert!(!state.exists());
        fs::remove_dir_all(&d).unwrap();
    }

    /// rumble.bin shrunk (the service never maps it): an empty read, no fault; the check
    /// reports it and renew makes both files afresh, closing the old state for its readers.
    #[test]
    fn shrunk_rumble_reads_empty_and_is_renewed() {
        let w = SlotWriter::default();
        let d = scratch("rumble");
        let prefix = d.join("prefix");
        let input = prefix.join("drive_c/windows/vmmate/input");
        let mut f = TableFile::create(&prefix).unwrap();
        let t = f.table();
        let b = now_secs();
        t.init(std::process::id(), b);
        let old = Reader::open(&input.join("pads.bin"));
        let mut rf = fs::OpenOptions::new()
            .write(true)
            .open(input.join("rumble.bin"))
            .unwrap();
        rf.write_all(&0x0002_0001u32.to_le_bytes()).unwrap();
        assert_eq!(f.read_rumble().speeds(0), (1, 2));
        rf.set_len(2).unwrap();
        assert_eq!(f.read_rumble(), crate::RumbleRecords::default());
        rf.set_len(0).unwrap();
        assert_eq!(f.read_rumble(), crate::RumbleRecords::default());
        assert!(f.check(&w, b).unwrap().starts_with("rumble.bin"));
        assert!(old.t.open());
        f.renew().unwrap();
        assert!(!old.t.open(), "the old state is closed for its readers");
        t.init(std::process::id(), b);
        assert_eq!(f.check(&w, b), None);
        assert_eq!(
            fs::metadata(input.join("rumble.bin")).unwrap().len(),
            FILE_BYTES as u64
        );
        assert_eq!(f.read_rumble(), crate::RumbleRecords::default());
        // the old descriptor writes into the old (unlinked) file, not the service's
        rf.set_len(FILE_BYTES as u64).unwrap();
        rf.write_all(&1u32.to_le_bytes()).unwrap();
        assert_eq!(f.read_rumble(), crate::RumbleRecords::default());
        drop(f);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A program replaces pads.bin with a fake table (or makes it writable): the check sees it,
    /// renew puts a fresh service file back under the name.
    #[test]
    fn replaced_or_writable_state_is_renewed() {
        let w = SlotWriter::default();
        let d = scratch("replace");
        let prefix = d.join("prefix");
        let state = prefix.join("drive_c").join(crate::STATE_FILE);
        let mut f = TableFile::create(&prefix).unwrap();
        let t = f.table();
        let b = now_secs();
        t.init(std::process::id(), b);
        // a fake: a copy of the live table with a connected pad
        let mut fake = fs::read(&state).unwrap();
        fake[(crate::HEADER_WORDS + 1) * 4..(crate::HEADER_WORDS + 1) * 4 + 4]
            .copy_from_slice(&F_CONNECTED.to_le_bytes());
        fs::remove_file(&state).unwrap();
        fs::write(&state, &fake).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o444)).unwrap();
        assert!(Reader::open(&state).t.read(0).unwrap().connected());
        assert!(f.check(&w, b).unwrap().contains("replaced"));
        f.renew().unwrap();
        t.init(std::process::id(), b);
        assert!(!Reader::open(&state).t.read(0).unwrap().connected());
        assert_eq!(f.check(&w, b), None);
        // writable again (same file): renewed too
        fs::set_permissions(&state, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.check(&w, b).unwrap().contains("permissions"));
        f.renew().unwrap();
        t.init(std::process::id(), b);
        assert_eq!(f.check(&w, b), None);
        // removed: renewed
        fs::remove_file(&state).unwrap();
        assert!(f.check(&w, b).is_some());
        f.renew().unwrap();
        t.init(std::process::id(), b);
        assert!(Reader::open(&state).t.live(now_secs()));
        drop(f);
        fs::remove_dir_all(&d).unwrap();
    }

    /// In a child test process (VMMATE_INPUT_FAULT_CHILD set): guard a table, then fault outside
    /// it; "ign" ignores SIGSEGV and SIGBUS first.
    fn fault_child() {
        let Some(mode) = std::env::var_os("VMMATE_INPUT_FAULT_CHILD") else {
            return;
        };
        if mode == "ign" {
            // SAFETY: setting signal dispositions in this child process.
            unsafe {
                libc::signal(libc::SIGSEGV, libc::SIG_IGN);
                libc::signal(libc::SIGBUS, libc::SIG_IGN);
            }
        }
        let d = scratch("child");
        let f = TableFile::create(&d.join("prefix")).unwrap();
        f.table().init(1, now_secs());
        // SAFETY: deliberately faulting (an unmapped page) in this child process.
        unsafe { core::ptr::read_volatile(16 as *const u32) };
        std::process::exit(0);
    }

    /// Runs test `name` as a fault child; the signal that ended it (None: it exited or hung,
    /// killed after 20 s).
    fn run_fault_child(name: &str, mode: &str) -> Option<i32> {
        use std::os::unix::process::ExitStatusExt;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("VMMATE_INPUT_FAULT_CHILD", mode)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let id = child.id();
        let start = std::time::Instant::now();
        let status = loop {
            if let Some(st) = child.try_wait().unwrap() {
                break Some(st);
            }
            if start.elapsed() > std::time::Duration::from_secs(20) {
                // our own child (its recorded pid)
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let _ = fs::remove_dir_all(std::env::temp_dir().join(format!("vmmate-input-child-{id}")));
        status.and_then(|s| s.signal())
    }

    /// A fault outside a guarded mapping still kills the process (the guard passes it on).
    #[test]
    fn foreign_faults_are_not_swallowed() {
        fault_child();
        let sig = run_fault_child("host::tests::foreign_faults_are_not_swallowed", "dfl");
        assert!(matches!(sig, Some(libc::SIGSEGV | libc::SIGBUS)), "{sig:?}");
    }

    /// With the fault signals ignored before the guard came, a foreign fault still kills the
    /// process instead of rerunning the faulting access forever.
    #[test]
    fn ignored_fault_signals_still_kill() {
        fault_child();
        let sig = run_fault_child("host::tests::ignored_fault_signals_still_kill", "ign");
        assert!(matches!(sig, Some(libc::SIGSEGV | libc::SIGBUS)), "{sig:?}");
    }

    /// Changes that keep the inode, the size and the mode are still found: a write between a
    /// chmod +w and a chmod back, a chmod and back alone, a shrink and regrow. The service's own
    /// writes, flushed to the file, are not.
    #[test]
    fn same_inode_size_and_mode_edits_are_found() {
        let d = scratch("edits");
        let prefix = d.join("prefix");
        let state = prefix.join("drive_c").join(crate::STATE_FILE);
        let mut f = TableFile::create(&prefix).unwrap();
        let t = f.table();
        let b = now_secs();
        t.init(std::process::id(), b);
        let mut w = SlotWriter::default();
        w.update(&t, 0, connected(0));
        // our own writes, flushed: fine
        for i in 0..50u32 {
            w.update(
                &t,
                1,
                Pad {
                    flags: F_CONNECTED,
                    gamepad: crate::Gamepad {
                        buttons: i as u16,
                        ..crate::Gamepad::default()
                    },
                    ..Pad::default()
                },
            );
        }
        // SAFETY: the service's mapping of FILE_BYTES.
        let r = unsafe { libc::msync(t.state_ptr().cast_mut().cast(), FILE_BYTES, libc::MS_SYNC) };
        assert_eq!(r, 0);
        assert_eq!(f.check(&w, b), None);
        let restore = || fs::set_permissions(&state, fs::Permissions::from_mode(0o444)).unwrap();
        let renew = |f: &mut TableFile| {
            f.renew().unwrap();
            t.init(std::process::id(), b);
            w.republish(&t);
            assert_eq!(f.check(&w, b), None);
        };
        // chmod +w, hide pad 0, chmod back
        fs::set_permissions(&state, fs::Permissions::from_mode(0o644)).unwrap();
        let fh = fs::OpenOptions::new().write(true).open(&state).unwrap();
        use std::os::unix::fs::FileExt;
        fh.write_all_at(&0u32.to_le_bytes(), (crate::HEADER_WORDS as u64 + 1) * 4)
            .unwrap();
        drop(fh);
        restore();
        let why = f.check(&w, b).unwrap();
        assert!(why.contains("slot contents"), "{why}");
        renew(&mut f);
        // chmod and back, nothing written: the status change is seen
        fs::set_permissions(&state, fs::Permissions::from_mode(0o644)).unwrap();
        restore();
        let why = f.check(&w, b).unwrap();
        assert!(why.contains("status changed"), "{why}");
        renew(&mut f);
        // shrink and grow back: zeros
        fs::set_permissions(&state, fs::Permissions::from_mode(0o644)).unwrap();
        let fh = fs::OpenOptions::new().write(true).open(&state).unwrap();
        fh.set_len(0).unwrap();
        fh.set_len(FILE_BYTES as u64).unwrap();
        drop(fh);
        restore();
        let why = f.check(&w, b).unwrap();
        assert!(why.contains("magic") || why.contains("fault"), "{why}");
        renew(&mut f);
        drop(f);
        fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn renewals_are_rate_limited() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut l = RenewLimiter::default();
        // three free in a minute
        assert!(l.allow(at(0)).is_ok() && l.allow(at(1)).is_ok() && l.allow(at(2)).is_ok());
        // then 5 s after the last, doubling while they keep coming
        assert_eq!(l.allow(at(3)), Err(Duration::from_secs(4)));
        assert!(l.allow(at(7)).is_ok());
        assert_eq!(l.allow(at(12)), Err(Duration::from_secs(5)));
        assert!(l.allow(at(17)).is_ok());
        assert!(l.allow(at(30)).is_err());
        assert!(l.allow(at(37)).is_ok());
        // a hostile loop every half second for ten minutes gets few renewals
        let mut n = 0;
        for i in 0..1200u64 {
            n += u32::from(
                l.allow(t0 + Duration::from_millis(40_000 + i * 500))
                    .is_ok(),
            );
        }
        assert!(n <= 40, "{n} renewals");
        // a quiet minute resets it
        let quiet = t0 + Duration::from_secs(40 + 600 + 120);
        assert!(l.allow(quiet).is_ok());
        assert!(l.allow(quiet + Duration::from_secs(1)).is_ok());
    }
}
