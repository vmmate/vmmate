// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The wineserver's side of the message queue object (docs/designs/inproc-msgqueue-afd.md §5a,
//! §5d A3, A5). One [`MsgqSrv`] per process, in private anonymous memory: the process can write
//! the whole shm object, so the server's bookkeeping (which areas are free, their generations,
//! which directory slot is whose) never lives there and is never read from there.

use super::area::{AREA_SIZE, Area};
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// "MMSQ", the header's first word.
pub const MAGIC: u32 = 0x5153_4d4d;
/// Areas per process; a thread past that stays on the server path.
pub const AREAS: usize = 256;
/// The header page.
pub const HDR_SIZE: usize = 16384;
/// Bytes of the shm object. Untouched pages cost nothing: only pages of areas in use are resident.
pub const SIZE: usize = HDR_SIZE + AREAS * AREA_SIZE;
/// Directory slots, by `(tid >> 2) & (DIR - 1)` (Windows thread ids are multiples of 4).
pub const DIR: usize = 1024;
/// Where the directory starts in the header page, after the header's own line.
pub const DIR_OFF: usize = 128;
/// The window-tree stamp in the header's line (hit.rs): 0 while the server's `hitcache` switch is
/// off; otherwise the server's count of window changes, written into every process's header before
/// the reply of the request that made the change.
pub const STAMP_OFF: usize = 64;

const _: () = assert!(DIR_OFF + DIR * 8 <= HDR_SIZE);
const _: () = assert!(STAMP_OFF >= 12 && STAMP_OFF + 8 <= DIR_OFF && STAMP_OFF.is_multiple_of(8));

