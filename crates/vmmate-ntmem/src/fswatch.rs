// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Directory change notifications for the wineserver on macOS (patch 0082).
//!
//! `FindFirstChangeNotification` and `ReadDirectoryChangesW` reach Wine's server, which watches
//! directories with inotify (Linux) or dnotify. macOS has neither, so on a Mac no notification
//! ever fired (kernel32:change: 71 failing checks; file watchers in editors, git and node never
//! woke). This is a kqueue backend:
//! - every watched directory (and, for a subtree watch, every directory below it) is opened
//!   `O_EVTONLY` and watched with `EVFILT_VNODE` (`NOTE_WRITE`: an entry was created, removed or
//!   renamed);
//! - when the filter asks for size, write-time, attribute or security changes, every regular file
//!   in it is watched too (`NOTE_WRITE | NOTE_EXTEND | NOTE_ATTRIB`), within a process-wide budget
//!   of [`MAX_FILE_FDS`] descriptors;
//! - kqueue says only *that* something changed, so the directory is read again and compared with
//!   its last listing: new names are `ADDED`, gone names `REMOVED`, a gone and a new name with the
//!   same inode a rename (`RENAMED_OLD_NAME` + `RENAMED_NEW_NAME`, one cookie), a changed size,
//!   modification time or mode/flags `MODIFIED` (when the filter asks for it).
//!
//! Why kqueue and not FSEvents: FSEvents' per-file events arrive after its coalescing latency
//! (tens of ms, `NoDefer` only for the first of a burst) on a dispatch thread the single-threaded
//! server would have to be woken from, and it reports paths, not the watched handle's view. kqueue
//! wakes the server's own poll loop at once (one kevent per directory per change) and a listing
//! diff gives Windows' exact action list. A watched tree costs one descriptor per directory.
//!
//! The server owns everything here: one thread, no allocation (each watch's listings live in its
//! own anonymous mapping, touched pages only).
//!
//! Limits, and what happens past them (the reader is told, it never waits for nothing):
//! - a root watch (one directory object) gets at most [`ROOT_DIRS`] directories and [`ROOT_FILES`]
//!   file descriptors, the server at most [`MAX_WATCHES`] and [`MAX_FILE_FDS`] in all, well below
//!   its descriptor limit; a root that cannot be watched at all is tried again by every read
//!   (running out of descriptors may pass) and reported at most once a second (an
//!   `EVFILT_TIMER` tells a reader that is waiting), at once when the failure is new, and early
//!   (but not within 100 ms of its last telling) once a watch or descriptor was given back; `add`
//!   rolling back the watch it just took gives nothing back;
//! - whatever could not be watched, a listing cut at its size limit, or more than 64 names gone
//!   or new in one read makes an [`OVERFLOW`] report: the reader's pending ReadDirectoryChangesW
//!   completes with `STATUS_NOTIFY_ENUM_DIR` (enumerate the directory again), as on Windows when
//!   its buffer overflows;
//! - a subtree is added a few directories per poll ([`BATCH`]; an `EVFILT_USER` event wakes the
//!   server's loop for the next ones), so a big tree never stalls the server;
//! - a file's own event (size, time, attributes) reads that one file's status, not the
//!   directory; a directory's `NOTE_WRITE` reads the directory again.

use crate::host::kq;
use core::cell::UnsafeCell;
use core::ptr;

/// Watched directories (roots and their subdirectories), server-wide.
pub const MAX_WATCHES: usize = 2048;
/// Descriptors for watched regular files, server-wide.
pub const MAX_FILE_FDS: usize = 4096;
/// Directories one root may watch (itself included).
pub const ROOT_DIRS: u32 = 1024;
/// File descriptors one root may hold.
pub const ROOT_FILES: u32 = 2048;
/// Subdirectories of a subtree added per poll.
pub const BATCH: usize = 32;
/// `EVFILT_USER` identifier of the "more work" event.
const USER_IDENT: usize = 0x6673_7720;
/// `EVFILT_TIMER` identifier of the "tell the failed roots again" timer.
const TIMER_IDENT: usize = 0x6673_7721;
/// Roots that could not be watched are remembered so that their readers hear it at most once per
/// [`TOLD_INTERVAL_NS`] (a reader told `STATUS_NOTIFY_ENUM_DIR` at once on every read would
/// enumerate again in a busy loop: libuv, .NET). The table grows in its own mapping (touched
/// pages only), as far as [`TOLD_MAX`] roots; `remove` (the directory object going) bounds it.
const TOLD_MAX: usize = 1 << 20;
const TOLD_INTERVAL_NS: u64 = 1_000_000_000;
/// After a watch or descriptor is given back a failed root may be told again early, but never
/// sooner than this after its last telling (a busy tree gives descriptors back all the time).
const TOLD_FLOOR_NS: u64 = 100_000_000;

/// `FILE_NOTIFY_CHANGE_*`.
const NAME_FILE: u32 = 0x1;
const NAME_DIR: u32 = 0x2;
const ATTRIBUTES: u32 = 0x4;
const SIZE: u32 = 0x8;
const LAST_WRITE: u32 = 0x10;
const SECURITY: u32 = 0x100;
const CONTENT: u32 = ATTRIBUTES | SIZE | LAST_WRITE | SECURITY;

/// `FILE_ACTION_*`.
pub const ADDED: u32 = 1;
pub const REMOVED: u32 = 2;
pub const MODIFIED: u32 = 3;
pub const RENAMED_OLD: u32 = 4;
pub const RENAMED_NEW: u32 = 5;
/// Not a Windows action: changes were lost (the reader gets `STATUS_NOTIFY_ENUM_DIR`).
pub const OVERFLOW: u32 = 0;

/// One mapping per watch: two listings (current and next) and their sorted indexes.
const LIST_BYTES: usize = 6 << 20;
const INDEX_BYTES: usize = 1 << 20;
const REGION: usize = 2 * LIST_BYTES + 2 * INDEX_BYTES;
const PREFIX_MAX: usize = 1024;

/// A listing record: fixed head, then the name (no NUL), padded to 8 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Rec {
    hash: u64,
    ino: u64,
    size: u64,
    mtime: i64,
    ctime: i64,
    mode: u32,
    flags: u32,
    /// The record's file watch descriptor, -1 none.
    fd: i32,
    len: u16,
    _pad: u16,
}
const REC: usize = core::mem::size_of::<Rec>();

struct Listing {
    /// Bytes used in the records area.
    #[allow(
        dead_code,
        reason = "set when a listing is built; nothing reads it back yet"
    )]
    used: usize,
    /// Records (offsets sorted by hash, then name).
    count: usize,
    /// The directory had more than the listing holds.
    truncated: bool,
}
const NO_LISTING: Listing = Listing {
    used: 0,
    count: 0,
    truncated: false,
};

