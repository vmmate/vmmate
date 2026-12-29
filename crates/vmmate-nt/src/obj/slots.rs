// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The process's local handle table (docs/designs/k2-handles.md §2.2): per handle index, the
//! generation it was filled for, the cached Unix descriptor with its type, access and options
//! (or the error the server gave for a handle without one), and the CLOSING mark of a close
//! queued in process. It replaces Wine's `fd_cache` when the OBJ family is on.
//!
//! Storage: 128 lazily mapped blocks of 8,192 slots (the first static), 16 bytes per slot, as
//! Wine's cache (blocks of the same span); no malloc, so every call is safe in Wine's unix code.
//!
//! Slot words: `w0 = hgen:32 | fd + 1:24 | state:8`, `w1 = type:5 | access:3 | options:24`, or
//! the cached error status when `state & ERR`. `w1` is written before `w0` publishes it;
//! readers check `w0` around their read of `w1`. Adds are serialized by the caller (Wine's
//! `fd_cache_mutex`); removes and the CLOSING mark use compare-and-swap.

use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

pub const BLOCK_SLOTS: usize = 8192;
pub const BLOCKS: usize = 128;
pub const MAX_INDEX: usize = BLOCK_SLOTS * BLOCKS;
const SLOT_BYTES: usize = 16;

pub const ST_CLOSING: u8 = 1;
pub const ST_ERR: u8 = 2;
/// K4 (docs/designs/k4-file-io.md): this process opened the object (create_file), so no other
/// process holds a handle to it unless this one duplicated it out.
pub const ST_OWN: u8 = 4;
/// ST_HIDDEN is known for the file's current name (cleared by a rename through this handle).
pub const ST_NAME: u8 = 8;
/// The file's Unix name is a dot file (Windows' hidden attribute in Wine's view).
pub const ST_HIDDEN: u8 = 16;
/// K5.4d (docs/designs/k5-sections.md §10): this process opened the object with data or delete
/// access and a share mode without `FILE_SHARE_WRITE`, so while the handle is open no other open
/// (in any process) can write the file or map it writable: the server's sharing check refused any
/// such open before it and refuses any after it.
pub const ST_NOWRITERS: u8 = 32;
/// IO1 (docs/designs/k4-file-io.md, "IO1 part b"): FILE_SKIP_COMPLETION_PORT_ON_SUCCESS was set on
/// the handle (FileIoCompletionNotificationInformation succeeded through it). Windows never clears it.
pub const ST_SKIPPORT: u8 = 64;
pub const ST_INFO: u8 = ST_OWN | ST_NAME | ST_HIDDEN | ST_NOWRITERS | ST_SKIPPORT;

#[repr(C)]
pub struct Slot {
    pub w0: AtomicU64,
    pub w1: AtomicU64,
}

#[allow(
    clippy::declare_interior_mutable_const,
    reason = "initialiser of a static array of atomics: each use is a fresh copy"
)]
const EMPTY: Slot = Slot {
    w0: AtomicU64::new(0),
    w1: AtomicU64::new(0),
};
static FIRST: [Slot; BLOCK_SLOTS] = [EMPTY; BLOCK_SLOTS];
static BLOCKS_PTR: [AtomicPtr<Slot>; BLOCKS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; BLOCKS];

#[inline]
pub const fn pack(hgen: u32, fd_plus_1: u32, state: u8) -> u64 {
    (hgen as u64) << 32 | ((fd_plus_1 as u64) & 0xff_ffff) << 8 | state as u64
}

#[inline]
pub fn gen_of(w0: u64) -> u32 {
    (w0 >> 32) as u32
}

#[inline]
pub fn fd_of(w0: u64) -> i32 {
    ((w0 >> 8) & 0xff_ffff) as i32 - 1
}

#[inline]
pub fn state_of(w0: u64) -> u8 {
    w0 as u8
}

/// Largest descriptor the slot can hold (24 bits for fd + 1).
pub const FD_MAX: i32 = 0xff_fffe;

#[inline]
pub fn info(ty: u32, access: u32, options: u32) -> u64 {
    (ty as u64 & 0x1f) | (access as u64 & 7) << 5 | (options as u64 & 0xff_ffff) << 8
}

#[inline]
pub fn info_parts(w1: u64) -> (u32, u32, u32) {
    (
        (w1 & 0x1f) as u32,
        ((w1 >> 5) & 7) as u32,
        ((w1 >> 8) & 0xff_ffff) as u32,
    )
}

