// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! kqueue on the Linux test host: an emulation over epoll of the filters vmmate-server and
//! vmmate-ntmem use (libkqueue's design, cut down), so their kqueue code runs unchanged in the
//! Linux tests. Never linked into an engine (the product is macOS, where [super::super] re-exports
//! libc's own kqueue).
//!
//! A kqueue is an epoll descriptor. Each registered event (kq, filter, ident) is a slot in one
//! fixed table under a spin lock (no allocation; the lock is never held across a wait); the slot's
//! index and generation are the epoll data. Per filter:
//! - READ: the descriptor itself in the epoll set, level-triggered (EPOLLET with EV_CLEAR);
//!   `data` is FIONREAD, EV_EOF when the peer hung up.
//! - TIMER: a timerfd (CLOCK_MONOTONIC); milliseconds unless NOTE_SECONDS, NOTE_USECONDS or
//!   NOTE_NSECONDS; periodic unless EV_ONESHOT; EV_ADD on an armed timer re-arms that timerfd;
//!   `data` is the number of expirations. NOTE_CRITICAL (no coalescing) has no Linux meaning.
//! - PROC (NOTE_EXIT only): a pidfd; delivered once (as Darwin, the event goes after the exit);
//!   ESRCH when the process is gone.
//! - SIGNAL: one eventfd per signal for the whole process (made once, never closed), which a
//!   process-wide handler counts into; a delivery's count goes to every kqueue's event for that
//!   signal. The first event of a signal replaces its disposition (Darwin reports even ignored
//!   signals; here the handler keeps the signal from killing the process), and the old disposition
//!   comes back when the signal's last event goes. `data` is the count. A waiter blocked on one
//!   kqueue may sleep through a count another kqueue's call read first and sees it at its next call
//!   (vmmate-server watches its signals from one kqueue).
//! - USER: an eventfd; NOTE_TRIGGER (with or without EV_ADD) triggers it, EV_CLEAR resets it when
//!   delivered, without EV_CLEAR it stays triggered.
//! - VNODE: one inotify descriptor per kqueue (a user may hold only 128-1024 of them), each event
//!   an inotify watch of `/proc/self/fd/<ident>`, so the watched inode is the open descriptor's (two
//!   events on one inode share a watch); drained notes wait on their events for the next call:
//!   NOTE_WRITE (an entry created, removed or renamed; a write to a
//!   file), NOTE_EXTEND (a write to a file), NOTE_ATTRIB, NOTE_DELETE (the last link gone),
//!   NOTE_RENAME. Darwin drops an event when its descriptor closes; here the descriptor's inode is
//!   checked at delivery, and a closed or reused descriptor drops the event silently.
//!
//! A closed kqueue's events (and its inotify descriptor) go when a later `kqueue()` gets the same
//! descriptor number, or when a table is full and a sweep finds its descriptor closed (a closed
//! epoll descriptor takes its registrations with it; the slots and their descriptors are freed then).

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};

#[allow(
    non_camel_case_types,
    reason = "libc's name for it, so call sites read the same on both hosts"
)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct kevent {
    pub ident: usize,
    pub filter: i16,
    pub flags: u16,
    pub fflags: u32,
    pub data: isize,
    pub udata: *mut libc::c_void,
}

pub const EVFILT_READ: i16 = -1;
pub const EVFILT_VNODE: i16 = -4;
pub const EVFILT_PROC: i16 = -5;
pub const EVFILT_SIGNAL: i16 = -6;
pub const EVFILT_TIMER: i16 = -7;
pub const EVFILT_USER: i16 = -10;

pub const EV_ADD: u16 = 0x1;
pub const EV_DELETE: u16 = 0x2;
pub const EV_ONESHOT: u16 = 0x10;
pub const EV_CLEAR: u16 = 0x20;
pub const EV_RECEIPT: u16 = 0x40;
pub const EV_ERROR: u16 = 0x4000;
pub const EV_EOF: u16 = 0x8000;

pub const NOTE_TRIGGER: u32 = 0x0100_0000;
pub const NOTE_EXIT: u32 = 0x8000_0000;
pub const NOTE_SECONDS: u32 = 0x1;
pub const NOTE_USECONDS: u32 = 0x2;
pub const NOTE_NSECONDS: u32 = 0x4;
pub const NOTE_CRITICAL: u32 = 0x20;
pub const NOTE_DELETE: u32 = 0x1;
pub const NOTE_WRITE: u32 = 0x2;
pub const NOTE_EXTEND: u32 = 0x4;
pub const NOTE_ATTRIB: u32 = 0x8;
pub const NOTE_RENAME: u32 = 0x20;

/// Linux has no event-only open: a read-only one (inotify watches the inode either way).
pub const O_EVTONLY: i32 = libc::O_RDONLY;

/// Events over every kqueue (fswatch alone may hold 2048 directories and 4096 files).
const SLOTS: usize = 8192;

#[derive(Clone, Copy)]
struct Slot {
    /// the kqueue (epoll) descriptor; -1: free
    kq: i32,
    filter: i16,
    /// EV_ONESHOT and EV_CLEAR as registered
    flags: u16,
    ident: usize,
    /// the registered notes (VNODE), USER's stored flags
    fflags: u32,
    udata: usize,
    /// timerfd, pidfd or eventfd (SIGNAL: the signal's shared one); the inotify watch for VNODE;
    /// -1 for READ
    aux: i32,
    /// VNODE: notes read from inotify, not yet delivered; SIGNAL: the count not yet delivered
    pending: u32,
    generation: u32,
    /// VNODE: the watched descriptor's inode when it was added
    dev: u64,
    ino: u64,
}

const FREE: Slot = Slot {
    kq: -1,
    filter: 0,
    flags: 0,
    ident: 0,
    fflags: 0,
    udata: 0,
    aux: -1,
    pending: 0,
    generation: 0,
    dev: 0,
    ino: 0,
};

struct Table {
    lock: AtomicBool,
    /// one past the highest slot ever used (scans stop there)
    high: UnsafeCell<usize>,
    slots: UnsafeCell<[Slot; SLOTS]>,
}

// SAFETY: `slots` and `high` are reached only through `with`, under `lock`.
unsafe impl Sync for Table {}

