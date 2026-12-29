// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! kernel-diet: byte-range file locks of a file nobody else locks, held in the process.
//!
//! SQLite's `LockFileEx`/`UnlockFileEx` cycle (per transaction step, on one handle) was 1,329 of
//! Firefox's 36,695 requests and 360 of MMEX's 1,556 in the census: two wineserver round trips of
//! 10-15 us per step, for locks nobody else ever looks at. NT has the same observation: `FastIoLock`
//! and `FsRtlFastLock` take the lock in the caller's context with no IRP; Windows SMB and NFSv4 go
//! further, with leases/delegations: the holder keeps locks locally until somebody else
//! needs them. This module is that delegation between the wineserver and a process.
//!
//! **Lease.** The first `lock_file` of a process on an fd whose inode has no locks and no other
//! lease is answered with a lease: the lock goes into a slot of a shared record ([`Lease`]) instead
//! of the server's lists. From then on the process's threads take and drop locks on that handle
//! in the record, no request. Nothing else needs the server's lists: Wine does not enforce locks on
//! reads or writes, so only another *lock request* can notice a lock.
//!
//! **Break.** Any lock request the server sees on the inode, from another fd, another process,
//! or the holder itself (a local conflict or a full record goes to the server), first
//! ends the lease: the server turns the record [`BROKEN`], and moves every local lock to its own
//! list by compare-and-swap of the slot ([`IMPORTED`]). A fd is leased once in its life, so a file
//! with real contention stays on the server's path, as before.
//!
//! **The race (Dekker).** A thread taking a lock stores its slot, then re-reads the state (both
//! sequentially consistent); the server stores the state, then reads the slots. So either the
//! thread sees [`BROKEN`] or the server sees the slot. A thread that sees `BROKEN` takes its slot
//! back by compare-and-swap: success means the server never imported it (the lock request goes to
//! the server), failure means it did (the lock is granted). Same for an unlock: only a successful
//! compare-and-swap from a local state is a local unlock; an imported lock is the server's, who
//! signals its waiters. The server never waits for the process and never trusts what the slot
//! says beyond a range check: the record is only the owner process's own locks.
//!
//! **Reuse.** A record is granted again after its fd is gone, and a thread can sit preempted between its
//! checks and its slot store. So a thread raises the record's `busy` word and only then reads the state; a
//! grant reads `busy` after the record's free store (all sequentially consistent) and skips a busy record.
//! A thread that saw the old `LIVE` is therefore seen by every later grant. The server never waits for it.
//!
//! **Layout.** 64 records of 256 bytes on 128-byte lines (one 16 KiB page per process, mapped on
//! its first lock request; M1's page size, so it also holds under 4 KiB-page rules). Only one
//! fd's users touch a record, so records do not share lines.
//!
//! **Only private files.** A lease's ranges are not fcntl locks, so another wineserver or a Mac program on
//! the same file would not see them, and a database shared that way would corrupt. So a lease is granted only
//! for a file [`vmm_lease_srv_private`] can show is the environment's own: a regular file with one link
//! on a local volume whose canonical path (`F_GETPATH` of the open fd, so no symlink or grant link
//! survives in it) is below the canonical `<prefix>/drive_c/`, and with no fcntl lock at grant time.
//! A granted folder, a drive letter and a profile link are links out of `drive_c`, so they all fail
//! the path test. Anything the check cannot show means no lease, which is Wine's path.
//!
//! A rename or a new hard link of the file breaks its leases first (`set_fd_name`). A grant inside a
//! vmmate home is refused by the controller (`check_rules`, for homes known to that run).
//!
//! The server also holds the whole file's fcntl write lock while the lease lives (server/fd.c,
//! `vmm_fd_lease_grant`; no lease if it cannot), so a Mac program that reaches the file all the same (a
//! parent folder renamed out of `drive_c`, a direct open after the grant) sees it locked.
//!
//! **Known gap, while a lease lives.** A thread killed between its slot and its re-check keeps the lock
//! until the file is closed.
//!
//! Switch: opt-in `VMMATE_NT_ON=locklease` (FILE family), read by the client: the server only
//! grants on request.

use crate::obj;
use crate::sync::lock::Lock;
use crate::sync::signals;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

pub const LEASES: usize = 64;
pub const SLOTS: usize = 8;
/// The shared area's size (one 16 KiB page).
pub const AREA_SIZE: usize = LEASES * core::mem::size_of::<Lease>();

pub const FREE: u32 = 0;
pub const LIVE: u32 = 1;
pub const BROKEN: u32 = 2;

pub const SLOT_FREE: u32 = 0;
pub const SLOT_SHARED: u32 = 1;
pub const SLOT_EXCL: u32 = 2;
pub const IMPORTED: u32 = 3;