/// A directory entry: `tid:32 | area:16 | gen:16`, 0 when empty.
#[inline]
pub const fn dir_entry(tid: u32, area: u16, r#gen: u16) -> u64 {
    tid as u64 | (area as u64) << 32 | (r#gen as u64) << 48
}

#[inline]
pub const fn dir_slot(tid: u32) -> usize {
    (tid as usize >> 2) & (DIR - 1)
}

/// How long a released area rests before another thread gets it. A reaped thread still running
/// inside an entry point has the generation checks for the stacks and the waiter; this makes the
/// rest of its stale writes (§5d A9) land in an area nobody uses.
pub const REST_100NS: u64 = 10_000_000;

const FREE: u8 = 0;
const USED: u8 = 1;
/// A stopped poster may still hold a node here, or the process wrote nonsense: never reused.
const QUARANTINED: u8 = 2;

pub struct MsgqSrv {
    map: *mut u8,
    gens: [u16; AREAS],
    state: [u8; AREAS],
    /// When each area was released, in Mach ticks; 0 when it never was.
    freed_at: [u64; AREAS],
    /// Next-fit: where the next search for a free area starts.
    next: u16,
    /// The tid in each directory slot (0: empty), and which slot each area took.
    dir_tid: [u32; DIR],
    area_slot: [u16; AREAS],
    /// Every live object, for the window-tree stamp (`REGISTRY`'s lock).
    reg_prev: *mut MsgqSrv,
    reg_next: *mut MsgqSrv,
}

const SRV_BYTES: usize = core::mem::size_of::<MsgqSrv>().div_ceil(HDR_SIZE) * HDR_SIZE;

impl MsgqSrv {
    fn area(&self, i: usize) -> &Area {
        // SAFETY: i < AREAS (callers check), and the mapping of SIZE bytes lives as long as self.
        // Area is all atomics and plain data any bit pattern of which is valid for the server,
        // which bounds everything it reads from it.
        unsafe { &*(self.map.add(HDR_SIZE + i * AREA_SIZE) as *const Area) }
    }

    fn dir(&self, slot: usize) -> &AtomicU64 {
        // SAFETY: slot < DIR (dir_slot's mask), inside the header page of the mapping; aligned 8.
        unsafe { AtomicU64::from_ptr((self.map.add(DIR_OFF) as *mut u64).add(slot)) }
    }

    fn live(&self, i: u32) -> Option<&Area> {
        let i = i as usize;
        (i < AREAS && self.state[i] == USED).then(|| self.area(i))
    }

    /// A new area for thread `tid`; `Some((index, generation))`. `None`: all taken, or the thread's
    /// directory slot belongs to another thread: the thread stays on the server path.
    pub fn alloc(&mut self, tid: u32, posted: u32, timers: u32) -> Option<(u16, u16)> {
        self.alloc_at(tid, posted, timers, crate::sync::os::now())
    }

    /// [`MsgqSrv::alloc`] at time `now`, in Mach ticks. Next-fit, skipping an area released less
    /// than [`REST_100NS`] ago; a thread that finds none stays on the server path.
    pub(crate) fn alloc_at(
        &mut self,
        tid: u32,
        posted: u32,
        timers: u32,
        now: u64,
    ) -> Option<(u16, u16)> {
        let slot = dir_slot(tid);
        if tid == 0 || self.dir_tid[slot] != 0 {
            return None;
        }
        let rest = crate::sync::os::ticks_from_100ns(REST_100NS);
        let start = self.next as usize;
        let i = (0..AREAS).map(|k| (start + k) % AREAS).find(|&i| {
            self.state[i] == FREE
                && (self.freed_at[i] == 0 || now.saturating_sub(self.freed_at[i]) >= rest)
        })?;
        self.next = ((i + 1) % AREAS) as u16;
        let r#gen = self.gens[i] + 1;
        self.state[i] = USED;
        self.gens[i] = r#gen;
        self.dir_tid[slot] = tid;
        self.area_slot[i] = slot as u16;
        self.area(i).init(r#gen, tid, posted, timers);
        self.dir(slot)
            .store(dir_entry(tid, i as u16, r#gen), Ordering::Release);
        Some((i as u16, r#gen))
    }

    /// The owner's queue is gone (or it detached): no more posts here. The area goes back to the
    /// pool only if the audit proves no poster can still write to it.
    pub fn release(&mut self, i: u32) {
        self.release_at(i, crate::sync::os::now());
    }

    /// [`MsgqSrv::release`] at time `now`, in Mach ticks.
    pub(crate) fn release_at(&mut self, i: u32, now: u64) {
        let i = i as usize;
        if i >= AREAS || self.state[i] != USED {
            return;
        }
        let slot = self.area_slot[i] as usize;
        self.dir_tid[slot] = 0;
        self.dir(slot).store(0, Ordering::Release);
        let (old, new) = (self.gens[i], self.gens[i].wrapping_add(1));
        let clean = self.area(i).freeze_audit(old, new);
        self.gens[i] = new;
        self.freed_at[i] = now.max(1);
        // the next owner takes new + 1: keep a generation from ever coming back
        self.state[i] = if clean && new < u16::MAX - 1 {
            FREE
        } else {
            QUARANTINED
        };
    }

    #[cfg(test)]
    #[cfg(all(test, not(loom)))]
    pub(crate) fn state_of(&self, i: usize) -> u8 {
        self.state[i]
    }
}

/// The live objects (their `reg_next` chain) and the window-tree stamp, under one spin lock: the
/// wineserver is single-threaded, so it never spins there; the crate's tests make objects from
/// several threads.
struct Registry {
    lock: AtomicU32,
    head: core::cell::UnsafeCell<*mut MsgqSrv>,
    stamp: core::cell::UnsafeCell<u64>,
}

// SAFETY: `head`, `stamp` and the objects' `reg_prev`/`reg_next` are only touched with `lock` held.
unsafe impl Sync for Registry {}

static REGISTRY: Registry = Registry {
    lock: AtomicU32::new(0),
    head: core::cell::UnsafeCell::new(core::ptr::null_mut()),
    stamp: core::cell::UnsafeCell::new(1),
};

impl Registry {
    fn with<R>(&self, f: impl FnOnce(&mut *mut MsgqSrv, &mut u64) -> R) -> R {
        while self
            .lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: the lock is held.
        let r = unsafe { f(&mut *self.head.get(), &mut *self.stamp.get()) };
        self.lock.store(0, Ordering::Release);
        r
    }
}

fn stamp_word(map: *mut u8) -> &'static AtomicU64 {
    // SAFETY: STAMP_OFF is inside the header line of a live mapping of SIZE bytes, aligned 8.
    unsafe { AtomicU64::from_ptr(map.add(STAMP_OFF) as *mut u64) }
}

/// Adds a new object to the registry; with `on`, its header gets the current stamp first.
///
/// # Safety
/// `s` is a live object not in the registry.
unsafe fn register(s: *mut MsgqSrv, on: bool) {
    REGISTRY.with(|head, stamp| {
        // SAFETY: caller contract; the lock covers the links.
        unsafe {
            if on {
                stamp_word((*s).map).store(*stamp, Ordering::Release);
            }
            (*s).reg_prev = core::ptr::null_mut();
            (*s).reg_next = *head;
            if let Some(n) = (*head).as_mut() {
                n.reg_prev = s;
            }
            *head = s;
        }
    });
}

/// Takes a dying object out of the registry.
///
/// # Safety
/// `s` is a live object in the registry.
unsafe fn unregister(s: *mut MsgqSrv) {
    REGISTRY.with(|head, _| {
        // SAFETY: caller contract; the lock covers the links.
        unsafe {
            let (p, n) = ((*s).reg_prev, (*s).reg_next);
            match p.as_mut() {
                Some(p) => p.reg_next = n,
                None => *head = n,
            }
            if let Some(n) = n.as_mut() {
                n.reg_prev = p;
            }
        }
    });
}

/// A window changed: the next stamp goes into every registered header. Returns it.
pub(crate) fn wtree_bump() -> u64 {
    REGISTRY.with(|head, stamp| {
        *stamp += 1;
        let mut s = *head;
        // SAFETY: registered objects are live (unregistered before they are freed), under the lock.
        while let Some(o) = unsafe { s.as_ref() } {
            stamp_word(o.map).store(*stamp, Ordering::Release);
            s = o.reg_next;
        }
        *stamp
    })
}

/// Whether the hit-test cache's server switch is on: by default ([`crate::config::DEFAULT_ON`]);
/// off with `VMMATE_NT_OFF=hitcache` in the wineserver's environment. It lives in msgq's object,
/// so it needs msgq.
pub fn hit_on() -> bool {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let c = crate::config();
            let on = vmm_msgq_srv_on() != 0 && c.opted_in(b"hitcache", crate::family::Family::Wm);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on
        }
    }
}

/// The wineserver changed something a hit test reads (a window's tree position, z-order, rectangles,
/// style, region or DPI, or the monitors): called by the server's window code before the reply of
/// the request that made the change, so a process that reads the old stamp asked before it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_msgq_srv_wtree() {
    if hit_on() {
        wtree_bump();
    }
}

/// Whether the server switch is on: by default ([`crate::config::DEFAULT_ON`]); off with
/// `VMMATE_NT_OFF=msgq` (or `VMMATE_NT_WAIT=0`, `VMMATE_NT=0`) in the wineserver's environment.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_msgq_srv_on() -> i32 {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => 0,
        2 => 1,
        _ => {
            let c = crate::config();
            let on = c.opted_in(b"msgq", crate::family::Family::Wait);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on as i32
        }
    }
}