static TABLE: Table = Table {
    lock: AtomicBool::new(false),
    high: UnsafeCell::new(0),
    slots: UnsafeCell::new([FREE; SLOTS]),
};
static GEN: AtomicU32 = AtomicU32::new(1);

/// Per kqueue, its inotify descriptor: (kq, inotify fd), kq -1 when free. Reached only under
/// the table's lock (`ino_fds`).
const KQS: usize = 64;
struct InoFds(UnsafeCell<[(i32, i32); KQS]>);
// SAFETY: reached only through `ino_fds`, under TABLE's lock.
unsafe impl Sync for InoFds {}
static INO: InoFds = InoFds(UnsafeCell::new([(-1, -1); KQS]));
/// The epoll data of a kqueue's inotify descriptor (slot keys never reach it).
const INO_KEY: u64 = u64::MAX;

#[allow(clippy::mut_from_ref, reason = "only under TABLE's lock, see InoFds")]
fn ino_fds() -> &'static mut [(i32, i32); KQS] {
    // SAFETY: callers hold TABLE's lock (they run inside `with`).
    unsafe { &mut *INO.0.get() }
}

/// The inotify descriptor of `kq`, made (and added to its epoll set) on first use.
fn ino_fd(kq: i32) -> Result<i32, i32> {
    let t = ino_fds();
    if let Some(&(_, fd)) = t.iter().find(|e| e.0 == kq) {
        return Ok(fd);
    }
    let e = t.iter_mut().find(|e| e.0 < 0).ok_or(libc::ENOMEM)?;
    // SAFETY: plain call.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    if fd < 0 {
        return Err(errno());
    }
    if let Err(err) = epoll_add(kq, fd, libc::EPOLLIN as u32, INO_KEY) {
        close(fd);
        return Err(err);
    }
    *e = (kq, fd);
    Ok(fd)
}

/// Per signal, the process's one eventfd its handler counts into (-1: none yet). Made once and never
/// closed, so the handler never writes to a descriptor that was closed and reused.
static SIGFD: [AtomicI32; 65] = [const { AtomicI32::new(-1) }; 65];

/// Per signal, its disposition before its first event replaced it (restored when its last event
/// goes). Reached only under the table's lock (`old_actions`).
struct OldActions(UnsafeCell<[(bool, core::mem::MaybeUninit<libc::sigaction>); 65]>);
// SAFETY: reached only through `old_actions`, under TABLE's lock.
unsafe impl Sync for OldActions {}
static OLDSA: OldActions = OldActions(UnsafeCell::new(
    [const { (false, core::mem::MaybeUninit::uninit()) }; 65],
));

#[allow(
    clippy::mut_from_ref,
    reason = "only under TABLE's lock, see OldActions"
)]
fn old_actions() -> &'static mut [(bool, core::mem::MaybeUninit<libc::sigaction>); 65] {
    // SAFETY: callers hold TABLE's lock (they run inside `with`).
    unsafe { &mut *OLDSA.0.get() }
}

fn with<R>(f: impl FnOnce(&mut [Slot; SLOTS], &mut usize) -> R) -> R {
    let mut spins = 0u32;
    while TABLE
        .lock
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins += 1;
        if spins.is_multiple_of(64) {
            // SAFETY: plain call.
            unsafe { libc::sched_yield() };
        } else {
            core::hint::spin_loop();
        }
    }
    // SAFETY: the lock is held, so these are the only references.
    let r = unsafe { f(&mut *TABLE.slots.get(), &mut *TABLE.high.get()) };
    TABLE.lock.store(false, Ordering::Release);
    r
}

fn errno() -> i32 {
    super::errno()
}

fn close(fd: i32) {
    if fd >= 0 {
        // SAFETY: an emulator-owned descriptor.
        unsafe { libc::close(fd) };
    }
}

fn key(i: usize, generation: u32) -> u64 {
    (generation as u64) << 32 | i as u64
}