#[repr(C)]
pub struct Slot {
    start: AtomicU64,
    end: AtomicU64,
    st: AtomicU32,
    _pad: u32,
}

/// One fd's record.
#[repr(C, align(128))]
pub struct Lease {
    state: AtomicU32,
    /// Bumped at each grant: a stale cache entry of a closed and reused handle never matches.
    generation: AtomicU32,
    /// A thread is inside `take` or `give` (see [`InRecord`]): the server does not grant this record again.
    busy: AtomicU32,
    _pad: [u8; 52],
    slots: [Slot; SLOTS],
}

const _: () = assert!(core::mem::size_of::<Lease>() == 256);
const _: () = assert!(AREA_SIZE == 16384);

/// A lock the server moves to its list (`struct vmm_lease_lock`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MovedLock {
    pub start: u64,
    pub end: u64,
    pub shared: u32,
    pub pad: u32,
}

fn lease_at(area: usize, idx: usize) -> &'static Lease {
    debug_assert!(idx < LEASES);
    // SAFETY: callers pass a live area of AREA_SIZE bytes (16 KiB-aligned mapping) and a bounded
    // index; `Lease` is all atomics plus padding, valid for any bytes.
    unsafe { &*(area as *const Lease).add(idx) }
}

/// The server's and the process's overlap rule (fd.c `lock_overlaps`): `end` 0 means to the end.
pub fn overlaps(a_start: u64, a_end: u64, start: u64, end: u64) -> bool {
    !(a_end != 0 && start >= a_end) && !(end != 0 && a_start >= end)
}

// ---- the server's side (server/fd.c) ----

/// Grants a free record with its first lock. The record index, or -1 when all are in use.
///
/// # Safety
/// `area` is the process's mapping, `generation` a valid pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lease_srv_grant(
    area: *mut u8,
    start: u64,
    end: u64,
    shared: i32,
    generation: *mut u32,
) -> i32 {
    let area = area as usize;
    for i in 0..LEASES {
        let l = lease_at(area, i);
        // after the free store of `vmm_lease_srv_free`: the Dekker pair of `InRecord`
        if l.state.load(Ordering::SeqCst) != FREE || l.busy.load(Ordering::SeqCst) != 0 {
            continue;
        }
        let g = l.generation.load(Ordering::Relaxed).wrapping_add(1).max(1);
        l.generation.store(g, Ordering::Relaxed);
        for s in &l.slots {
            s.st.store(SLOT_FREE, Ordering::Relaxed);
        }
        let s0 = &l.slots[0];
        s0.start.store(start, Ordering::Relaxed);
        s0.end.store(end, Ordering::Relaxed);
        s0.st.store(
            if shared != 0 { SLOT_SHARED } else { SLOT_EXCL },
            Ordering::Relaxed,
        );
        l.state.store(LIVE, Ordering::SeqCst);
        // SAFETY: caller contract.
        unsafe { *generation = g };
        return i as i32;
    }
    -1
}

/// Ends record `idx`'s lease and takes its local locks: writes them to `out` (room for [`SLOTS`])
/// and returns how many. A lock with a nonsense range (a process writing its own record) is
/// dropped.
///
/// # Safety
/// `area` is the process's mapping, `out` has room for `SLOTS` entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lease_srv_break(area: *mut u8, idx: u32, out: *mut MovedLock) -> u32 {
    let idx = idx as usize;
    if idx >= LEASES {
        return 0;
    }
    let l = lease_at(area as usize, idx);
    // the Dekker pair of `lock`: the state first, then the slots
    l.state.store(BROKEN, Ordering::SeqCst);
    let mut n = 0;
    for s in &l.slots {
        let st = s.st.load(Ordering::SeqCst);
        if st != SLOT_SHARED && st != SLOT_EXCL {
            continue;
        }
        // the range is read before the claim: the slot's writer stores it before `st`, and only
        // a thread that had the slot free rewrites it
        let (start, end) = (
            s.start.load(Ordering::Acquire),
            s.end.load(Ordering::Acquire),
        );
        if s.st
            .compare_exchange(st, IMPORTED, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
            || (end != 0 && end <= start)
        {
            continue;
        }
        // SAFETY: at most SLOTS entries, the caller's room.
        unsafe {
            *out.add(n) = MovedLock {
                start,
                end,
                shared: (st == SLOT_SHARED) as u32,
                pad: 0,
            }
        };
        n += 1;
    }
    n as u32
}

/// The fd is gone or its process is: record `idx` is free again. (A thread of a process still
/// running that is inside `lock` then sees the new state or generation and goes to the server.)
///
/// # Safety
/// `area` is the process's mapping.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lease_srv_free(area: *mut u8, idx: u32) {
    let idx = idx as usize;
    if idx < LEASES {
        lease_at(area as usize, idx)
            .state
            .store(FREE, Ordering::SeqCst);
    }
}