/// The server's state for a process, over its fresh mapping of [`SIZE`] bytes; NULL on failure.
///
/// # Safety
/// `map` is NULL or a readable and writable shared mapping of [`SIZE`] bytes that the object from
/// here owns until [`vmm_msgq_srv_free`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_new(map: *mut u8) -> *mut MsgqSrv {
    if map.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: anonymous private memory for the server's own state.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            SRV_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return core::ptr::null_mut();
    }
    let s = p as *mut MsgqSrv;
    // SAFETY: zeroed memory of at least size_of::<MsgqSrv>(), valid for every field but map; the
    // header is in the caller's mapping.
    unsafe {
        (*s).map = map;
        let h = map as *const AtomicU32;
        (*h.add(1)).store(AREAS as u32, Ordering::Relaxed);
        (*h.add(2)).store(DIR as u32, Ordering::Relaxed);
        (*h).store(MAGIC, Ordering::Release);
        register(s, hit_on());
    }
    s
}

/// Unmaps both. NULL is fine.
///
/// # Safety
/// `t` is NULL or live, and nothing uses it after this.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_free(t: *mut MsgqSrv) {
    // SAFETY: caller contract.
    let Some(map) = (unsafe { t.as_ref() }).map(|s| s.map) else {
        return;
    };
    // SAFETY: a live registered object, then its two mappings, unused from here on.
    unsafe {
        unregister(t);
        libc::munmap(map.cast(), SIZE);
        libc::munmap(t.cast(), SRV_BYTES);
    }
}

/// A new area for `tid`: 1 with its index and generation, 0 when there is none for it.
///
/// # Safety
/// `t` is NULL or live; `idx` and `r#gen` are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_alloc(
    t: *mut MsgqSrv,
    tid: u32,
    posted: u32,
    timers: u32,
    idx: *mut u32,
    r#gen: *mut u32,
) -> i32 {
    // SAFETY: caller contract.
    let Some(s) = (unsafe { t.as_mut() }) else {
        return 0;
    };
    match s.alloc(tid, posted, timers) {
        Some((i, g)) => {
            // SAFETY: caller contract.
            unsafe {
                *idx = i as u32;
                *r#gen = g as u32;
            }
            1
        }
        None => 0,
    }
}