struct Watch {
    used: bool,
    token: u64,
    /// The root watch of this one (itself for a root).
    root: usize,
    fd: i32,
    filter: u32,
    subtree: bool,
    /// Path below the root (no leading '/', '/' separated, empty for the root).
    prefix: [u8; PREFIX_MAX],
    plen: usize,
    base: *mut u8,
    /// Which half holds the current listing.
    cur: usize,
    list: [Listing; 2],
    /// Its subdirectories are still to be added (a subtree watch, see [`BATCH`]).
    pending: bool,
    /// Root only: its directories and file descriptors, and changes lost since the last report.
    dirs: u32,
    files: u32,
    lost: bool,
}

struct State {
    kq: i32,
    file_fds: usize,
    cookie: u32,
    watches: [Watch; MAX_WATCHES],
    /// The failed roots ([`Told`] records in their own mapping) and how many are in use.
    told: *mut Told,
    ntold: usize,
    /// When the armed telling timer fires (monotonic ns), 0 when it is not armed.
    timer_due: u64,
    /// `add` is rolling back its own watch: that is no release (see [`told_reset`]).
    in_add: bool,
}

/// A root that could not be watched: when its reader was last told, when it may be told next,
/// and whether a read waits for that telling (the timer).
#[derive(Clone, Copy)]
struct Told {
    token: u64,
    at: u64,
    next: u64,
    waiting: bool,
}

struct Cell(UnsafeCell<State>);
// SAFETY: only the wineserver's single thread calls in.
unsafe impl Sync for Cell {}

const EMPTY: Watch = Watch {
    used: false,
    token: 0,
    root: 0,
    fd: -1,
    filter: 0,
    subtree: false,
    prefix: [0; PREFIX_MAX],
    plen: 0,
    base: ptr::null_mut(),
    cur: 0,
    list: [NO_LISTING, NO_LISTING],
    pending: false,
    dirs: 0,
    files: 0,
    lost: false,
};

static STATE: Cell = Cell(UnsafeCell::new(State {
    kq: -1,
    file_fds: 0,
    cookie: 0,
    watches: [EMPTY; MAX_WATCHES],
    told: ptr::null_mut(),
    ntold: 0,
    timer_due: 0,
    in_add: false,
}));

fn now_ns() -> u64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain system call into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
}

/// The failed roots in use (empty until the first failure maps the table).
fn told() -> &'static mut [Told] {
    let (p, n) = (st().told, st().ntold);
    if p.is_null() {
        return &mut [];
    }
    // SAFETY: the table's mapping holds `ntold` records; the single server thread only.
    unsafe { core::slice::from_raw_parts_mut(p, n) }
}

/// A new failed root's record, or None when the table cannot grow.
fn told_push(t: Told) -> bool {
    if st().told.is_null() {
        // SAFETY: anonymous private mapping, touched lazily.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                TOLD_MAX * core::mem::size_of::<Told>(),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return false;
        }
        st().told = p.cast();
    }
    let n = st().ntold;
    if n == TOLD_MAX {
        return false;
    }
    // SAFETY: inside the mapping.
    unsafe { st().told.add(n).write(t) };
    st().ntold = n + 1;
    true
}

/// Makes the telling timer fire by `due` (monotonic ns): it is armed again only when that is
/// earlier than its current deadline (`EV_ADD` replaces an armed timer). False when kevent fails.
fn told_arm(due: u64, now: u64) -> bool {
    let cur = st().timer_due;
    if cur != 0 && cur <= due {
        return true;
    }
    let ev = kq::kevent {
        ident: TIMER_IDENT,
        filter: kq::EVFILT_TIMER,
        flags: kq::EV_ADD | kq::EV_ONESHOT,
        fflags: 0,
        data: (due.saturating_sub(now) / 1_000_000 + 1) as isize,
        udata: ptr::null_mut(),
    };
    let kq = st().kq;
    // SAFETY: one change, no events out.
    if unsafe { kq::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null()) } != 0 {
        return false;
    }
    st().timer_due = due;
    true
}

/// A watch or a file descriptor was given back: a root that failed for want of them may be told
/// again early, though not sooner than [`TOLD_FLOOR_NS`] after its last telling. `add` rolling
/// back the watch it just took gives nothing back (its own failure would look new every read).
fn told_reset() {
    if st().in_add || st().ntold == 0 {
        return;
    }
    let now = now_ns();
    let mut due = u64::MAX;
    for t in told().iter_mut() {
        t.next = t.next.min(t.at.saturating_add(TOLD_FLOOR_NS));
        if t.waiting {
            due = due.min(t.next);
        }
    }
    if due != u64::MAX {
        // when kevent fails the timer keeps its old deadline, which still tells them
        told_arm(due, now);
    }
}

/// The state. Access is by index only: each use takes `st()` afresh for one statement or a block
/// that calls nothing that takes it again, so two live references to the state never overlap.
/// The listings live in each watch's own mapping, outside the state: [`Lists`] reaches them.
#[allow(
    clippy::mut_from_ref,
    reason = "single-threaded state behind a static cell; exclusivity is argued above"
)]
fn st() -> &'static mut State {
    // SAFETY: single-threaded caller (the wineserver), see `Cell`; callers never keep the
    // reference across a call that takes it again (see above).
    unsafe { &mut *STATE.0.get() }
}

fn fnv(s: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// A watch's two listings as they are now: its mapping and the record counts, copied out of the
/// state so that walking them holds no reference to it.
#[derive(Clone, Copy)]
struct Lists {
    base: *mut u8,
    count: [usize; 2],
}

fn lists(wi: usize) -> Lists {
    let w = &st().watches[wi];
    Lists {
        base: w.base,
        count: [w.list[0].count, w.list[1].count],
    }
}

fn list_base(base: *mut u8, half: usize) -> *mut u8 {
    // SAFETY: inside the watch's mapping.
    unsafe { base.add(half * LIST_BYTES) }
}

fn index_cap() -> usize {
    INDEX_BYTES / 4
}

impl Lists {
    fn index(&self, half: usize) -> &'static mut [u32] {
        // SAFETY: the index area of `half` holds `count` offsets (within INDEX_BYTES / 4).
        unsafe {
            core::slice::from_raw_parts_mut(
                self.base.add(2 * LIST_BYTES + half * INDEX_BYTES) as *mut u32,
                self.count[half],
            )
        }
    }
    fn rec(&self, half: usize, off: u32) -> (&'static mut Rec, &'static [u8]) {
        // SAFETY: `off` came from this half's index; records are 8-aligned.
        unsafe {
            let p = list_base(self.base, half).add(off as usize);
            let r = &mut *(p as *mut Rec);
            let name = core::slice::from_raw_parts(p.add(REC), r.len as usize);
            (r, name)
        }
    }
}