/// The slot of handle index `index` (None beyond the table; `create` maps its block).
pub fn slot(index: usize, create: bool) -> Option<&'static Slot> {
    if index >= MAX_INDEX {
        return None;
    }
    let (b, i) = (index / BLOCK_SLOTS, index % BLOCK_SLOTS);
    if b == 0 {
        return Some(&FIRST[i]);
    }
    let mut p = BLOCKS_PTR[b].load(Ordering::Acquire);
    if p.is_null() {
        if !create {
            return None;
        }
        // SAFETY: anonymous zeroed memory, never unmapped once published.
        let m = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                BLOCK_SLOTS * SLOT_BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if m == libc::MAP_FAILED {
            return None;
        }
        match BLOCKS_PTR[b].compare_exchange(
            core::ptr::null_mut(),
            m.cast(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => p = m.cast(),
            Err(other) => {
                // SAFETY: our own mapping, never published.
                unsafe { libc::munmap(m, BLOCK_SLOTS * SLOT_BYTES) };
                p = other;
            }
        }
    }
    // SAFETY: a published block of BLOCK_SLOTS slots.
    Some(unsafe { &*p.add(i) })
}

/// A consistent (w0, w1) pair of a slot.
#[inline]
pub fn read(s: &Slot) -> (u64, u64) {
    loop {
        let a = s.w0.load(Ordering::Acquire);
        let b = s.w1.load(Ordering::Acquire);
        if s.w0.load(Ordering::Acquire) == a {
            return (a, b);
        }
    }
}

/// What a lookup found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cached {
    /// fd, type, access, options
    Fd(i32, u32, u32, u32),
    /// the server's error for this handle (no descriptor)
    Err(u32),
    Miss,
}

/// The cached descriptor of index `index` valid for generation `gen` (`None` = no mirror:
/// any generation).
pub fn get(index: usize, hgen: Option<u32>) -> Cached {
    let Some(s) = slot(index, false) else {
        return Cached::Miss;
    };
    let (w0, w1) = read(s);
    if w0 == 0 || state_of(w0) & ST_CLOSING != 0 || hgen.is_some_and(|g| g != gen_of(w0)) {
        return Cached::Miss;
    }
    if state_of(w0) & ST_ERR != 0 {
        return Cached::Err(w1 as u32);
    }
    let fd = fd_of(w0);
    if fd < 0 {
        return Cached::Miss;
    }
    let (t, a, o) = info_parts(w1);
    Cached::Fd(fd, t, a, o)
}

/// Caches `fd` (or the error `status` when `fd` < 0) for index `index`, generation `gen`.
/// Returns false when it cannot (the caller keeps ownership of `fd`). A descriptor left in the
/// slot for an older generation (its handle was closed from outside) is closed here.
pub fn add(index: usize, hgen: u32, fd: i32, status: u32, w1: u64) -> bool {
    if fd > FD_MAX {
        return false;
    }
    let Some(s) = slot(index, true) else {
        return false;
    };
    let new = if fd >= 0 {
        pack(hgen, fd as u32 + 1, 0)
    } else {
        pack(hgen, 0, ST_ERR)
    };
    let mut old = s.w0.load(Ordering::Acquire);
    loop {
        // the same generation already holds something (or is being closed): keep it
        if old != 0 && gen_of(old) == hgen && state_of(old) & ST_CLOSING != 0 {
            return false;
        }
        if old != 0 && gen_of(old) == hgen && (fd_of(old) >= 0 || state_of(old) & ST_ERR != 0) {
            return false;
        }
        // publish w1 under a cleared w0 so no reader pairs the new w1 with the old w0
        match s
            .w0
            .compare_exchange(old, 0, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => break,
            Err(cur) => old = cur,
        }
    }
    s.w1.store(if fd >= 0 { w1 } else { status as u64 }, Ordering::Release);
    s.w0.store(new, Ordering::Release);
    let stale = fd_of(old);
    if stale >= 0 && state_of(old) & ST_ERR == 0 {
        // SAFETY: a descriptor this table owned for a handle that no longer exists.
        unsafe { libc::close(stale) };
    }
    true
}

/// Takes the cached descriptor of `index` out (returned for the caller to close; -1 if none)
/// and forgets a cached error; a CLOSING mark stays (the value is still being closed).
pub fn remove(index: usize) -> i32 {
    let Some(s) = slot(index, false) else {
        return -1;
    };
    let mut old = s.w0.load(Ordering::Acquire);
    loop {
        if old == 0 {
            return -1;
        }
        let keep = if state_of(old) & ST_CLOSING != 0 {
            pack(gen_of(old), 0, ST_CLOSING)
        } else {
            0
        };
        match s
            .w0
            .compare_exchange(old, keep, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                return if state_of(old) & ST_ERR == 0 {
                    fd_of(old)
                } else {
                    -1
                };
            }
            Err(cur) => old = cur,
        }
    }
}