/// `path` is below `<prefix>/drive_c/` (both canonical; a byte compare, so a case difference means no).
pub fn path_is_private(path: &[u8], prefix: &[u8]) -> bool {
    !prefix.is_empty()
        && path
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(b"/drive_c/"))
            .is_some_and(|rest| !rest.is_empty())
}

#[cfg(target_os = "macos")]
fn canonical_path(fd: i32, buf: &mut [u8; libc::PATH_MAX as usize]) -> Option<usize> {
    // SAFETY: F_GETPATH writes a NUL-terminated path of at most PATH_MAX bytes to `buf`.
    if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return None;
    }
    buf.iter().position(|&b| b == 0)
}

/// The server, before a grant: 1 only when `fd` is shown to be private to the environment whose
/// prefix directory is `config_dir_fd` (see "Only private files"). No file is opened and no path is
/// walked, so it needs no privacy permission.
#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_srv_private(fd: i32, config_dir_fd: i32) -> i32 {
    // SAFETY: all-zero is a valid `stat`, `statfs` and `flock`; each call fills its own local, and
    // F_GETLK reads and writes only `lock`. A bad fd is an error return.
    let private = unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        let mut fs: libc::statfs = core::mem::zeroed();
        let mut lock: libc::flock = core::mem::zeroed();
        lock.l_type = libc::F_WRLCK as _;
        lock.l_whence = libc::SEEK_SET as _;
        libc::fstat(fd, &mut st) == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_nlink == 1
            && libc::fstatfs(fd, &mut fs) == 0
            && fs.f_flags & libc::MNT_LOCAL as u32 != 0
            && libc::fcntl(fd, libc::F_GETLK, &mut lock) == 0
            && lock.l_type == libc::F_UNLCK as _
    };
    if !private {
        return 0;
    }
    let mut file = [0u8; libc::PATH_MAX as usize];
    let mut prefix = [0u8; libc::PATH_MAX as usize];
    match (
        canonical_path(fd, &mut file),
        canonical_path(config_dir_fd, &mut prefix),
    ) {
        (Some(f), Some(p)) => path_is_private(&file[..f], &prefix[..p]) as i32,
        _ => 0,
    }
}

/// No `F_GETPATH`: nothing can be shown private.
#[cfg(not(target_os = "macos"))]
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_srv_private(_fd: i32, _config_dir_fd: i32) -> i32 {
    0
}

// ---- the process's side (dlls/ntdll/unix/file.c) ----

static AREA: AtomicUsize = AtomicUsize::new(0);
static ASKED: AtomicU32 = AtomicU32::new(0);
/// One thread at a time per process decides over the slots (conflict check + take). Tens of
/// nanoseconds, no system call inside; on its own line, away from the counters.
#[repr(align(128))]
struct Padded(Lock);
static LOCK: Padded = Padded(Lock::new());

/// handle key -> (record, generation), direct mapped: a learnt lease per recently locked handle.
const CACHE: usize = 64;
#[repr(align(128))]
struct Cache([[AtomicU64; 2]; CACHE]);
static CACHE_T: Cache = Cache([const { [AtomicU64::new(0), AtomicU64::new(0)] }; CACHE]);

pub static STAT_LOCAL_LOCK: AtomicU64 = AtomicU64::new(0);
pub static STAT_LOCAL_UNLOCK: AtomicU64 = AtomicU64::new(0);
pub static STAT_LOST_RACE: AtomicU64 = AtomicU64::new(0);

fn key_of(handle: u32, hgen: u32) -> Option<u64> {
    let index = (handle >> 2).checked_sub(1)? as u64;
    Some((index + 1) << 34 | (hgen as u64) << 2)
}

fn cache_slot(key: u64) -> &'static [AtomicU64; 2] {
    &CACHE_T.0[((key >> 34) as usize ^ (key >> 2) as usize) % CACHE]
}

fn current_key(handle: u32) -> Option<u64> {
    #[cfg(test)]
    if let Some(k) = tests_support::key(handle) {
        return Some(k);
    }
    obj::live(handle).and_then(|e| key_of(handle, e.hgen))
}

fn lookup(key: u64) -> Option<(usize, u32)> {
    let c = cache_slot(key);
    if c[0].load(Ordering::Relaxed) != key {
        return None;
    }
    let v = c[1].load(Ordering::Relaxed);
    Some(((v >> 32) as usize, v as u32))
}

fn forget(key: u64) {
    let c = cache_slot(key);
    if c[0].load(Ordering::Relaxed) == key {
        c[0].store(0, Ordering::Relaxed);
    }
}

fn on() -> bool {
    static STATE: AtomicU32 = AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"locklease", crate::family::Family::File);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