fn epoll_add(kq: i32, fd: i32, events: u32, k: u64) -> Result<(), i32> {
    let mut ev = libc::epoll_event { events, u64: k };
    // SAFETY: `ev` is a live local.
    if unsafe { libc::epoll_ctl(kq, libc::EPOLL_CTL_ADD, fd, &mut ev) } == 0 {
        return Ok(());
    }
    if errno() != libc::EEXIST {
        return Err(errno());
    }
    // SAFETY: as above.
    if unsafe { libc::epoll_ctl(kq, libc::EPOLL_CTL_MOD, fd, &mut ev) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

fn eventfd() -> Result<i32, i32> {
    // SAFETY: plain call.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    if fd < 0 { Err(errno()) } else { Ok(fd) }
}

/// Reads an eventfd's or a timerfd's counter (0 when it was not ready).
fn read_count(fd: i32) -> u64 {
    let mut v = 0u64;
    // SAFETY: an 8-byte read into a local.
    let n = unsafe { libc::read(fd, (&mut v as *mut u64).cast(), 8) };
    if n == 8 { v } else { 0 }
}

fn bump(fd: i32) {
    let v = 1u64;
    // SAFETY: an 8-byte write from a local (async-signal-safe).
    unsafe { libc::write(fd, (&v as *const u64).cast(), 8) };
}

extern "C" fn on_signal(sig: libc::c_int) {
    let saved = errno();
    if let Some(fd) = SIGFD.get(sig as usize).map(|f| f.load(Ordering::Acquire))
        && fd >= 0
    {
        bump(fd);
    }
    // SAFETY: restoring the interrupted code's errno.
    unsafe { *libc::__errno_location() = saved };
}

fn release(s: &mut Slot) {
    match s.filter {
        EVFILT_READ => {
            // SAFETY: removing the descriptor from our epoll set (ENOENT when it closed).
            unsafe {
                libc::epoll_ctl(
                    s.kq,
                    libc::EPOLL_CTL_DEL,
                    s.ident as i32,
                    core::ptr::null_mut(),
                )
            };
        }
        EVFILT_SIGNAL => {
            // the eventfd is the process's (SIGFD): only out of this kqueue's set
            // SAFETY: removing it from our epoll set (ENOENT when the kqueue closed).
            unsafe { libc::epoll_ctl(s.kq, libc::EPOLL_CTL_DEL, s.aux, core::ptr::null_mut()) };
        }
        EVFILT_VNODE => {}
        _ => close(s.aux),
    }
    *s = FREE;
}

/// Frees slot `i`; a VNODE watch goes when no other event of its kqueue shares it, a signal's old
/// disposition comes back when no other event (of any kqueue) counts it.
fn drop_slot(slots: &mut [Slot; SLOTS], high: usize, i: usize) {
    let s = slots[i];
    if s.filter == EVFILT_SIGNAL
        && !slots[..high]
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.kq >= 0 && o.filter == EVFILT_SIGNAL && o.ident == s.ident)
        && let Some(old) = old_actions().get_mut(s.ident)
        && old.0
    {
        // SAFETY: `old.1` was written by the sigaction call that installed our handler.
        unsafe { libc::sigaction(s.ident as i32, old.1.as_ptr(), core::ptr::null_mut()) };
        old.0 = false;
    }
    if s.filter == EVFILT_VNODE
        && !slots[..high]
            .iter()
            .enumerate()
            .any(|(j, o)| j != i && o.kq == s.kq && o.filter == EVFILT_VNODE && o.aux == s.aux)
        && let Some(&(_, fd)) = ino_fds().iter().find(|e| e.0 == s.kq)
    {
        // SAFETY: removing our own watch (EINVAL when inotify dropped it already).
        unsafe { libc::inotify_rm_watch(fd, s.aux) };
    }
    release(&mut slots[i]);
}

fn inode(fd: i32) -> Option<(u64, u64, u64)> {
    // SAFETY: an all-zero stat is a valid out buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: fstat into a local.
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    Some((st.st_dev, st.st_ino, st.st_nlink as u64))
}

fn arm_timer(fd: i32, fflags: u32, data: isize, oneshot: bool) -> Result<(), i32> {
    let unit: u64 = if fflags & NOTE_SECONDS != 0 {
        1_000_000_000
    } else if fflags & NOTE_USECONDS != 0 {
        1_000
    } else if fflags & NOTE_NSECONDS != 0 {
        1
    } else {
        1_000_000
    };
    let ns = (data.max(0) as u64).saturating_mul(unit).max(1);
    let ts = libc::timespec {
        tv_sec: (ns / 1_000_000_000).min(i64::MAX as u64) as _,
        tv_nsec: (ns % 1_000_000_000) as _,
    };
    let zero = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let spec = libc::itimerspec {
        it_interval: if oneshot { zero } else { ts },
        it_value: ts,
    };
    // SAFETY: `spec` is a live local; a relative timer.
    if unsafe { libc::timerfd_settime(fd, 0, &spec, core::ptr::null_mut()) } == 0 {
        Ok(())
    } else {
        Err(errno())
    }
}

/// Every inotify event a VNODE note maps to (one watch serves every event on its inode; each
/// event's own notes filter what it is told).
const VNODE_MASK: u32 = libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF;

/// The inotify watch of `fd`'s inode in `kq`'s inotify descriptor.
fn vnode_watch(kq: i32, fd: i32) -> Result<i32, i32> {
    if fd < 0 {
        return Err(libc::EBADF);
    }
    let ino = ino_fd(kq)?;
    let mut path = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0\0";
    let mut digits = [0u8; 10];
    let (mut v, mut n) = (fd as u32, 0);
    loop {
        digits[n] = b'0' + (v % 10) as u8;
        n += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for i in 0..n {
        path[14 + i] = digits[n - 1 - i];
    }
    // SAFETY: `path` is NUL-terminated (14 + at most 10 digits of 26 bytes).
    let wd = unsafe { libc::inotify_add_watch(ino, path.as_ptr().cast(), VNODE_MASK) };
    if wd < 0 {
        let e = errno();
        return Err(if e == libc::ENOENT { libc::EBADF } else { e });
    }
    Ok(wd)
}

/// The notes one inotify event means (`child`: it names an entry of the watched directory).
fn notes_of(mask: u32, child: bool) -> u32 {
    let mut out = 0;
    if mask & (libc::IN_CREATE | libc::IN_DELETE | libc::IN_MOVED_FROM | libc::IN_MOVED_TO) != 0 {
        out |= NOTE_WRITE;
    }
    if child {
        return out; // a child's own write or attributes: not the directory's
    }
    if mask & libc::IN_MODIFY != 0 {
        out |= NOTE_WRITE | NOTE_EXTEND;
    }
    if mask & libc::IN_ATTRIB != 0 {
        out |= NOTE_ATTRIB;
    }
    if mask & libc::IN_DELETE_SELF != 0 {
        out |= NOTE_DELETE;
    }
    if mask & libc::IN_MOVE_SELF != 0 {
        out |= NOTE_RENAME;
    }
    out
}

/// Drains `kq`'s inotify descriptor into its VNODE events' pending notes (a queue overflow
/// marks every one of them with all its notes).
fn ino_drain(slots: &mut [Slot; SLOTS], high: usize, kq: i32) {
    let Some(&(_, fd)) = ino_fds().iter().find(|e| e.0 == kq) else {
        return;
    };
    let mut buf = [0u64; 512];
    loop {
        // SAFETY: a read into a local, 8-aligned (inotify_event is 4-aligned).
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), core::mem::size_of_val(&buf)) };
        if n <= 0 {
            break;
        }
        let bytes = buf.as_ptr() as *const u8;
        let mut o = 0usize;
        while o + 16 <= n as usize {
            // SAFETY: inside the bytes read; the kernel writes whole events.
            let (wd, mask, len) = unsafe {
                let p = bytes.add(o);
                (
                    (p as *const i32).read_unaligned(),
                    (p.add(4) as *const u32).read_unaligned(),
                    (p.add(12) as *const u32).read_unaligned(),
                )
            };
            o += 16 + len as usize;
            let overflow = mask & libc::IN_Q_OVERFLOW != 0;
            let notes = notes_of(mask, len != 0);
            for s in slots[..high]
                .iter_mut()
                .filter(|s| s.kq == kq && s.filter == EVFILT_VNODE && (overflow || s.aux == wd))
            {
                s.pending |= if overflow { s.fflags } else { notes };
            }
        }
    }
}