/// Marks index `index` CLOSING for generation `gen`: true for exactly one caller per
/// generation. The cached descriptor stays until [`finish_close`].
pub fn mark_closing(index: usize, hgen: u32) -> bool {
    let Some(s) = slot(index, true) else {
        return false;
    };
    let mut old = s.w0.load(Ordering::Acquire);
    loop {
        let new = if old != 0 && gen_of(old) == hgen {
            if state_of(old) & ST_CLOSING != 0 {
                return false;
            }
            old | ST_CLOSING as u64
        } else {
            // empty, or left from an older generation (its descriptor goes in finish_close)
            pack(hgen, 0, ST_CLOSING)
        };
        match s
            .w0
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                if old != 0 && gen_of(old) != hgen {
                    let stale = fd_of(old);
                    if stale >= 0 && state_of(old) & ST_ERR == 0 {
                        // SAFETY: owned by this table, for a handle that no longer exists.
                        unsafe { libc::close(stale) };
                    }
                }
                return true;
            }
            Err(cur) => old = cur,
        }
    }
}

/// Undoes [`mark_closing`] (the close could not be queued).
pub fn unmark_closing(index: usize, hgen: u32) {
    let Some(s) = slot(index, false) else { return };
    let mut old = s.w0.load(Ordering::Acquire);
    while gen_of(old) == hgen && state_of(old) & ST_CLOSING != 0 {
        let new = if fd_of(old) >= 0 || state_of(old) & ST_ERR != 0 {
            old & !(ST_CLOSING as u64)
        } else {
            0
        };
        match s
            .w0
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return,
            Err(cur) => old = cur,
        }
    }
}

/// The close of `(index, hgen)` was queued: drops the descriptor (returned to close) and keeps
/// the CLOSING mark until the index gets a new generation.
pub fn finish_close(index: usize, hgen: u32) -> i32 {
    let Some(s) = slot(index, false) else {
        return -1;
    };
    let mut old = s.w0.load(Ordering::Acquire);
    loop {
        if gen_of(old) != hgen || state_of(old) & ST_CLOSING == 0 {
            return -1;
        }
        let new = pack(hgen, 0, ST_CLOSING);
        match s
            .w0
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => {
                return if state_of(old) & ST_ERR == 0 {
                    fd_of(old)
                } else {
                    -1
                };
            }
            Err(cur) => old = cur,
        }
    }
}

/// The K4 information bits of a slot holding a descriptor for generation `hgen` (0 otherwise).
pub fn info_flags(index: usize, hgen: Option<u32>) -> u8 {
    let Some(s) = slot(index, false) else {
        return 0;
    };
    let w0 = s.w0.load(Ordering::Acquire);
    if w0 == 0
        || fd_of(w0) < 0
        || state_of(w0) & (ST_CLOSING | ST_ERR) != 0
        || hgen.is_some_and(|g| g != gen_of(w0))
    {
        return 0;
    }
    state_of(w0) & ST_INFO
}

/// Sets and clears K4 information bits on a slot holding a descriptor for `hgen`; false when the
/// slot holds no descriptor for that generation.
pub fn change_flags(index: usize, hgen: Option<u32>, set: u8, clear: u8) -> bool {
    let Some(s) = slot(index, false) else {
        return false;
    };
    let mut old = s.w0.load(Ordering::Acquire);
    loop {
        if old == 0
            || fd_of(old) < 0
            || state_of(old) & (ST_CLOSING | ST_ERR) != 0
            || hgen.is_some_and(|g| g != gen_of(old))
        {
            return false;
        }
        let st = (state_of(old) & !(clear & ST_INFO)) | (set & ST_INFO);
        let new = (old & !0xff) | st as u64;
        match s
            .w0
            .compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return true,
            Err(cur) => old = cur,
        }
    }
}

/// Whether `(index, hgen)` is marked CLOSING.
pub fn is_closing(index: usize, hgen: u32) -> bool {
    slot(index, false).is_some_and(|s| {
        let w0 = s.w0.load(Ordering::Acquire);
        gen_of(w0) == hgen && state_of(w0) & ST_CLOSING != 0
    })
}