struct Held(#[allow(dead_code, reason = "held for its Drop, after the unlock")] signals::Held);
impl Held {
    fn new() -> Held {
        let held = signals::Held::new();
        LOCK.0.lock();
        Held(held)
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        // (the field's drop, after this, leaves the region)
        LOCK.0.unlock();
    }
}

/// A thread working on a record's slots: see "Reuse" in the module comment.
struct InRecord<'a>(&'a AtomicU32);
impl<'a> InRecord<'a> {
    fn new(l: &'a Lease) -> InRecord<'a> {
        l.busy.store(1, Ordering::SeqCst);
        InRecord(&l.busy)
    }
}
impl Drop for InRecord<'_> {
    fn drop(&mut self) {
        self.0.store(0, Ordering::Release);
    }
}

/// Takes a lock in `area`'s record `idx` if nothing there stands in the way. The caller holds the
/// process's lock. `None`: the server decides; `Some(())`: granted.
fn take(
    area: usize,
    idx: usize,
    generation: u32,
    start: u64,
    end: u64,
    shared: bool,
) -> Option<()> {
    if idx >= LEASES {
        return None;
    }
    let l = lease_at(area, idx);
    let _in = InRecord::new(l);
    if l.state.load(Ordering::SeqCst) != LIVE || l.generation.load(Ordering::Acquire) != generation
    {
        return None;
    }
    let mut free = None;
    for (i, s) in l.slots.iter().enumerate() {
        let st = s.st.load(Ordering::Acquire);
        if st == SLOT_FREE {
            free.get_or_insert(i);
            continue;
        }
        // imported: the lease is breaking, and a new slot could be imported as well, past this lock
        if st != SLOT_SHARED && st != SLOT_EXCL {
            return None;
        }
        // fd.c lock_fd: a shared request passes anything on the same fd, an exclusive one nothing
        if !shared
            && overlaps(
                s.start.load(Ordering::Relaxed),
                s.end.load(Ordering::Relaxed),
                start,
                end,
            )
        {
            return None;
        }
    }
    let s = &l.slots[free?];
    let local = if shared { SLOT_SHARED } else { SLOT_EXCL };
    s.start.store(start, Ordering::Relaxed);
    s.end.store(end, Ordering::Relaxed);
    s.st.store(local, Ordering::SeqCst);
    // the Dekker pair of `vmm_lease_srv_break`
    if l.state.load(Ordering::SeqCst) == LIVE {
        return Some(());
    }
    // broken meanwhile: either it never saw this slot (back to the server's path), or it imported it
    STAT_LOST_RACE.fetch_add(1, Ordering::Relaxed);
    match s
        .st
        .compare_exchange(local, SLOT_FREE, Ordering::SeqCst, Ordering::SeqCst)
    {
        Ok(_) => None,
        Err(_) => Some(()),
    }
}

/// Drops the lock of exactly this range (the server's `unlock_fd`). `false`: not a local lock.
fn give(area: usize, idx: usize, generation: u32, start: u64, end: u64) -> bool {
    if idx >= LEASES {
        return false;
    }
    let l = lease_at(area, idx);
    let _in = InRecord::new(l);
    // a broken lease has no local lock left: every one was imported or given before the import
    if l.state.load(Ordering::SeqCst) != LIVE || l.generation.load(Ordering::Acquire) != generation
    {
        return false;
    }
    for s in &l.slots {
        let st = s.st.load(Ordering::Acquire);
        if (st == SLOT_SHARED || st == SLOT_EXCL)
            && s.start.load(Ordering::Relaxed) == start
            && s.end.load(Ordering::Relaxed) == end
            && s.st
                .compare_exchange(st, SLOT_FREE, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            return true;
        }
    }
    false
}

/// ntdll `NtLockFile`, before the request: 1 when the lock was taken here.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_lock(handle: u32, offset: u64, count: u64, shared: i32) -> i32 {
    let area = AREA.load(Ordering::Acquire);
    if area == 0 || count == 0 {
        return 0;
    }
    let end = offset.wrapping_add(count);
    if end != 0 && end < offset {
        return 0;
    }
    let Some(key) = current_key(handle) else {
        return 0;
    };
    let _h = Held::new();
    let Some((idx, generation)) = lookup(key) else {
        return 0;
    };
    match take(area, idx, generation, offset, end, shared != 0) {
        Some(()) => {
            STAT_LOCAL_LOCK.fetch_add(1, Ordering::Relaxed);
            1
        }
        None => {
            // a broken lease stays broken: no more lookups for this handle
            if lease_at(area, idx.min(LEASES - 1))
                .state
                .load(Ordering::Acquire)
                != LIVE
            {
                forget(key);
            }
            0
        }
    }
}