/// Moves `kq`'s pending VNODE notes into `out` (room for `cap` events): each event's notes as
/// it asked for them, NOTE_DELETE when the last link went. Returns how many it wrote.
///
/// # Safety
/// `out` has room for `cap` events.
unsafe fn take_pending(
    slots: &mut [Slot; SLOTS],
    high: usize,
    kq: i32,
    out: *mut kevent,
    cap: usize,
) -> usize {
    let mut n = 0;
    for i in 0..high {
        if n == cap {
            break;
        }
        let s = slots[i];
        if s.kq != kq || (s.filter != EVFILT_VNODE && s.filter != EVFILT_SIGNAL) || s.pending == 0 {
            continue;
        }
        slots[i].pending = 0;
        if s.filter == EVFILT_SIGNAL {
            // a count another kqueue's read handed over (see `report`)
            let ev = kevent {
                ident: s.ident,
                filter: s.filter,
                flags: s.flags,
                fflags: 0,
                data: s.pending as isize,
                udata: s.udata as *mut libc::c_void,
            };
            // SAFETY: `n < cap`, the caller's contract.
            unsafe { out.add(n).write(ev) };
            n += 1;
            if s.flags & EV_ONESHOT != 0 {
                drop_slot(slots, high, i);
            }
            continue;
        }
        let Some((dev, ino, links)) =
            inode(s.ident as i32).filter(|&(d, i, _)| (d, i) == (s.dev, s.ino))
        else {
            drop_slot(slots, high, i); // the descriptor closed (or was reused): Darwin dropped it
            continue;
        };
        let _ = (dev, ino);
        let mut notes = s.pending;
        if notes & NOTE_ATTRIB != 0 && links == 0 {
            notes |= NOTE_DELETE;
        }
        notes &= s.fflags;
        if notes == 0 {
            continue;
        }
        let ev = kevent {
            ident: s.ident,
            filter: s.filter,
            flags: s.flags,
            fflags: notes,
            data: 0,
            udata: s.udata as *mut libc::c_void,
        };
        // SAFETY: `n < cap`, the caller's contract.
        unsafe { out.add(n).write(ev) };
        n += 1;
        if s.flags & EV_ONESHOT != 0 {
            drop_slot(slots, high, i);
        }
    }
    n
}

/// Applies one change under the lock; the errno on failure.
fn change(slots: &mut [Slot; SLOTS], high: &mut usize, kq: i32, c: &kevent) -> Result<(), i32> {
    let found = slots[..*high]
        .iter()
        .position(|s| s.kq == kq && s.filter == c.filter && s.ident == c.ident);
    if c.flags & EV_DELETE != 0 {
        let i = found.ok_or(libc::ENOENT)?;
        drop_slot(slots, *high, i);
        return Ok(());
    }
    if c.flags & EV_ADD == 0 {
        let i = found.ok_or(libc::ENOENT)?;
        if c.filter == EVFILT_USER && c.fflags & NOTE_TRIGGER != 0 {
            bump(slots[i].aux);
        }
        return Ok(());
    }
    let flags = c.flags & (EV_ONESHOT | EV_CLEAR);
    if let Some(i) = found {
        let s = &mut slots[i];
        s.udata = c.udata as usize;
        s.flags = flags;
        let k = key(i, s.generation);
        return match c.filter {
            EVFILT_READ => epoll_add(kq, s.ident as i32, read_events(flags), k),
            EVFILT_TIMER => arm_timer(s.aux, c.fflags, c.data, flags & EV_ONESHOT != 0),
            EVFILT_USER => {
                s.fflags = c.fflags & 0x00ff_ffff;
                if c.fflags & NOTE_TRIGGER != 0 {
                    bump(s.aux);
                }
                Ok(())
            }
            EVFILT_VNODE => {
                let (dev, inum, _) = inode(s.ident as i32).ok_or(libc::EBADF)?;
                let wd = vnode_watch(kq, s.ident as i32)?;
                (s.dev, s.ino, s.aux, s.fflags) = (dev, inum, wd, c.fflags);
                Ok(())
            }
            _ => Ok(()),
        };
    }
    let ino_full = c.filter == EVFILT_VNODE && !ino_fds().iter().any(|e| e.0 == kq || e.0 < 0);
    if ino_full || !slots.iter().any(|s| s.kq < 0) {
        sweep(slots, *high);
    }
    let i = slots.iter().position(|s| s.kq < 0).ok_or(libc::ENOMEM)?;
    let generation = GEN.fetch_add(1, Ordering::Relaxed);
    let mut s = Slot {
        kq,
        filter: c.filter,
        flags,
        ident: c.ident,
        fflags: c.fflags,
        udata: c.udata as usize,
        aux: -1,
        pending: 0,
        generation,
        dev: 0,
        ino: 0,
    };
    let k = key(i, generation);
    let r = (|| match c.filter {
        EVFILT_READ => epoll_add(kq, c.ident as i32, read_events(flags), k),
        EVFILT_TIMER => {
            // SAFETY: plain call.
            s.aux = unsafe {
                libc::timerfd_create(
                    libc::CLOCK_MONOTONIC,
                    libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
                )
            };
            if s.aux < 0 {
                return Err(errno());
            }
            arm_timer(s.aux, c.fflags, c.data, flags & EV_ONESHOT != 0)?;
            epoll_add(kq, s.aux, libc::EPOLLIN as u32, k)
        }
        EVFILT_PROC => {
            if c.fflags & NOTE_EXIT == 0 {
                return Err(libc::EINVAL);
            }
            // SAFETY: plain system call.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, c.ident as libc::pid_t, 0) };
            if fd < 0 {
                return Err(errno());
            }
            s.aux = fd as i32;
            epoll_add(kq, s.aux, libc::EPOLLIN as u32, k)
        }
        EVFILT_SIGNAL => {
            let shared = SIGFD
                .get(c.ident)
                .filter(|_| c.ident > 0)
                .ok_or(libc::EINVAL)?;
            // made under the table's lock, so once per signal
            let mut fd = shared.load(Ordering::Acquire);
            if fd < 0 {
                fd = eventfd()?;
                shared.store(fd, Ordering::Release);
            }
            s.aux = fd;
            epoll_add(kq, fd, libc::EPOLLIN as u32, k)?;
            let old = &mut old_actions()[c.ident];
            if !old.0 {
                // SAFETY: an all-zero sigaction is a valid start; the handler is
                // async-signal-safe; the old disposition goes into `old.1`.
                let r = unsafe {
                    let mut sa: libc::sigaction = core::mem::zeroed();
                    sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
                    sa.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&mut sa.sa_mask);
                    libc::sigaction(c.ident as i32, &sa, old.1.as_mut_ptr())
                };
                if r != 0 {
                    return Err(errno());
                }
                old.0 = true;
            }
            Ok(())
        }
        EVFILT_USER => {
            s.aux = eventfd()?;
            s.fflags = c.fflags & 0x00ff_ffff;
            if c.fflags & NOTE_TRIGGER != 0 {
                bump(s.aux);
            }
            epoll_add(kq, s.aux, libc::EPOLLIN as u32, k)
        }
        EVFILT_VNODE => {
            let (dev, inum, _) = inode(c.ident as i32).ok_or(libc::EBADF)?;
            (s.dev, s.ino) = (dev, inum);
            s.aux = vnode_watch(kq, c.ident as i32)?;
            Ok(())
        }
        _ => Err(libc::EINVAL),
    })();
    if let Err(e) = r {
        release(&mut s);
        return Err(e);
    }
    slots[i] = s;
    *high = (*high).max(i + 1);
    Ok(())
}