/// Creates the server's kqueue (once): its descriptor, -1 on failure.
pub fn init() -> i32 {
    if st().kq < 0 {
        // SAFETY: plain system call.
        let kq = unsafe { kq::kqueue() };
        st().kq = kq;
        if kq >= 0 {
            // SAFETY: plain system call on our descriptor.
            unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
            user_event(kq::EV_ADD | kq::EV_CLEAR, 0);
        }
    }
    st().kq
}

fn kev(fd: i32, flags: u16, fflags: u32, udata: usize) -> bool {
    let kq = st().kq;
    let ev = kq::kevent {
        ident: fd as usize,
        filter: kq::EVFILT_VNODE,
        flags,
        fflags,
        data: 0,
        udata: udata as *mut libc::c_void,
    };
    // SAFETY: one change, no events out.
    unsafe { kq::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null()) == 0 }
}

/// The "more work" event: added once, triggered when a poll leaves work for the next one.
fn user_event(flags: u16, fflags: u32) {
    let ev = kq::kevent {
        ident: USER_IDENT,
        filter: kq::EVFILT_USER,
        flags,
        fflags,
        data: 0,
        udata: ptr::null_mut(),
    };
    let kq = st().kq;
    // SAFETY: one change, no events out.
    unsafe { kq::kevent(kq, &ev, 1, ptr::null_mut(), 0, ptr::null()) };
}

fn wake_later() {
    user_event(0, kq::NOTE_TRIGGER);
}

/// Changes below root `root` were or will be lost: an [`OVERFLOW`] goes out with the next poll.
fn note_lost(root: usize) {
    {
        let w = &mut st().watches[root];
        if !w.used || w.lost {
            return;
        }
        w.lost = true;
    }
    wake_later();
}

const DIR_NOTES: u32 = kq::NOTE_WRITE | kq::NOTE_DELETE | kq::NOTE_RENAME | kq::NOTE_ATTRIB;
const FILE_NOTES: u32 = kq::NOTE_WRITE | kq::NOTE_EXTEND | kq::NOTE_ATTRIB;
/// udata: watch index; bit 31 = a file of that watch.
const FILE_BIT: usize = 1 << 31;