/// ntdll `NtUnlockFile`, before the request: 1 when the lock was dropped here.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_unlock(handle: u32, offset: u64, count: u64) -> i32 {
    let area = AREA.load(Ordering::Acquire);
    if area == 0 {
        return 0;
    }
    let Some(key) = current_key(handle) else {
        return 0;
    };
    let _h = Held::new();
    let Some((idx, generation)) = lookup(key) else {
        return 0;
    };
    if give(area, idx, generation, offset, offset.wrapping_add(count)) {
        STAT_LOCAL_UNLOCK.fetch_add(1, Ordering::Relaxed);
        1
    } else {
        0
    }
}

/// ntdll, before a `lock_file` request: the handle's key (taken before the request, as a close and
/// reuse during it must not teach the new handle's key), 0 when no lease is to be asked for.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_ask(handle: u32) -> u64 {
    if AREA.load(Ordering::Acquire) == 0 {
        return 0;
    }
    current_key(handle).unwrap_or(0)
}

/// ntdll, after a `lock_file` reply that granted a lease.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_learn(handle: u32, key: u64, lease: u32, generation: u32) {
    if key == 0 || lease == 0 || current_key(handle) != Some(key) {
        return;
    }
    let _h = Held::new();
    let c = cache_slot(key);
    c[1].store(
        ((lease as u64 - 1) << 32) | generation as u64,
        Ordering::Relaxed,
    );
    c[0].store(key, Ordering::Relaxed);
}

/// ntdll, at `NtLockFile`: 1 exactly once when the process should ask for its area (the feature
/// is on and none was asked for yet).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_lease_need_area() -> i32 {
    if ASKED.load(Ordering::Relaxed) != 0 || !on() {
        return 0;
    }
    (ASKED.swap(1, Ordering::Relaxed) == 0) as i32
}

/// ntdll: the area's mapping (`AREA_SIZE` bytes shared with the server).
///
/// # Safety
/// `area` stays mapped for the life of the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_lease_set_area(area: *mut u8) {
    AREA.store(area as usize, Ordering::Release);
}