fn read_events(flags: u16) -> u32 {
    let mut e = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
    if flags & EV_ONESHOT != 0 {
        e |= libc::EPOLLONESHOT as u32;
    }
    if flags & EV_CLEAR != 0 {
        e |= libc::EPOLLET as u32;
    }
    e
}

/// The event slot `k` reports (epoll said `revents`), under the lock; None when there is none
/// (a stale or spurious wake-up).
fn report(slots: &mut [Slot; SLOTS], high: usize, kq: i32, k: u64, revents: u32) -> Option<kevent> {
    let i = (k & 0xffff_ffff) as usize;
    let s = *slots
        .get(i)
        .filter(|s| s.kq == kq && s.generation == (k >> 32) as u32)?;
    if s.filter == EVFILT_SIGNAL {
        // the signal's one eventfd: its count goes to every kqueue's event for the signal (the
        // others deliver theirs through take_pending)
        let n = read_count(s.aux).min(u32::MAX as u64) as u32;
        for o in slots[..high]
            .iter_mut()
            .filter(|o| o.kq >= 0 && o.filter == EVFILT_SIGNAL && o.ident == s.ident)
        {
            o.pending = o.pending.saturating_add(n);
        }
    }
    let s = &mut slots[i];
    let mut ev = kevent {
        ident: s.ident,
        filter: s.filter,
        flags: s.flags,
        fflags: 0,
        data: 0,
        udata: s.udata as *mut libc::c_void,
    };
    let mut done = s.flags & EV_ONESHOT != 0;
    match s.filter {
        EVFILT_READ => {
            let mut n: libc::c_int = 0;
            // SAFETY: FIONREAD into a local (fails harmlessly on what is not a stream).
            if unsafe { libc::ioctl(s.ident as i32, libc::FIONREAD, &mut n) } == 0 {
                ev.data = n as isize;
            }
            if revents & (libc::EPOLLRDHUP | libc::EPOLLHUP) as u32 != 0 {
                ev.flags |= EV_EOF;
            }
        }
        EVFILT_TIMER => {
            let n = read_count(s.aux);
            if n == 0 {
                return None;
            }
            ev.data = n.min(isize::MAX as u64) as isize;
        }
        EVFILT_PROC => {
            ev.fflags = NOTE_EXIT;
            ev.flags |= EV_EOF | EV_ONESHOT;
            done = true;
        }
        EVFILT_SIGNAL => {
            if s.pending == 0 {
                return None;
            }
            ev.data = s.pending as isize;
            s.pending = 0;
        }
        EVFILT_USER => {
            if s.flags & EV_CLEAR != 0 && read_count(s.aux) == 0 {
                return None;
            }
            ev.fflags = s.fflags;
        }
        _ => return None, // VNODE events come through their kqueue's inotify descriptor
    }
    if done {
        drop_slot(slots, high, i);
    }
    Some(ev)
}

/// `kqueue()`: a new epoll descriptor; events left from an earlier kqueue with its number go.
///
/// # Safety
/// None (unsafe only to match libc's declaration).
pub unsafe fn kqueue() -> i32 {
    // SAFETY: plain call.
    let kq = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if kq >= 0 {
        forget(kq);
    }
    kq
}

/// Frees the events and the inotify descriptor an earlier kqueue numbered `kq` left behind.
fn forget(kq: i32) {
    with(|slots, high| forget_locked(slots, *high, kq));
}

/// [`forget`] under the table's lock.
fn forget_locked(slots: &mut [Slot; SLOTS], high: usize, kq: i32) {
    for i in 0..high {
        if slots[i].kq == kq {
            drop_slot(slots, high, i);
        }
    }
    for e in ino_fds().iter_mut().filter(|e| e.0 == kq) {
        close(e.1);
        *e = (-1, -1);
    }
}

/// A table is full: frees what kqueues whose descriptor is closed left behind (a number another
/// descriptor took since is not seen; a later kqueue() with it frees those).
fn sweep(slots: &mut [Slot; SLOTS], high: usize) {
    // SAFETY: F_GETFD only asks whether the descriptor is open.
    let closed = |kq: i32| unsafe { libc::fcntl(kq, libc::F_GETFD) } < 0;
    for i in 0..high {
        let kq = slots[i].kq;
        if kq >= 0 && closed(kq) {
            forget_locked(slots, high, kq);
        }
    }
    for e in ino_fds().iter_mut().filter(|e| e.0 >= 0 && closed(e.0)) {
        close(e.1);
        *e = (-1, -1);
    }
}