fn alloc_watch() -> Option<usize> {
    let s = st();
    let i = s.watches.iter().position(|w| !w.used)?;
    let w = &mut s.watches[i];
    if w.base.is_null() {
        // SAFETY: anonymous private mapping, touched lazily.
        let p = unsafe {
            libc::mmap(
                ptr::null_mut(),
                REGION,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return None;
        }
        w.base = p as *mut u8;
    }
    w.used = true;
    w.cur = 0;
    w.list = [NO_LISTING, NO_LISTING];
    w.pending = false;
    w.dirs = 0;
    w.files = 0;
    w.lost = false;
    Some(i)
}

/// Opens `name` below directory `dfd` for events only.
fn open_evt(dfd: i32, name: &[u8]) -> i32 {
    let mut buf = [0u8; 1024];
    if name.len() >= buf.len() {
        return -1;
    }
    buf[..name.len()].copy_from_slice(name);
    // SAFETY: NUL-terminated name.
    unsafe {
        libc::openat(
            dfd,
            buf.as_ptr().cast(),
            kq::O_EVTONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW,
        )
    }
}

/// Reads directory `w` into listing half `half` (records + sorted index). False when it cannot.
fn scan(wi: usize, half: usize) -> bool {
    #[cfg(test)]
    if tests::FAIL_SCAN.load(core::sync::atomic::Ordering::Relaxed) {
        return false;
    }
    let s = st();
    let w = &mut s.watches[wi];
    w.list[half] = NO_LISTING;
    // SAFETY: a duplicate for fdopendir (which takes it over).
    let d = unsafe { libc::dup(w.fd) };
    if d < 0 {
        return false;
    }
    // SAFETY: our descriptor.
    let dir = unsafe { libc::fdopendir(d) };
    if dir.is_null() {
        // SAFETY: ours.
        unsafe { libc::close(d) };
        return false;
    }
    // SAFETY: the stream starts where the duplicate's offset is: rewind.
    unsafe { libc::rewinddir(dir) };
    let base = list_base(w.base, half);
    let mut used = 0usize;
    let mut count = 0usize;
    let mut truncated = false;
    loop {
        // SAFETY: our stream.
        let e = unsafe { libc::readdir(dir) };
        if e.is_null() {
            break;
        }
        // SAFETY: a valid dirent with a NUL-terminated name of d_namlen bytes.
        let name = unsafe {
            core::slice::from_raw_parts((*e).d_name.as_ptr() as *const u8, crate::host::d_namlen(e))
        };
        if name == b"." || name == b".." {
            continue;
        }
        let need = (REC + name.len() + 7) & !7;
        if used + need > LIST_BYTES || count >= index_cap() {
            truncated = true;
            break;
        }
        // SAFETY: stat is plain C data; all-zero is a valid value.
        let mut sb: libc::stat = unsafe { core::mem::zeroed() };
        let mut nbuf = [0u8; 1024];
        nbuf[..name.len()].copy_from_slice(name);
        // SAFETY: NUL-terminated name relative to our directory descriptor.
        if unsafe {
            libc::fstatat(
                w.fd,
                nbuf.as_ptr().cast(),
                &mut sb,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        } != 0
        {
            continue;
        }
        let r = Rec {
            hash: fnv(name),
            ino: sb.st_ino,
            size: sb.st_size as u64,
            mtime: sb.st_mtime * 1_000_000_000 + sb.st_mtime_nsec,
            ctime: sb.st_ctime * 1_000_000_000 + sb.st_ctime_nsec,
            mode: sb.st_mode as u32,
            flags: crate::host::st_flags(&sb),
            fd: -1,
            len: name.len() as u16,
            _pad: 0,
        };
        // SAFETY: inside the half's records area (checked above), 8-aligned.
        unsafe {
            ptr::write(base.add(used) as *mut Rec, r);
            ptr::copy_nonoverlapping(name.as_ptr(), base.add(used + REC), name.len());
            *(w.base.add(2 * LIST_BYTES + half * INDEX_BYTES) as *mut u32).add(count) = used as u32;
        }
        used += need;
        count += 1;
    }
    // SAFETY: our stream (closes the duplicate).
    unsafe { libc::closedir(dir) };
    w.list[half] = Listing {
        used,
        count,
        truncated,
    };
    let l = lists(wi);
    l.index(half).sort_unstable_by(|&a, &b| {
        let (ra, na) = l.rec(half, a);
        let (rb, nb) = l.rec(half, b);
        ra.hash.cmp(&rb.hash).then_with(|| na.cmp(nb))
    });
    true
}

fn is_dir(mode: u32) -> bool {
    mode & libc::S_IFMT as u32 == libc::S_IFDIR as u32
}
fn is_reg(mode: u32) -> bool {
    mode & libc::S_IFMT as u32 == libc::S_IFREG as u32
}

/// Watches the regular files of listing `half` that have no descriptor yet (budget allowing).
fn watch_files(wi: usize, half: usize) {
    let (filter, root, fd) = {
        let w = &st().watches[wi];
        (w.filter, w.root, w.fd)
    };
    if filter & CONTENT == 0 {
        return;
    }
    let l = lists(wi);
    for &off in l.index(half).iter() {
        let (r, name) = l.rec(half, off);
        if r.fd >= 0 || !is_reg(r.mode) {
            continue;
        }
        if st().file_fds >= MAX_FILE_FDS || st().watches[root].files >= ROOT_FILES {
            // the rest of this directory's files change unseen
            note_lost(root);
            return;
        }
        let f = open_evt(fd, name);
        if f < 0 {
            if is_out_of_fds() {
                note_lost(root);
                return;
            }
            continue;
        }
        if kev(f, kq::EV_ADD | kq::EV_CLEAR, FILE_NOTES, wi | FILE_BIT) {
            r.fd = f;
            st().file_fds += 1;
            st().watches[root].files += 1;
        } else {
            // SAFETY: ours.
            unsafe { libc::close(f) };
        }
    }
}

fn is_out_of_fds() -> bool {
    let e = crate::host::errno();
    e == libc::EMFILE || e == libc::ENFILE
}

fn close_rec_fd(wi: usize, r: &mut Rec) {
    if r.fd >= 0 {
        // SAFETY: ours (closing a descriptor drops its kevents).
        unsafe { libc::close(r.fd) };
        r.fd = -1;
        told_reset();
        let s = st();
        s.file_fds -= 1;
        let root = s.watches[wi].root;
        s.watches[root].files = s.watches[root].files.saturating_sub(1);
    }
}

/// Starts watching directory descriptor `dfd` below root `root` (a new watch, its first listing,
/// its subdirectories when the root watches a subtree). The watch takes `dfd`.
fn add_watch(
    token: u64,
    root: Option<usize>,
    dfd: i32,
    filter: u32,
    subtree: bool,
    prefix: &[u8],
) -> Option<usize> {
    if prefix.len() > PREFIX_MAX {
        // SAFETY: ours.
        unsafe { libc::close(dfd) };
        return None;
    }
    if let Some(r) = root
        && st().watches[r].dirs >= ROOT_DIRS
    {
        note_lost(r);
        // SAFETY: ours.
        unsafe { libc::close(dfd) };
        return None;
    }
    let Some(wi) = alloc_watch() else {
        if let Some(r) = root {
            note_lost(r);
        }
        // SAFETY: ours.
        unsafe { libc::close(dfd) };
        return None;
    };
    {
        let w = &mut st().watches[wi];
        w.token = token;
        w.root = root.unwrap_or(wi);
        w.fd = dfd;
        w.filter = filter;
        w.subtree = subtree;
        w.prefix[..prefix.len()].copy_from_slice(prefix);
        w.plen = prefix.len();
    }
    let r = st().watches[wi].root;
    st().watches[r].dirs += 1;
    if !kev(dfd, kq::EV_ADD | kq::EV_CLEAR, DIR_NOTES, wi) || !scan(wi, 0) {
        drop_watch(wi);
        if root.is_some() {
            note_lost(r);
        }
        return None;
    }
    if st().watches[wi].list[0].truncated {
        note_lost(r);
    }
    watch_files(wi, 0);
    if subtree {
        // its subdirectories are added by later polls, a batch at a time
        st().watches[wi].pending = true;
        wake_later();
    }
    Some(wi)
}

/// Adds the subdirectories of up to [`BATCH`] watches whose subtree is still pending; true when
/// some are left for the next poll.
fn add_pending() -> bool {
    let mut done = 0;
    for wi in 0..MAX_WATCHES {
        let half = {
            let w = &mut st().watches[wi];
            if !w.used || !w.pending {
                continue;
            }
            if done == BATCH {
                return true;
            }
            w.pending = false;
            w.cur
        };
        done += 1;
        let l = lists(wi);
        for &off in l.index(half).iter() {
            let (r, name) = l.rec(half, off);
            if is_dir(r.mode) {
                add_child(wi, name);
            }
        }
    }
    false
}

fn add_child(parent: usize, name: &[u8]) {
    let mut p = [0u8; PREFIX_MAX];
    let mut n = 0;
    let (token, root, filter, dfd) = {
        let w = &st().watches[parent];
        if w.plen > 0 {
            p[..w.plen].copy_from_slice(&w.prefix[..w.plen]);
            n = w.plen;
            if n < PREFIX_MAX {
                p[n] = b'/';
                n += 1;
            }
        }
        (w.token, w.root, w.filter, w.fd)
    };
    if n + name.len() > PREFIX_MAX {
        note_lost(root);
        return;
    }
    p[n..n + name.len()].copy_from_slice(name);
    n += name.len();
    let fd = open_evt(dfd, name);
    if fd >= 0 {
        add_watch(token, Some(root), fd, filter, true, &p[..n]);
    } else if is_out_of_fds() {
        note_lost(root);
    }
}

fn drop_watch(wi: usize) {
    let half = st().watches[wi].cur;
    let l = lists(wi);
    for &off in l.index(half).iter() {
        let (r, _) = l.rec(half, off);
        close_rec_fd(wi, r);
    }
    let root = st().watches[wi].root;
    if root != wi {
        let rw = &mut st().watches[root];
        rw.dirs = rw.dirs.saturating_sub(1);
    }
    let w = &mut st().watches[wi];
    if w.fd >= 0 {
        // SAFETY: ours.
        unsafe { libc::close(w.fd) };
    }
    let w = &mut st().watches[wi];
    w.fd = -1;
    w.used = false;
    w.token = 0;
    w.pending = false;
    w.list = [NO_LISTING, NO_LISTING];
    told_reset();
    // give the touched pages back
    // SAFETY: our mapping.
    unsafe { libc::madvise(w.base.cast(), REGION, libc::MADV_FREE) };
}

/// Drops the child watches of `root` whose prefix is `p` or below it.
fn drop_children(root: usize, p: &[u8]) {
    for i in 0..MAX_WATCHES {
        let below = {
            let w = &st().watches[i];
            let q = &w.prefix[..w.plen];
            w.used
                && w.root == root
                && i != root
                && (q == p || (q.len() > p.len() && q.starts_with(p) && q[p.len()] == b'/'))
        };
        if below {
            drop_watch(i);
        }
    }
}

/// Watches directory descriptor `dir_fd` (the server's own, not taken) for `token` (the server's
/// directory object). Once per token: later calls only return 0. 0 = watched; -1 = cannot be
/// watched now and the caller reports it to the reader; -2 = cannot be watched, and its reader
/// was told less than [`TOLD_INTERVAL_NS`] ago: the caller reports nothing, and the timer tells
/// the reader (an [`OVERFLOW`] through `poll`) once the interval is over. Every read tries again,
/// since running out of descriptors or watches may pass.
pub fn add(token: u64, dir_fd: i32, filter: u32, subtree: bool) -> i32 {
    if init() < 0 {
        return -1;
    }
    if st().watches.iter().any(|w| w.used && w.token == token) {
        return 0;
    }
    // our own descriptor for the root (the server's may be closed before it tells us)
    let fd = open_evt(dir_fd, b".");
    st().in_add = true;
    let ok = fd >= 0 && add_watch(token, None, fd, filter, subtree, b"").is_some();
    st().in_add = false;
    if ok {
        told_forget(token);
        return 0;
    }
    told_failed(token, now_ns())
}

/// Root `token` could not be watched at `now`: -1 (tell its reader now) or -2 (told recently:
/// the timer tells a waiting reader when the interval is over).
fn told_failed(token: u64, now: u64) -> i32 {
    let Some(t) = told().iter_mut().find(|t| t.token == token) else {
        // a new failure: told at once. A table that cannot grow (its mapping failed, or 2^20
        // failed roots) cannot remember the root, so it is told on every read, as before the
        // table: accepted, since a timer could not tell a root nobody remembers.
        told_push(Told {
            token,
            at: now,
            next: now + TOLD_INTERVAL_NS,
            waiting: false,
        });
        return -1;
    };
    if now >= t.next {
        t.at = now;
        t.next = now + TOLD_INTERVAL_NS;
        t.waiting = false;
        return -1;
    }
    let due = t.next;
    t.waiting = true;
    if !told_arm(due, now) {
        // no timer: nobody would tell a waiting reader, so tell it now
        let t = told().iter_mut().find(|t| t.token == token).unwrap();
        t.waiting = false;
        t.at = now;
        t.next = now + TOLD_INTERVAL_NS;
        return -1;
    }
    -2
}

fn told_forget(token: u64) {
    let n = st().ntold;
    if let Some(i) = told().iter().position(|t| t.token == token) {
        // SAFETY: both records inside the mapping (swap-remove).
        unsafe { st().told.add(i).write(st().told.add(n - 1).read()) };
        st().ntold = n - 1;
    }
}

/// The telling timer fired: readers waiting on a failed root hear it now (an [`OVERFLOW`]);
/// the timer is armed again for those not yet due.
fn told_due(cb: Report) {
    st().timer_due = 0;
    let now = now_ns();
    let mut due = u64::MAX;
    let mut i = 0;
    while i < st().ntold {
        let token = {
            let t = &mut told()[i];
            i += 1;
            if !t.waiting {
                continue;
            }
            if t.next > now {
                due = due.min(t.next);
                continue;
            }
            t.waiting = false;
            t.at = now;
            t.next = now + TOLD_INTERVAL_NS;
            t.token
        };
        // SAFETY: the server's callback; no name (dir_destroy forgets the token first).
        unsafe { cb(token, OVERFLOW, 0, ptr::null(), 0) };
    }
    if due != u64::MAX && !told_arm(due, now) {
        // no timer: nobody would tell the readers still waiting, so tell them now
        let mut i = 0;
        while i < st().ntold {
            let token = {
                let t = &mut told()[i];
                i += 1;
                if !t.waiting {
                    continue;
                }
                t.waiting = false;
                t.at = now;
                t.next = now + TOLD_INTERVAL_NS;
                t.token
            };
            // SAFETY: as above.
            unsafe { cb(token, OVERFLOW, 0, ptr::null(), 0) };
        }
    }
}

/// Stops every watch of `token` (and forgets that it could not be watched).
pub fn remove(token: u64) {
    for i in 0..MAX_WATCHES {
        if st().watches[i].used && st().watches[i].token == token {
            drop_watch(i);
        }
    }
    told_forget(token);
}

/// A reported change: `(token, action, cookie, path below the watched directory)`.
pub type Report =
    unsafe extern "C" fn(token: u64, action: u32, cookie: u32, name: *const u8, len: u32);

fn emit(cb: Report, wi: usize, action: u32, cookie: u32, name: &[u8]) {
    let mut p = [0u8; PREFIX_MAX + 1024];
    let mut n = 0;
    let token = {
        let w = &st().watches[wi];
        if w.plen > 0 {
            p[..w.plen].copy_from_slice(&w.prefix[..w.plen]);
            n = w.plen;
            p[n] = b'/';
            n += 1;
        }
        w.token
    };
    let l = name.len().min(p.len() - n);
    p[n..n + l].copy_from_slice(&name[..l]);
    n += l;
    // SAFETY: the server's callback with our buffer (it does not call back into this module).
    unsafe { cb(token, action, cookie, p.as_ptr(), n as u32) };
}

fn wants(filter: u32, mode: u32) -> u32 {
    filter & if is_dir(mode) { NAME_DIR } else { NAME_FILE }
}

/// Whether a file whose status went from `ro` to (size, mtime, ctime, mode, flags) changed in a
/// way the filter reports.
fn modified(
    ro: &Rec,
    size: u64,
    mtime: i64,
    ctime: i64,
    mode: u32,
    flags: u32,
    filter: u32,
) -> bool {
    let content = ro.size != size || ro.mtime != mtime;
    // an attribute write that changes nothing (chmod to the same mode) still moves the change
    // time, as Windows still reports it
    let attrs = ro.mode != mode || ro.flags != flags || (!content && ro.ctime != ctime);
    (content && filter & (SIZE | LAST_WRITE) != 0)
        || (attrs && filter & (ATTRIBUTES | SECURITY) != 0)
}

/// A watched file of watch `wi` (descriptor `fd`) changed: reads that one file's status.
fn file_changed(wi: usize, fd: i32, cb: Report) {
    let (used, half, filter) = {
        let w = &st().watches[wi];
        (w.used, w.cur, w.filter)
    };
    if !used {
        return;
    }
    let l = lists(wi);
    let Some(&off) = l.index(half).iter().find(|&&o| l.rec(half, o).0.fd == fd) else {
        return;
    };
    let (r, name) = l.rec(half, off);
    // SAFETY: stat is plain C data; all-zero is a valid value.
    let mut sb: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: our descriptor.
    if unsafe { libc::fstat(fd, &mut sb) } != 0 {
        return;
    }
    let size = sb.st_size as u64;
    let mtime = sb.st_mtime * 1_000_000_000 + sb.st_mtime_nsec;
    let ctime = sb.st_ctime * 1_000_000_000 + sb.st_ctime_nsec;
    let (mode, flags) = (sb.st_mode as u32, crate::host::st_flags(&sb));
    let want = modified(r, size, mtime, ctime, mode, flags, filter);
    r.size = size;
    r.mtime = mtime;
    r.ctime = ctime;
    r.mode = mode;
    r.flags = flags;
    if want {
        emit(cb, wi, MODIFIED, 0, name);
    }
}

/// Reads watch `wi` again and reports its changes.
fn rescan(wi: usize, cb: Report) {
    let old = st().watches[wi].cur;
    let new = old ^ 1;
    if !scan(wi, new) {
        return;
    }
    let l = lists(wi);
    let (oi, ni) = (l.index(old), l.index(new));
    let mut prefix = [0u8; PREFIX_MAX];
    let (filter, root, plen, truncated, wsubtree, pending) = {
        let w = &st().watches[wi];
        prefix[..w.plen].copy_from_slice(&w.prefix[..w.plen]);
        (
            w.filter,
            w.root,
            w.plen,
            w.list[old].truncated || w.list[new].truncated,
            w.subtree,
            w.pending,
        )
    };
    // a cut listing does not say which subdirectories went: the subtree is left as it is
    let subtree = wsubtree && !truncated;
    // a new subdirectory of a watch whose subdirectories are still to be added is added with them
    // (add_pending reads the current listing): adding it here too would watch it twice
    // more names gone or new than the rename pairing holds, or a listing cut short: the changes
    // are not reported one by one (their order and pairing would be wrong) but as an overflow
    let quiet = truncated || {
        let (mut a, mut b, mut gone, mut fresh) = (0, 0, 0, 0);
        while a < oi.len() || b < ni.len() {
            let ord = if a == oi.len() {
                core::cmp::Ordering::Greater
            } else if b == ni.len() {
                core::cmp::Ordering::Less
            } else {
                let (ra, na) = l.rec(old, oi[a]);
                let (rb, nb) = l.rec(new, ni[b]);
                ra.hash.cmp(&rb.hash).then_with(|| na.cmp(nb))
            };
            match ord {
                core::cmp::Ordering::Less => (a, gone) = (a + 1, gone + 1),
                core::cmp::Ordering::Greater => (b, fresh) = (b + 1, fresh + 1),
                core::cmp::Ordering::Equal => (a, b) = (a + 1, b + 1),
            }
        }
        gone > 64 || fresh > 64
    };
    if quiet {
        note_lost(root);
    }
    let emit = |cb: Report, wi: usize, action: u32, cookie: u32, name: &[u8]| {
        if !quiet {
            emit(cb, wi, action, cookie, name);
        }
    };
    // merge the two sorted listings: (hash, name)
    let (mut a, mut b) = (0, 0);
    // removed records whose inode may come back under another name (rename pairing)
    let mut gone: [u32; 64] = [0; 64];
    let mut ngone = 0;
    // new records not yet reported (paired with `gone` after the merge)
    let mut fresh: [u32; 64] = [0; 64];
    let mut nfresh = 0;
    while a < oi.len() || b < ni.len() {
        let ord = if a == oi.len() {
            core::cmp::Ordering::Greater
        } else if b == ni.len() {
            core::cmp::Ordering::Less
        } else {
            let (ra, na) = l.rec(old, oi[a]);
            let (rb, nb) = l.rec(new, ni[b]);
            ra.hash.cmp(&rb.hash).then_with(|| na.cmp(nb))
        };
        match ord {
            core::cmp::Ordering::Less => {
                // gone
                let (r, name) = l.rec(old, oi[a]);
                close_rec_fd(wi, r);
                if is_dir(r.mode) && subtree {
                    let mut p = [0u8; PREFIX_MAX];
                    let mut n = 0;
                    if plen > 0 {
                        p[..plen].copy_from_slice(&prefix[..plen]);
                        n = plen + 1;
                        p[plen] = b'/';
                    }
                    if n + name.len() <= PREFIX_MAX {
                        p[n..n + name.len()].copy_from_slice(name);
                        drop_children(root, &p[..n + name.len()]);
                    }
                }
                if ngone < gone.len() {
                    gone[ngone] = oi[a];
                    ngone += 1;
                } else if wants(filter, r.mode) != 0 {
                    emit(cb, wi, REMOVED, 0, name);
                }
                a += 1;
            }
            core::cmp::Ordering::Greater => {
                // new (a rename when a gone record has its inode: paired below)
                let (r, name) = l.rec(new, ni[b]);
                if nfresh < fresh.len() {
                    fresh[nfresh] = ni[b];
                    nfresh += 1;
                } else if wants(filter, r.mode) != 0 {
                    emit(cb, wi, ADDED, 0, name);
                }
                if is_dir(r.mode) && subtree && !pending {
                    add_child(wi, name);
                }
                b += 1;
            }
            core::cmp::Ordering::Equal => {
                let (ro, name) = l.rec(old, oi[a]);
                let (rn, _) = l.rec(new, ni[b]);
                // the file watch carries over
                rn.fd = ro.fd;
                ro.fd = -1;
                if ro.ino != rn.ino {
                    // replaced under the same name
                    close_rec_fd(wi, rn);
                    if wants(filter, rn.mode) != 0 {
                        emit(cb, wi, REMOVED, 0, name);
                        emit(cb, wi, ADDED, 0, name);
                    }
                } else if !is_dir(rn.mode)
                    && modified(ro, rn.size, rn.mtime, rn.ctime, rn.mode, rn.flags, filter)
                {
                    emit(cb, wi, MODIFIED, 0, name);
                }
                a += 1;
                b += 1;
            }
        }
    }
    for f in fresh.iter().take(nfresh) {
        let (r, name) = l.rec(new, *f);
        let mut renamed = false;
        for g in gone.iter_mut().take(ngone) {
            if *g == u32::MAX {
                continue;
            }
            let (gr, gname) = l.rec(old, *g);
            if gr.ino == r.ino {
                if wants(filter, r.mode) != 0 {
                    let c = st().cookie.wrapping_add(1).max(1);
                    st().cookie = c;
                    emit(cb, wi, RENAMED_OLD, c, gname);
                    emit(cb, wi, RENAMED_NEW, c, name);
                }
                *g = u32::MAX;
                renamed = true;
                break;
            }
        }
        if !renamed && wants(filter, r.mode) != 0 {
            emit(cb, wi, ADDED, 0, name);
        }
    }
    for g in gone.iter().take(ngone) {
        if *g == u32::MAX {
            continue;
        }
        let (r, name) = l.rec(old, *g);
        if wants(filter, r.mode) != 0 {
            emit(cb, wi, REMOVED, 0, name);
        }
    }
    let used = {
        let w = &mut st().watches[wi];
        if w.used {
            w.cur = new;
        }
        w.used
    };
    if used {
        watch_files(wi, new);
    }
}

/// The kqueue is readable: reads every pending event, reads each changed directory again and
/// reports through `cb`. Returns the number of directories read again.
pub fn poll(cb: Report) -> u32 {
    let kq = st().kq;
    if kq < 0 {
        return 0;
    }
    // SAFETY: kevent is plain C data; an all-zero array is a valid value.
    let mut evs: [kq::kevent; 64] = unsafe { core::mem::zeroed() };
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let mut dirty = [false; MAX_WATCHES];
    let mut n_dirty = 0u32;
    // files whose own event came in: (watch, descriptor)
    let mut files: [(u32, i32); 256] = [(0, -1); 256];
    let mut nfiles = 0;
    let mut timer = false;
    loop {
        // SAFETY: our kqueue and buffer.
        let n = unsafe {
            kq::kevent(
                kq,
                ptr::null(),
                0,
                evs.as_mut_ptr(),
                evs.len() as i32,
                &zero,
            )
        };
        if n <= 0 {
            break;
        }
        for e in &evs[..n as usize] {
            if e.filter == kq::EVFILT_TIMER {
                timer = true;
                continue;
            }
            if e.filter != kq::EVFILT_VNODE {
                continue; // the "more work" event: the batch below
            }
            let wi = (e.udata as usize) & !FILE_BIT;
            if wi >= MAX_WATCHES || !st().watches[wi].used || dirty[wi] {
                continue;
            }
            if (e.udata as usize) & FILE_BIT != 0 && nfiles < files.len() {
                files[nfiles] = (wi as u32, e.ident as i32);
                nfiles += 1;
            } else {
                dirty[wi] = true;
                n_dirty += 1;
            }
        }
        if (n as usize) < evs.len() {
            break;
        }
    }
    for (wi, d) in dirty.iter().enumerate() {
        if *d && st().watches[wi].used {
            rescan(wi, cb);
        }
    }
    // a file event of a directory read again above is in its new listing already
    for &(wi, fd) in &files[..nfiles] {
        if !dirty[wi as usize] {
            file_changed(wi as usize, fd, cb);
        }
    }
    if add_pending() {
        wake_later();
    }
    if timer {
        told_due(cb);
    }
    for wi in 0..MAX_WATCHES {
        let token = {
            let w = &mut st().watches[wi];
            if !(w.used && w.lost && w.root == wi) {
                continue;
            }
            w.lost = false;
            w.token
        };
        // SAFETY: the server's callback; no name.
        unsafe { cb(token, OVERFLOW, 0, ptr::null(), 0) };
    }
    n_dirty
}

/// `vmm_fsw_add`: watch the server's directory object `token` through its descriptor `dir_fd`
/// with Windows' `filter` (`FILE_NOTIFY_CHANGE_*`) and `subtree`. Returns the kqueue descriptor
/// the server must poll (the same every time); -1 when the directory cannot be watched now (the
/// server reports an overflow to the reader; its next read tries again); -2 when it cannot be
/// watched and its reader was told within the last second (the server reports nothing: the
/// timer tells the reader through `vmm_fsw_poll`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fsw_add(token: u64, dir_fd: i32, filter: u32, subtree: i32) -> i32 {
    match add(token, dir_fd, filter, subtree != 0) {
        0 => st().kq,
        r => r,
    }
}

/// `vmm_fsw_queue`: the kqueue the server polls (made on first use), -1 when there is none.
/// The server polls it even before a watch succeeds: the timer that tells a failed root's reader
/// comes through it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fsw_queue() -> i32 {
    init()
}