/// See [`MsgqSrv::release`].
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_release(t: *mut MsgqSrv, idx: u32) {
    // SAFETY: caller contract.
    if let Some(s) = unsafe { t.as_mut() } {
        s.release(idx);
    }
}

/// The server's count of the queue's posted messages (every add to and removal from the list).
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_posted(t: *mut MsgqSrv, idx: u32, n: u32) {
    // SAFETY: caller contract.
    if let Some(a) = unsafe { t.as_ref() }.and_then(|s| s.live(idx)) {
        a.set_srv_posted(n);
    }
}

/// The server's count of the queue's timers.
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_timers(t: *mut MsgqSrv, idx: u32, n: u32) {
    // SAFETY: caller contract.
    if let Some(a) = unsafe { t.as_ref() }.and_then(|s| s.live(idx)) {
        a.set_srv_timers(n);
    }
}

/// 1 when the local queue would signal a wait with the queue's masks. A hint from the process
/// about its own windows, for `is_queue_hung`.
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_pending(
    t: *mut MsgqSrv,
    idx: u32,
    wake_mask: u32,
    changed_mask: u32,
) -> i32 {
    // SAFETY: caller contract.
    let Some(s) = (unsafe { t.as_ref() }) else {
        return 0;
    };
    s.live(idx)
        .is_some_and(|a| a.server_pending(s.gens[idx as usize], wake_mask, changed_mask)) as i32
}

/// 1 when messages arrived on the local stack since the owner's last drain: `get_message` must not
/// answer with a server message that may be younger (§5d, outside voice 4). A hint: a process that
/// lies here only delays or reorders its own messages.
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_undrained(t: *mut MsgqSrv, idx: u32) -> i32 {
    // SAFETY: caller contract.
    let Some(s) = (unsafe { t.as_ref() }) else {
        return 0;
    };
    s.live(idx)
        .is_some_and(|a| a.undrained(s.gens[idx as usize])) as i32
}

/// The server's posted list (and WM_QUIT) emptied (`vmm_msgq_srv_posted(..., 0)` already ran):
/// carries `changed`'s post bits to the owner while the local half holds posts, or sends
/// `CARRY_CLEAR` when both halves are empty ([`Area::srv_settle`]). Returns the owner's thread id
/// when carried bits must wake an armed waiter (`msync_wake_thread`), or 0.
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_settle(t: *mut MsgqSrv, idx: u32, changed: u32) -> u32 {
    // SAFETY: caller contract.
    let Some(s) = (unsafe { t.as_ref() }) else {
        return 0;
    };
    let Some(a) = s.live(idx) else {
        return 0;
    };
    let i = idx as usize;
    if a.srv_settle(s.gens[i], changed) {
        s.dir_tid[s.area_slot[i] as usize]
    } else {
        0
    }
}

/// Server, in `vmm_msgq_detach` after adding surviving messages: reconciles `changed` with any
/// bits carried while messages were in flight, clears post bits when the server's posted list (and
/// WM_QUIT) is empty, and clears `held` for this generation ([`Area::srv_detach_changed`]).
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_detach_changed(
    t: *mut MsgqSrv,
    idx: u32,
    changed: u32,
    added: u32,
    list_empty: i32,
) -> u32 {
    let empty = list_empty != 0;
    // SAFETY: caller contract.
    let Some(s) = (unsafe { t.as_ref() }) else {
        return if empty {
            changed & !super::area::QS_POST
        } else {
            changed
        };
    };
    let Some(a) = s.live(idx) else {
        return if empty {
            changed & !super::area::QS_POST
        } else {
            changed
        };
    };
    a.srv_detach_changed(s.gens[idx as usize], changed, added, empty)
}

/// The owner's last peek, in the server's monotonic ticks; a hint as above (rule 9).
///
/// # Safety
/// `t` is NULL or live.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_msgq_srv_access(t: *mut MsgqSrv, idx: u32) -> u64 {
    // SAFETY: caller contract.
    unsafe { t.as_ref() }
        .and_then(|s| s.live(idx))
        .map_or(0, |a| a.access_time())
}