/// `kevent()`: applies `changes`, then waits for events (none when `nevents` is 0) until
/// `timeout` (null: forever). A failed change goes into the event list with EV_ERROR when there
/// is room, else the call fails with its errno; EINTR fails the call, as Darwin.
///
/// # Safety
/// `changes` holds `nchanges` events, `events` room for `nevents`, `timeout` is null or valid.
pub unsafe fn kevent(
    kq: i32,
    changes: *const kevent,
    nchanges: i32,
    events: *mut kevent,
    nevents: i32,
    timeout: *const libc::timespec,
) -> i32 {
    let cap = nevents.max(0) as usize;
    let mut out = 0usize;
    for i in 0..nchanges.max(0) as usize {
        // SAFETY: the caller's contract.
        let c = unsafe { *changes.add(i) };
        let r = with(|slots, high| change(slots, high, kq, &c));
        let receipt = c.flags & EV_RECEIPT != 0;
        if r.is_err() || receipt {
            if out == cap {
                if let Err(e) = r {
                    super::set_errno(e);
                    return -1;
                }
                continue;
            }
            let mut e = c;
            e.flags |= EV_ERROR;
            e.data = r.err().unwrap_or(0) as isize;
            // SAFETY: `out < cap`.
            unsafe { events.add(out).write(e) };
            out += 1;
        }
    }
    if out > 0 || cap == 0 {
        return out as i32;
    }
    let now = || {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: a clock read into a local.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
        ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
    };
    // SAFETY: the caller's contract.
    let deadline = unsafe { timeout.as_ref() }.map(|t| {
        now().saturating_add(t.tv_sec.max(0) as u64 * 1_000_000_000 + t.tv_nsec.max(0) as u64)
    });
    loop {
        // SAFETY: `out <= cap`, inside the caller's buffer.
        out += with(|slots, high| unsafe {
            take_pending(slots, *high, kq, events.add(out), cap - out)
        });
        if out > 0 {
            return out as i32;
        }
        let ms = match deadline {
            None => -1,
            Some(d) => d
                .saturating_sub(now())
                .div_ceil(1_000_000)
                .min(i32::MAX as u64) as i32,
        };
        let mut evs = [libc::epoll_event { events: 0, u64: 0 }; 16];
        // SAFETY: our epoll descriptor and a local buffer.
        let n = unsafe { libc::epoll_wait(kq, evs.as_mut_ptr(), cap.min(evs.len()) as i32, ms) };
        if n < 0 {
            return -1;
        }
        for e in &evs[..n as usize] {
            if e.u64 == INO_KEY {
                with(|slots, high| ino_drain(slots, *high, kq));
            } else if let Some(ev) = with(|slots, high| report(slots, *high, kq, e.u64, e.events)) {
                // SAFETY: at most `cap` epoll events were asked for.
                unsafe { events.add(out).write(ev) };
                out += 1;
            }
        }
        // SAFETY: as above.
        out += with(|slots, high| unsafe {
            take_pending(slots, *high, kq, events.add(out), cap - out)
        });
        if out > 0 || n == 0 || ms == 0 {
            return out as i32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::io::AsRawFd;
    use std::time::{Duration, Instant};

    fn ev(ident: usize, filter: i16, flags: u16, fflags: u32, data: isize) -> kevent {
        kevent {
            ident,
            filter,
            flags,
            fflags,
            data,
            udata: core::ptr::null_mut(),
        }
    }

    fn add(kq: i32, e: kevent) -> i32 {
        // SAFETY: one change, no events out.
        unsafe { kevent(kq, &e, 1, core::ptr::null_mut(), 0, core::ptr::null()) }
    }

    fn wait(kq: i32, ms: Option<u64>) -> Vec<kevent> {
        let ts = ms.map(|ms| libc::timespec {
            tv_sec: (ms / 1000) as _,
            tv_nsec: ((ms % 1000) * 1_000_000) as _,
        });
        let mut out = [ev(0, 0, 0, 0, 0); 16];
        let tp = ts
            .as_ref()
            .map_or(core::ptr::null(), |t| t as *const libc::timespec);
        // SAFETY: a local buffer of 16 events.
        let n = unsafe { kevent(kq, core::ptr::null(), 0, out.as_mut_ptr(), 16, tp) };
        assert!(n >= 0, "kevent failed: {}", super::super::errno());
        out[..n as usize].to_vec()
    }

    fn new_kq() -> i32 {
        // SAFETY: plain call.
        let kq = unsafe { kqueue() };
        assert!(kq >= 0);
        kq
    }

    #[test]
    fn a_oneshot_timer_fires_once_and_goes() {
        let kq = new_kq();
        // the clock starts before the timer is armed: a thread preempted between the add and the
        // clock read (qemu under load) saw an on-time wake as early
        let t = Instant::now();
        assert_eq!(add(kq, ev(1, EVFILT_TIMER, EV_ADD | EV_ONESHOT, 0, 20)), 0);
        let got = wait(kq, Some(2000));
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].ident, got[0].filter, got[0].data),
            (1, EVFILT_TIMER, 1)
        );
        assert!(t.elapsed() >= Duration::from_millis(20));
        assert!(wait(kq, Some(60)).is_empty());
        assert_eq!(add(kq, ev(1, EVFILT_TIMER, EV_DELETE, 0, 0)), -1);
        assert_eq!(super::super::errno(), libc::ENOENT);
        close(kq);
    }

    #[test]
    fn ev_add_rearms_an_armed_timer_and_units_are_honoured() {
        let kq = new_kq();
        assert_eq!(
            add(
                kq,
                ev(7, EVFILT_TIMER, EV_ADD | EV_ONESHOT, NOTE_SECONDS, 30)
            ),
            0
        );
        assert_eq!(
            add(
                kq,
                ev(7, EVFILT_TIMER, EV_ADD | EV_ONESHOT, NOTE_USECONDS, 5000)
            ),
            0
        );
        let t = Instant::now();
        assert_eq!(wait(kq, Some(5000)).len(), 1);
        assert!(t.elapsed() < Duration::from_secs(5));
        close(kq);
    }

    #[test]
    fn a_periodic_timer_keeps_firing() {
        let kq = new_kq();
        assert_eq!(add(kq, ev(2, EVFILT_TIMER, EV_ADD, 0, 5)), 0);
        for _ in 0..3 {
            let got = wait(kq, Some(2000));
            assert_eq!(got.len(), 1);
            assert!(got[0].data >= 1);
        }
        close(kq);
    }

    #[test]
    fn user_events_trigger_clear_and_stay_without_clear() {
        let kq = new_kq();
        let trig = ev(5, EVFILT_USER, 0, NOTE_TRIGGER, 0);
        assert_eq!(add(kq, trig), -1, "a trigger before the add");
        assert_eq!(super::super::errno(), libc::ENOENT);
        assert_eq!(add(kq, ev(5, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0)), 0);
        assert!(wait(kq, Some(0)).is_empty());
        assert_eq!(add(kq, trig), 0);
        assert_eq!(wait(kq, Some(0)).len(), 1);
        assert!(wait(kq, Some(0)).is_empty(), "EV_CLEAR resets it");
        assert_eq!(add(kq, ev(6, EVFILT_USER, EV_ADD, NOTE_TRIGGER, 0)), 0);
        assert_eq!(wait(kq, Some(0)).len(), 1);
        assert_eq!(
            wait(kq, Some(0)).len(),
            1,
            "without EV_CLEAR it stays triggered"
        );
        close(kq);
    }

    #[test]
    fn read_is_level_triggered_with_eof_and_zero_timeout_returns_at_once() {
        let kq = new_kq();
        let mut p = [0i32; 2];
        // SAFETY: a pipe into a local pair.
        assert_eq!(unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        assert_eq!(add(kq, ev(p[0] as usize, EVFILT_READ, EV_ADD, 0, 0)), 0);
        let t = Instant::now();
        assert!(wait(kq, Some(0)).is_empty());
        assert!(t.elapsed() < Duration::from_millis(500));
        // SAFETY: a 3-byte write from a literal.
        assert_eq!(unsafe { libc::write(p[1], b"abc".as_ptr().cast(), 3) }, 3);
        for _ in 0..2 {
            let got = wait(kq, Some(1000));
            assert_eq!(got.len(), 1);
            assert_eq!((got[0].data, got[0].flags & EV_EOF), (3, 0));
        }
        close(p[1]);
        // A child another test spawned holds a copy of the write end until it execs (qemu runs
        // posix_spawn's vfork as a fork, which a loaded host keeps from exec for a while): the
        // readable data is reported at once until then, so the hang-up is waited for.
        let t = Instant::now();
        loop {
            let got = wait(kq, Some(1000));
            assert_eq!((got.len(), got[0].data), (1, 3));
            if got[0].flags & EV_EOF != 0 {
                break;
            }
            assert!(
                t.elapsed() < Duration::from_secs(5),
                "no EV_EOF after the write end closed"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        close(p[0]);
        close(kq);
    }

    #[test]
    fn a_failed_change_goes_into_the_event_list_when_there_is_room() {
        let kq = new_kq();
        let changes = [
            ev(9, EVFILT_USER, 0, NOTE_TRIGGER, 0),
            ev(3, EVFILT_TIMER, EV_ADD | EV_ONESHOT, 0, 1),
        ];
        let mut out = [ev(0, 0, 0, 0, 0); 4];
        // SAFETY: two changes, room for four events.
        let n = unsafe {
            kevent(
                kq,
                changes.as_ptr(),
                2,
                out.as_mut_ptr(),
                4,
                core::ptr::null(),
            )
        };
        assert_eq!(n, 1);
        assert_eq!(
            (out[0].ident, out[0].flags & EV_ERROR, out[0].data),
            (9, EV_ERROR, libc::ENOENT as isize)
        );
        assert_eq!(wait(kq, Some(2000)).len(), 1, "the good change was applied");
        close(kq);
    }

    #[test]
    fn proc_exit_is_reported_once_and_a_gone_pid_is_esrch() {
        let kq = new_kq();
        let mut child = std::process::Command::new("sleep")
            .arg("0.05")
            .spawn()
            .unwrap();
        assert_eq!(
            add(
                kq,
                ev(
                    child.id() as usize,
                    EVFILT_PROC,
                    EV_ADD | EV_ONESHOT,
                    NOTE_EXIT,
                    0
                )
            ),
            0
        );
        let got = wait(kq, Some(5000));
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].ident, got[0].fflags & NOTE_EXIT),
            (child.id() as usize, NOTE_EXIT)
        );
        child.wait().unwrap();
        assert!(wait(kq, Some(30)).is_empty());
        assert_eq!(
            add(
                kq,
                ev(child.id() as usize, EVFILT_PROC, EV_ADD, NOTE_EXIT, 0)
            ),
            -1
        );
        assert_eq!(super::super::errno(), libc::ESRCH);
        close(kq);
    }

    #[test]
    fn signals_are_counted_instead_of_delivered() {
        let kq = new_kq();
        assert_eq!(
            add(kq, ev(libc::SIGUSR2 as usize, EVFILT_SIGNAL, EV_ADD, 0, 0)),
            0
        );
        // SAFETY: SIGUSR2 now has the emulator's handler.
        unsafe { libc::raise(libc::SIGUSR2) };
        let got = wait(kq, Some(2000));
        assert_eq!((got.len(), got[0].data), (1, 1));
        close(kq);
    }

    #[test]
    fn vnode_notes_for_a_directory_and_a_file() {
        let d = std::env::temp_dir().join(format!("kq-vnode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let kq = new_kq();
        let dir = std::fs::File::open(&d).unwrap();
        let dfd = dir.as_raw_fd() as usize;
        let notes = NOTE_WRITE | NOTE_DELETE | NOTE_RENAME | NOTE_ATTRIB;
        assert_eq!(
            add(kq, ev(dfd, EVFILT_VNODE, EV_ADD | EV_CLEAR, notes, 0)),
            0
        );
        // a second descriptor on the same directory gets its own event
        let dir2 = std::fs::File::open(&d).unwrap();
        let dfd2 = dir2.as_raw_fd() as usize;
        assert_eq!(
            add(kq, ev(dfd2, EVFILT_VNODE, EV_ADD | EV_CLEAR, NOTE_WRITE, 0)),
            0
        );
        assert!(wait(kq, Some(0)).is_empty());
        std::fs::write(d.join("a"), b"1").unwrap();
        let mut got = wait(kq, Some(1000));
        got.sort_by_key(|e| e.ident);
        assert_eq!(
            got.iter().map(|e| (e.ident, e.fflags)).collect::<Vec<_>>(),
            vec![(dfd, NOTE_WRITE), (dfd2, NOTE_WRITE)]
        );
        assert!(wait(kq, Some(0)).is_empty(), "EV_CLEAR: told once");
        // a file: a write is NOTE_WRITE | NOTE_EXTEND, its unlink NOTE_DELETE (the descriptor stays open)
        let f = std::fs::OpenOptions::new()
            .append(true)
            .open(d.join("a"))
            .unwrap();
        let ffd = f.as_raw_fd() as usize;
        assert_eq!(
            add(
                kq,
                ev(
                    ffd,
                    EVFILT_VNODE,
                    EV_ADD | EV_CLEAR,
                    NOTE_WRITE | NOTE_EXTEND | NOTE_DELETE,
                    0
                )
            ),
            0
        );
        use std::io::Write;
        (&f).write_all(b"more").unwrap();
        let got = wait(kq, Some(1000));
        assert_eq!(
            got.iter().map(|e| (e.ident, e.fflags)).collect::<Vec<_>>(),
            vec![(ffd, NOTE_WRITE | NOTE_EXTEND)]
        );
        std::fs::remove_file(d.join("a")).unwrap();
        let mut got = wait(kq, Some(1000));
        got.extend(wait(kq, Some(50)));
        assert!(
            got.iter()
                .any(|e| e.ident == ffd && e.fflags & NOTE_DELETE != 0),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|e| e.ident == dfd && e.fflags & NOTE_WRITE != 0),
            "{got:?}"
        );
        // a closed descriptor's event goes silently
        drop(dir2);
        std::fs::write(d.join("b"), b"1").unwrap();
        let got = wait(kq, Some(1000));
        assert_eq!(got.iter().map(|e| e.ident).collect::<Vec<_>>(), vec![dfd]);
        drop(f);
        close(kq);
        drop(dir);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn a_new_kqueue_with_an_old_number_starts_empty() {
        let kq = new_kq();
        assert_eq!(add(kq, ev(4, EVFILT_USER, EV_ADD, NOTE_TRIGGER, 0)), 0);
        // the old kqueue goes and a new epoll takes its number in one step (dup2, so no other test's
        // descriptor can take the number between); kqueue() forgets the old events the same way
        // SAFETY: plain calls on descriptors this test owns.
        let fresh = unsafe { libc::epoll_create1(0) };
        // SAFETY: as above; `kq` is ours.
        assert_eq!(unsafe { libc::dup2(fresh, kq) }, kq);
        close(fresh);
        forget(kq);
        assert!(wait(kq, Some(0)).is_empty());
        assert_eq!(add(kq, ev(4, EVFILT_USER, 0, NOTE_TRIGGER, 0)), -1);
        close(kq);
    }

    #[test]
    fn a_waiter_wakes_on_another_threads_trigger() {
        let kq = new_kq();
        assert_eq!(add(kq, ev(8, EVFILT_USER, EV_ADD | EV_CLEAR, 0, 0)), 0);
        let t = std::thread::spawn(move || {
            wait(kq, Some(10_000))
                .iter()
                .map(|e| e.ident)
                .collect::<Vec<_>>()
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(add(kq, ev(8, EVFILT_USER, 0, NOTE_TRIGGER, 0)), 0);
        assert_eq!(t.join().unwrap(), vec![8]);
        close(kq);
    }

    #[test]
    fn the_last_signal_event_gives_the_old_disposition_back() {
        let sig = libc::SIGURG;
        // SAFETY: SIGURG's disposition, which only this test touches.
        unsafe { libc::signal(sig, libc::SIG_IGN) };
        let disposition = || {
            // SAFETY: a query into an all-zero sigaction.
            unsafe {
                let mut sa: libc::sigaction = core::mem::zeroed();
                libc::sigaction(sig, core::ptr::null(), &mut sa);
                sa.sa_sigaction
            }
        };
        let (a, b) = (new_kq(), new_kq());
        assert_eq!(add(a, ev(sig as usize, EVFILT_SIGNAL, EV_ADD, 0, 0)), 0);
        assert_eq!(add(b, ev(sig as usize, EVFILT_SIGNAL, EV_ADD, 0, 0)), 0);
        assert_ne!(disposition(), libc::SIG_IGN, "our handler counts it");
        // SAFETY: the handler is installed.
        unsafe { libc::raise(sig) };
        let (ga, gb) = (wait(a, Some(2000)), wait(b, Some(2000)));
        assert_eq!(
            (ga.len(), ga[0].data, gb.len(), gb[0].data),
            (1, 1, 1, 1),
            "both kqueues hear it"
        );
        assert_eq!(add(a, ev(sig as usize, EVFILT_SIGNAL, EV_DELETE, 0, 0)), 0);
        assert_ne!(disposition(), libc::SIG_IGN, "b still counts it");
        assert_eq!(add(b, ev(sig as usize, EVFILT_SIGNAL, EV_DELETE, 0, 0)), 0);
        assert_eq!(disposition(), libc::SIG_IGN, "the old disposition is back");
        close(a);
        close(b);
    }

    #[test]
    fn a_sweep_frees_what_closed_kqueues_left() {
        let kq = new_kq();
        assert_eq!(add(kq, ev(11, EVFILT_USER, EV_ADD, 0, 0)), 0);
        // all under the table's lock: another test's kqueue() that gets the number (it forgets
        // our events) or a kevent() on it (it adds its own) cannot run between the counts
        with(|slots, high| {
            let left = |slots: &[Slot]| slots.iter().filter(|s| s.kq == kq).count();
            close(kq);
            assert_eq!(left(&slots[..*high]), 1);
            sweep(slots, *high);
            // SAFETY: F_GETFD only asks.
            if unsafe { libc::fcntl(kq, libc::F_GETFD) } < 0 {
                assert_eq!(left(&slots[..*high]), 0);
            } // else another test's epoll took the number: a sweep must leave it be
        });
    }
}