#[cfg(test)]
pub(crate) fn reset_for_tests() {
    for s in &FIRST {
        s.w0.store(0, Ordering::Relaxed);
        s.w1.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::obj::TEST_LOCK as LOCK;

    // indices private to these tests (the table is process-wide)
    const I: usize = 7000;

    fn devnull() -> i32 {
        // SAFETY: a NUL-terminated C string literal path.
        unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) }
    }

    fn is_open(fd: i32) -> bool {
        // SAFETY: F_GETFD takes no pointer; a closed fd just fails.
        unsafe { libc::fcntl(fd, libc::F_GETFD) != -1 }
    }

    #[test]
    fn pack_round_trip() {
        let w = pack(0xdead_beef, 42, ST_CLOSING);
        assert_eq!(
            (gen_of(w), fd_of(w), state_of(w)),
            (0xdead_beef, 41, ST_CLOSING)
        );
        let i = info(3, 7, 0x123456);
        assert_eq!(info_parts(i), (3, 7, 0x123456));
    }

    #[test]
    fn add_get_remove() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let fd = devnull();
        assert!(add(I, 5, fd, 0, info(1, 3, 0x20)));
        assert_eq!(get(I, Some(5)), Cached::Fd(fd, 1, 3, 0x20));
        assert_eq!(get(I, None), Cached::Fd(fd, 1, 3, 0x20));
        // another generation: not this handle
        assert_eq!(get(I, Some(6)), Cached::Miss);
        // the same generation is not replaced
        let fd2 = devnull();
        assert!(!add(I, 5, fd2, 0, info(1, 3, 0)));
        assert_eq!(remove(I), fd);
        assert_eq!(get(I, Some(5)), Cached::Miss);
        // SAFETY: closes the descriptor this test opened; the table no longer holds it (removed
        // above).
        unsafe { libc::close(fd) };
        // errors are cached too
        assert!(add(I, 5, -1, 0xc000_0024, 0));
        assert_eq!(get(I, Some(5)), Cached::Err(0xc000_0024));
        assert_eq!(remove(I), -1);
        // a newer generation replaces an old descriptor and closes it
        assert!(add(I, 5, fd2, 0, info(1, 1, 0)));
        let fd3 = devnull();
        assert!(add(I, 9, fd3, 0, info(1, 1, 0)));
        assert!(!is_open(fd2));
        assert_eq!(remove(I), fd3);
        // SAFETY: closes the descriptor this test opened; the table no longer holds it (removed
        // above).
        unsafe { libc::close(fd3) };
    }

    #[test]
    fn closing_marks() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let i = I + 1;
        let fd = devnull();
        assert!(add(i, 3, fd, 0, info(1, 1, 0)));
        assert!(mark_closing(i, 3));
        assert!(!mark_closing(i, 3), "one closer per generation");
        assert_eq!(get(i, Some(3)), Cached::Miss);
        assert!(is_closing(i, 3));
        // remove keeps the mark
        assert_eq!(remove(i), fd);
        assert!(is_closing(i, 3));
        assert_eq!(finish_close(i, 3), -1);
        // SAFETY: closes the descriptor this test opened; the table no longer holds it (removed
        // above).
        unsafe { libc::close(fd) };
        // a new generation is a different handle
        assert!(!is_closing(i, 4));
        assert!(mark_closing(i, 4));
        unmark_closing(i, 4);
        assert!(!is_closing(i, 4));
        assert_eq!(get(i, Some(4)), Cached::Miss);
        // unmark keeps a descriptor
        let fd = devnull();
        assert!(add(i, 4, fd, 0, info(1, 1, 0)));
        assert!(mark_closing(i, 4));
        unmark_closing(i, 4);
        assert_eq!(get(i, Some(4)), Cached::Fd(fd, 1, 1, 0));
        assert!(mark_closing(i, 4));
        assert_eq!(finish_close(i, 4), fd);
        // SAFETY: closes the descriptor this test opened; finish_close handed it back.
        unsafe { libc::close(fd) };
        // a CLOSING generation refuses adds
        assert!(!add(i, 4, devnull_closed(), 0, 0));
    }

    #[test]
    fn one_closer_per_generation_across_threads() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for round in 0..200u32 {
            let i = I + 2;
            let wins: usize = std::thread::scope(|sc| {
                let hs: Vec<_> = (0..4)
                    .map(|_| sc.spawn(move || mark_closing(i, round + 1) as usize))
                    .collect();
                hs.into_iter().map(|h| h.join().unwrap()).sum()
            });
            assert_eq!(wins, 1);
        }
    }

    fn devnull_closed() -> i32 {
        let fd = devnull();
        // SAFETY: closes the descriptor just opened; only its (now stale) number is used
        // afterwards.
        unsafe { libc::close(fd) };
        fd
    }

    #[test]
    fn blocks_beyond_the_first() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let i = BLOCK_SLOTS * 3 + 17;
        assert_eq!(get(i, None), Cached::Miss);
        assert!(slot(i, false).is_none());
        let fd = devnull();
        assert!(add(i, 1, fd, 0, info(2, 1, 0)));
        assert_eq!(get(i, Some(1)), Cached::Fd(fd, 2, 1, 0));
        assert_eq!(remove(i), fd);
        // SAFETY: closes the descriptor this test opened; the table no longer holds it (removed
        // above).
        unsafe { libc::close(fd) };
        assert!(slot(MAX_INDEX, true).is_none());
    }
}