/// `vmm_fsw_remove`: the directory object `token` is going away.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fsw_remove(token: u64) {
    remove(token);
}

/// `vmm_fsw_poll`: the kqueue is readable; changes are reported through `report`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_fsw_poll(report: Option<Report>) -> u32 {
    match report {
        Some(cb) => poll(cb),
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static GOT: Mutex<Vec<(u64, u32, bool, String)>> = Mutex::new(Vec::new());
    /// Fault injection: every directory read fails (as dup() with EMFILE).
    pub static FAIL_SCAN: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);

    unsafe extern "C" fn rec(token: u64, action: u32, cookie: u32, name: *const u8, len: u32) {
        let s: &[u8] = if name.is_null() {
            &[]
        } else {
            // SAFETY: `emit` passes its local buffer, valid for `len` bytes for the duration of the callback.
            unsafe { core::slice::from_raw_parts(name, len as usize) }
        };
        GOT.lock().unwrap().push((
            token,
            action,
            cookie != 0,
            String::from_utf8_lossy(s).into_owned(),
        ));
    }

    /// Unmaps every watch's region once no watch is in use. The server keeps them for reuse (no allocation
    /// while it runs), so a test that watched [`ROOT_DIRS`] directories would leave ~1024 regions of
    /// [`REGION`] (~14 GB, private and accountable) in the test process, which every fork made by
    /// another test in it (tz.rs in_child; posix_spawn under qemu-user) is charged for.
    fn unmap_regions() {
        for w in st().watches.iter_mut() {
            assert!(!w.used);
            if !w.base.is_null() {
                // SAFETY: the region alloc_watch mapped, no watch uses it.
                assert_eq!(unsafe { libc::munmap(w.base.cast(), REGION) }, 0);
                w.base = ptr::null_mut();
            }
        }
    }

    fn drain() -> Vec<(u32, bool, String)> {
        std::thread::sleep(std::time::Duration::from_millis(20));
        poll(rec);
        GOT.lock()
            .unwrap()
            .drain(..)
            .map(|(_, a, c, n)| (a, c, n))
            .collect()
    }

    #[test]
    fn names_renames_modifications_and_subtrees() {
        use std::os::fd::AsRawFd;
        let d = std::env::temp_dir().join(format!("fsw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("keep.txt"), b"x").unwrap();
        let f = std::fs::File::open(&d).unwrap();
        let all = NAME_FILE | NAME_DIR | SIZE | LAST_WRITE | ATTRIBUTES;
        assert!(vmm_fsw_add(7, f.as_raw_fd(), all, 1) >= 0);
        std::fs::write(d.join("a.txt"), b"1").unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "a.txt".into())]);
        std::fs::rename(d.join("a.txt"), d.join("b.txt")).unwrap();
        assert_eq!(
            drain(),
            vec![
                (RENAMED_OLD, true, "a.txt".into()),
                (RENAMED_NEW, true, "b.txt".into())
            ]
        );
        std::fs::write(d.join("keep.txt"), b"longer").unwrap();
        assert_eq!(drain(), vec![(MODIFIED, false, "keep.txt".into())]);
        std::fs::write(d.join("sub").join("deep.txt"), b"1").unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "sub/deep.txt".into())]);
        std::fs::remove_file(d.join("b.txt")).unwrap();
        assert_eq!(drain(), vec![(REMOVED, false, "b.txt".into())]);
        std::fs::create_dir(d.join("sub2")).unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "sub2".into())]);
        std::fs::write(d.join("sub2").join("x"), b"1").unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "sub2/x".into())]);
        vmm_fsw_remove(7);
        std::fs::write(d.join("after.txt"), b"1").unwrap();
        assert_eq!(drain(), vec![]);
        assert!(st().watches.iter().all(|w| !w.used));
        let _ = std::fs::remove_dir_all(&d);

        // more than 64 new names at once, and a subtree past its root budget: one overflow each
        let d = std::env::temp_dir().join(format!("fsw2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = std::fs::File::open(&d).unwrap();
        assert!(vmm_fsw_add(8, f.as_raw_fd(), NAME_FILE, 0) >= 0);
        for i in 0..100 {
            std::fs::write(d.join(format!("n{i}")), b"").unwrap();
        }
        assert_eq!(drain(), vec![(OVERFLOW, false, String::new())]);
        vmm_fsw_remove(8);
        for i in 0..(ROOT_DIRS + 8) {
            std::fs::create_dir(d.join(format!("d{i}"))).unwrap();
        }
        assert!(vmm_fsw_add(9, f.as_raw_fd(), NAME_DIR, 1) >= 0);
        let mut got = Vec::new();
        for _ in 0..(ROOT_DIRS as usize / BATCH + 4) {
            got.extend(drain());
        }
        assert_eq!(got, vec![(OVERFLOW, false, String::new())]);
        let root = st()
            .watches
            .iter()
            .position(|w| w.used && w.token == 9)
            .unwrap();
        assert_eq!(st().watches[root].dirs, ROOT_DIRS);
        vmm_fsw_remove(9);
        assert!(st().watches.iter().all(|w| !w.used));
        unmap_regions();
        // a directory that cannot be watched: told at once, then at most once a second (the timer
        // tells a waiting reader), tried again by every read
        assert_eq!(vmm_fsw_add(10, -1, NAME_FILE, 0), -1);
        assert_eq!(vmm_fsw_add(10, -1, NAME_FILE, 0), -2);
        assert_eq!(vmm_fsw_add(10, -1, NAME_FILE, 0), -2);
        assert_eq!(drain(), vec![], "not told again within the second");
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(drain(), vec![(OVERFLOW, false, String::new())]);
        assert_eq!(
            vmm_fsw_add(10, -1, NAME_FILE, 0),
            -2,
            "just told by the timer"
        );
        // a watch given back: the waiting reader is told early, once the floor after its last
        // telling is over (not at once: a busy tree gives descriptors back all the time)
        assert!(vmm_fsw_add(12, f.as_raw_fd(), NAME_FILE, 0) >= 0);
        vmm_fsw_remove(12);
        assert_eq!(vmm_fsw_add(10, -1, NAME_FILE, 0), -2);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(drain(), vec![(OVERFLOW, false, String::new())]);
        // it can be watched now: forgotten
        assert_eq!(vmm_fsw_add(10, f.as_raw_fd(), NAME_FILE, 0), st().kq);
        assert!(told().iter().all(|t| t.token != 10));
        vmm_fsw_remove(10);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        assert_eq!(drain(), vec![], "the pending telling went with the watch");

        // add's own rollback (the directory opens, its read fails) gives nothing back: told once,
        // then not again within the second
        FAIL_SCAN.store(true, core::sync::atomic::Ordering::Relaxed);
        assert_eq!(vmm_fsw_add(13, f.as_raw_fd(), NAME_FILE, 0), -1);
        assert_eq!(vmm_fsw_add(13, f.as_raw_fd(), NAME_FILE, 0), -2);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(
            vmm_fsw_add(13, f.as_raw_fd(), NAME_FILE, 0),
            -2,
            "past the floor: still not told"
        );
        // a real release: told early, but not within the floor of its last telling
        assert!(st().watches.iter().all(|w| !w.used));
        FAIL_SCAN.store(false, core::sync::atomic::Ordering::Relaxed);
        assert!(vmm_fsw_add(14, f.as_raw_fd(), NAME_FILE, 0) >= 0);
        vmm_fsw_remove(14);
        FAIL_SCAN.store(true, core::sync::atomic::Ordering::Relaxed);
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(
            drain(),
            vec![(OVERFLOW, false, String::new())],
            "the waiting reader is told after the floor"
        );
        assert_eq!(vmm_fsw_add(13, f.as_raw_fd(), NAME_FILE, 0), -2);
        FAIL_SCAN.store(false, core::sync::atomic::Ordering::Relaxed);
        vmm_fsw_remove(13);
        assert_eq!(st().ntold, 0);
        let _ = std::fs::remove_dir_all(&d);

        // a subdirectory made before the subtree's first batch is watched once, not twice
        let d = std::env::temp_dir().join(format!("fsw3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("s1")).unwrap();
        let f = std::fs::File::open(&d).unwrap();
        assert!(vmm_fsw_add(11, f.as_raw_fd(), NAME_FILE | NAME_DIR, 1) >= 0);
        std::fs::create_dir(d.join("s2")).unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "s2".into())]);
        let watched = |pfx: &[u8]| {
            st().watches
                .iter()
                .filter(|w| w.used && w.token == 11 && &w.prefix[..w.plen] == pfx)
                .count()
        };
        assert_eq!((watched(b"s1"), watched(b"s2")), (1, 1));
        std::fs::write(d.join("s2").join("y"), b"1").unwrap();
        assert_eq!(drain(), vec![(ADDED, false, "s2/y".into())]);
        vmm_fsw_remove(11);
        assert!(st().watches.iter().all(|w| !w.used));
        unmap_regions();
        let _ = std::fs::remove_dir_all(&d);
    }
}