/// `[locks here, unlocks here, lost races]`.
pub fn stats() -> [u64; 3] {
    [
        STAT_LOCAL_LOCK.load(Ordering::Relaxed),
        STAT_LOCAL_UNLOCK.load(Ordering::Relaxed),
        STAT_LOST_RACE.load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests_support {
    /// A test's handle is its own key (no mirror in crate tests).
    pub fn key(handle: u32) -> Option<u64> {
        (handle != 0).then_some(((handle as u64) << 34) | 4)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    static SERIAL: Mutex<()> = Mutex::new(());

    #[repr(align(16384))]
    struct Page([u8; AREA_SIZE]);

    fn fresh_area() -> usize {
        let p: &'static mut Page = Box::leak(Box::new(Page([0; AREA_SIZE])));
        p.0.as_mut_ptr() as usize
    }

    fn setup() -> (std::sync::MutexGuard<'static, ()>, usize) {
        let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        for c in &CACHE_T.0 {
            c[0].store(0, Ordering::Relaxed);
        }
        let a = fresh_area();
        // SAFETY: leaked, lives for the process.
        unsafe { vmm_lease_set_area(a as *mut u8) };
        (g, a)
    }

    fn grant(a: usize, h: u32, start: u64, end: u64, shared: bool) -> u32 {
        let mut generation = 0;
        // SAFETY: a test area and a local out parameter.
        let i = unsafe {
            vmm_lease_srv_grant(a as *mut u8, start, end, shared as i32, &mut generation)
        };
        assert!(i >= 0);
        vmm_lease_learn(h, vmm_lease_ask(h), i as u32 + 1, generation);
        i as u32
    }

    fn brk(a: usize, i: u32) -> Vec<MovedLock> {
        let mut out = [MovedLock::default(); SLOTS];
        // SAFETY: a test area, room for SLOTS.
        let n = unsafe { vmm_lease_srv_break(a as *mut u8, i, out.as_mut_ptr()) };
        out[..n as usize].to_vec()
    }

    #[test]
    fn layout_is_128_byte_lines_in_one_16k_page() {
        assert_eq!(core::mem::align_of::<Lease>(), 128);
        assert_eq!(core::mem::size_of::<Lease>(), 256);
        assert_eq!(AREA_SIZE, 16384);
    }

    #[test]
    fn no_lease_no_fast_path() {
        let (_g, _a) = setup();
        assert_eq!(vmm_lease_lock(40, 0, 1, 0), 0, "nothing learnt");
        assert_eq!(vmm_lease_unlock(40, 0, 1), 0);
    }

    /// SQLite's sequence on one handle: PENDING, SHARED, drop PENDING, RESERVED, ...
    #[test]
    fn sqlite_sequence_runs_locally() {
        let (_g, a) = setup();
        const PENDING: u64 = 0x4000_0000;
        let i = grant(a, 44, PENDING, PENDING + 1, false);
        assert_eq!(vmm_lease_lock(44, PENDING + 2, 510, 1), 1, "SHARED");
        assert_eq!(vmm_lease_unlock(44, PENDING, 1), 1);
        assert_eq!(vmm_lease_lock(44, PENDING + 1, 1, 0), 1, "RESERVED");
        assert_eq!(vmm_lease_unlock(44, PENDING + 1, 1), 1);
        assert_eq!(vmm_lease_unlock(44, PENDING + 2, 510), 1);
        assert_eq!(brk(a, i), vec![], "nothing left");
    }

    #[test]
    fn exclusive_conflict_and_inexact_unlock_go_to_the_server() {
        let (_g, a) = setup();
        let _i = grant(a, 48, 100, 200, false);
        assert_eq!(
            vmm_lease_lock(48, 150, 10, 0),
            0,
            "exclusive over exclusive"
        );
        assert_eq!(
            vmm_lease_lock(48, 150, 10, 1),
            1,
            "shared on the same fd passes (fd.c)"
        );
        assert_eq!(vmm_lease_lock(48, 200, 10, 0), 1, "adjacent");
        assert_eq!(vmm_lease_unlock(48, 100, 50), 0, "not that range");
        assert_eq!(vmm_lease_unlock(48, 100, 100), 1);
        assert_eq!(
            vmm_lease_lock(48, 0, 0, 0),
            0,
            "zero length: the server's call"
        );
        assert_eq!(vmm_lease_lock(48, u64::MAX - 1, 8, 0), 0, "wrapping");
    }

    #[test]
    fn to_end_of_file_lock_overlaps() {
        assert!(overlaps(10, 0, 1000, 1001));
        assert!(!overlaps(10, 20, 20, 30));
        assert!(overlaps(10, 20, 0, 0));
        assert!(!overlaps(10, 20, 0, 10));
    }

    #[test]
    fn full_record_goes_to_the_server() {
        let (_g, a) = setup();
        let _i = grant(a, 52, 0, 1, false);
        for k in 1..SLOTS as u64 {
            assert_eq!(vmm_lease_lock(52, k * 10, 1, 0), 1);
        }
        assert_eq!(vmm_lease_lock(52, 1000, 1, 0), 0);
    }

    #[test]
    fn break_moves_the_locks_and_later_ops_go_to_the_server() {
        let (_g, a) = setup();
        let i = grant(a, 56, 5, 6, true);
        assert_eq!(vmm_lease_lock(56, 7, 1, 0), 1);
        let moved = brk(a, i);
        assert_eq!(moved.len(), 2);
        assert_eq!(
            moved[0],
            MovedLock {
                start: 5,
                end: 6,
                shared: 1,
                pad: 0
            }
        );
        assert_eq!(
            moved[1],
            MovedLock {
                start: 7,
                end: 8,
                shared: 0,
                pad: 0
            }
        );
        assert_eq!(vmm_lease_unlock(56, 5, 1), 0, "imported: the server's");
        assert_eq!(vmm_lease_lock(56, 100, 1, 0), 0, "broken");
        assert_eq!(vmm_lease_unlock(56, 7, 1), 0);
        assert_eq!(brk(a, i), vec![], "a second break finds nothing");
    }

    #[test]
    fn stale_generation_and_foreign_handles_do_not_match() {
        let (_g, a) = setup();
        let i = grant(a, 60, 0, 1, false);
        // SAFETY: a test area.
        unsafe { vmm_lease_srv_free(a as *mut u8, i) };
        let j = grant(a, 64, 0, 1, false);
        assert_eq!(i, j, "the record is reused");
        assert_eq!(
            vmm_lease_lock(60, 10, 1, 0),
            0,
            "the old handle's generation"
        );
        assert_eq!(vmm_lease_lock(64, 10, 1, 0), 1);
        assert_eq!(vmm_lease_unlock(60, 10, 1), 0);
    }

    #[test]
    fn hostile_record_is_range_checked_at_import() {
        let (_g, a) = setup();
        let i = grant(a, 68, 0, 1, false);
        let l = lease_at(a, i as usize);
        l.slots[1].start.store(100, Ordering::Relaxed);
        l.slots[1].end.store(50, Ordering::Relaxed);
        l.slots[1].st.store(SLOT_EXCL, Ordering::SeqCst);
        l.slots[2].st.store(0xdead, Ordering::SeqCst);
        let m = brk(a, i);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].start, 0);
        // out of range records are ignored
        // SAFETY: a test area; an index out of range never writes to the null out.
        let moved = unsafe { vmm_lease_srv_break(a as *mut u8, 1000, core::ptr::null_mut()) };
        assert_eq!(moved, 0);
        // SAFETY: a test area.
        unsafe { vmm_lease_srv_free(a as *mut u8, 1000) };
    }

    /// A break has imported one lock while a thread that saw LIVE scans the slots: the thread must not
    /// take a slot next to it (the import could reach that one too and grant an overlap).
    #[test]
    fn take_stops_at_an_imported_slot() {
        let (_g, a) = setup();
        grant(a, 41, 0, 10, false);
        let l = lease_at(a, 0);
        l.slots[0].st.store(IMPORTED, Ordering::SeqCst);
        assert_eq!(
            vmm_lease_lock(41, 5, 1, 0),
            0,
            "exclusive over the imported lock"
        );
        assert_eq!(vmm_lease_lock(41, 500, 1, 1), 0, "not even elsewhere");
        for s in &l.slots[1..] {
            assert_eq!(s.st.load(Ordering::SeqCst), SLOT_FREE, "no slot was taken");
        }
    }

    #[test]
    fn private_path_rule() {
        let p = b"/e/pfx".as_slice();
        assert!(path_is_private(b"/e/pfx/drive_c/a.db", p));
        assert!(path_is_private(b"/e/pfx/drive_c/users/x/a.db", p));
        assert!(!path_is_private(b"/e/pfx/drive_c/", p));
        assert!(!path_is_private(b"/e/pfx/drive_c2/a.db", p));
        assert!(!path_is_private(b"/e/pfx/a.db", p));
        assert!(!path_is_private(b"/e/pfx2/drive_c/a.db", p));
        assert!(!path_is_private(b"/Users/o/Shared/a.db", p));
        assert!(
            !path_is_private(b"/e/PFX/drive_c/a.db", p),
            "a case difference fails toward no lease"
        );
        assert!(!path_is_private(b"/drive_c/a.db", b""));
    }

    /// A real prefix on disk: what a lease may and may not cover.
    #[cfg(target_os = "macos")]
    #[test]
    fn private_check_on_real_files() {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("vmm-lease-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pfx = root.join("pfx");
        let outside = root.join("outside");
        std::fs::create_dir_all(pfx.join("drive_c/sub")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(pfx.join("drive_c/sub/a.db"), b"x").unwrap();
        std::fs::write(pfx.join("top.db"), b"x").unwrap();
        std::fs::write(outside.join("shared.db"), b"x").unwrap();
        std::fs::write(pfx.join("drive_c/twin.db"), b"x").unwrap();
        std::fs::hard_link(pfx.join("drive_c/twin.db"), outside.join("twin.db")).unwrap();
        symlink(outside.join("shared.db"), pfx.join("drive_c/link.db")).unwrap();
        symlink(&outside, pfx.join("drive_c/granted")).unwrap();
        symlink(&pfx, root.join("pfx-link")).unwrap();
        let config = std::fs::File::open(&pfx).unwrap();
        let config_fd = config.as_raw_fd();
        let check = |p: std::path::PathBuf, cfg: i32| {
            let f = std::fs::File::open(&p).unwrap();
            vmm_lease_srv_private(f.as_raw_fd(), cfg)
        };
        assert_eq!(
            check(pfx.join("drive_c/sub/a.db"), config_fd),
            1,
            "the environment's own"
        );
        let by_link = std::fs::File::open(root.join("pfx-link")).unwrap();
        assert_eq!(
            check(pfx.join("drive_c/sub/a.db"), by_link.as_raw_fd()),
            1,
            "a linked prefix"
        );
        assert_eq!(check(pfx.join("top.db"), config_fd), 0, "outside drive_c");
        assert_eq!(
            check(outside.join("shared.db"), config_fd),
            0,
            "outside the prefix"
        );
        assert_eq!(
            check(pfx.join("drive_c/link.db"), config_fd),
            0,
            "a symlink out"
        );
        assert_eq!(
            check(pfx.join("drive_c/granted/shared.db"), config_fd),
            0,
            "a grant link"
        );
        assert_eq!(
            check(pfx.join("drive_c/twin.db"), config_fd),
            0,
            "a second hard link"
        );
        assert_eq!(
            check(pfx.join("drive_c/sub"), config_fd),
            0,
            "not a regular file"
        );
        assert_eq!(vmm_lease_srv_private(-1, config_fd), 0, "a bad fd");
        let good = std::fs::File::open(pfx.join("drive_c/sub/a.db")).unwrap();
        assert_eq!(
            vmm_lease_srv_private(good.as_raw_fd(), -1),
            0,
            "a bad prefix fd"
        );

        // a fcntl lock of another process (another wineserver, a Mac program)
        let path = pfx.join("drive_c/sub/a.db");
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let (mut to_parent, mut to_child) = ([0i32; 2], [0i32; 2]);
        // SAFETY: local arrays of two; the child uses async-signal-safe calls only and always exits.
        unsafe {
            assert_eq!(libc::pipe(to_parent.as_mut_ptr()), 0);
            assert_eq!(libc::pipe(to_child.as_mut_ptr()), 0);
            let pid = libc::fork();
            assert!(pid >= 0);
            if pid == 0 {
                let mut lock: libc::flock = core::mem::zeroed();
                lock.l_type = libc::F_WRLCK as _;
                lock.l_whence = libc::SEEK_SET as _;
                lock.l_start = 40;
                lock.l_len = 1;
                let ok = libc::fcntl(held.as_raw_fd(), libc::F_SETLK, &mut lock) == 0;
                let b = [ok as u8];
                libc::write(to_parent[1], b.as_ptr().cast(), 1);
                let mut r = [0u8; 1];
                libc::read(to_child[0], r.as_mut_ptr().cast(), 1);
                libc::_exit(0);
            }
            let mut b = [0u8; 1];
            assert_eq!(libc::read(to_parent[0], b.as_mut_ptr().cast(), 1), 1);
            assert_eq!(b[0], 1, "the child holds the lock");
            assert_eq!(
                check(path.clone(), config_fd),
                0,
                "a lock of another process"
            );
            libc::write(to_child[1], b.as_ptr().cast(), 1);
            let mut status = 0;
            libc::waitpid(pid, &mut status, 0);
            for fd in to_parent.iter().chain(to_child.iter()) {
                libc::close(*fd);
            }
        }
        assert_eq!(check(path, config_fd), 1, "free again");
        drop(held);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A preempted thread may still be inside a record: the record is not granted again until it left.
    #[test]
    fn grant_skips_a_record_a_thread_is_in() {
        let (_g, a) = setup();
        let i = grant(a, 40, 0, 10, false) as usize;
        // SAFETY: a test area.
        unsafe { vmm_lease_srv_free(a as *mut u8, i as u32) };
        let l = lease_at(a, i);
        let in_it = InRecord::new(l);
        let mut generation = 0;
        // SAFETY: a test area and a local out parameter.
        let j = unsafe { vmm_lease_srv_grant(a as *mut u8, 0, 1, 0, &mut generation) };
        assert_ne!(j as usize, i);
        drop(in_it);
        // SAFETY: a test area.
        unsafe { vmm_lease_srv_free(a as *mut u8, j as u32) };
        // SAFETY: a test area and a local out parameter.
        let k = unsafe { vmm_lease_srv_grant(a as *mut u8, 0, 1, 0, &mut generation) };
        assert_eq!(k as usize, i.min(j as usize));
    }

    /// The Dekker race: threads take and drop locks while the server breaks. Every lock a thread
    /// was granted and not dropped locally must be in the server's list exactly once, and every
    /// lock the thread took back must not.
    #[test]
    fn stress_break_races_lock_and_unlock() {
        let (_g, a) = setup();
        for round in 0..300u64 {
            for c in &CACHE_T.0 {
                c[0].store(0, Ordering::Relaxed);
            }
            let area = fresh_area();
            // SAFETY: leaked, lives for the process.
            unsafe { vmm_lease_set_area(area as *mut u8) };
            let i = grant(area, 72, 0, 1, false);
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let mut ts = Vec::new();
            for t in 0..3u64 {
                let stop = stop.clone();
                ts.push(std::thread::spawn(move || {
                    // a thread's own byte range: no conflicts between threads
                    let base = (t + 1) * 1000 + round * 100_000;
                    let mut held = None;
                    let mut n = 0;
                    while !stop.load(Ordering::Relaxed) {
                        match held {
                            None => {
                                if vmm_lease_lock(72, base + n, 1, 0) == 1 {
                                    held = Some(base + n);
                                    n += 1;
                                } else {
                                    return (None, true);
                                }
                            }
                            Some(s) => {
                                if vmm_lease_unlock(72, s, 1) == 1 {
                                    held = None;
                                } else {
                                    // the server has it now
                                    return (Some(s), false);
                                }
                            }
                        }
                    }
                    (held, false)
                }));
            }
            if round % 3 == 0 {
                std::thread::yield_now();
            }
            let moved = brk(area, i);
            stop.store(true, Ordering::Relaxed);
            let mut moved_starts: Vec<u64> = moved.iter().map(|m| m.start).collect();
            moved_starts.retain(|s| *s != 0); // the granted lock at 0
            let mut held: Vec<u64> = ts.into_iter().filter_map(|t| t.join().unwrap().0).collect();
            moved_starts.sort();
            held.sort();
            assert_eq!(moved_starts, held, "round {round}");
        }
        let _ = a;
    }
}
