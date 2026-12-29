// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The client's view of the handle mirror (docs/designs/k2-handles.md §2.1): the process maps
//! its environment's `vmmate-handles` once, finds its own region by its Windows pid, and from
//! then on reads its handle entries lock-free. Clients map the file read-write only because
//! they write their own close queue (§2.3) and TOK1's hidden slots; they never write entries.
//! The words only the server writes (token words, the debug word) are not in the mirror: a
//! client gets them as a read-only object ([`super::words`]), and without it uses
//! none of the features that read them.

use super::layout::*;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU32, AtomicUsize, Ordering};

static BASE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static LEN: AtomicUsize = AtomicUsize::new(0);
/// This process's region (-1: none, the process runs without a mirror).
static REGION: AtomicI32 = AtomicI32::new(-1);
static PID: AtomicU32 = AtomicU32::new(0);
static FEATURES: AtomicU32 = AtomicU32::new(0);

#[inline]
pub fn view() -> Option<View> {
    let base = BASE.load(Ordering::Acquire);
    (!base.is_null()).then(|| View {
        base,
        len: LEN.load(Ordering::Relaxed),
    })
}

#[inline]
pub fn region() -> Option<usize> {
    let r = REGION.load(Ordering::Relaxed);
    (r >= 0).then_some(r as usize)
}

/// This process's Windows pid (0 before the mirror is opened).
pub fn pid() -> u32 {
    PID.load(Ordering::Relaxed)
}

pub fn features() -> u32 {
    FEATURES.load(Ordering::Relaxed)
}

/// Checks a mapping's header against this server, finds `pid`'s region (whose queue names it
/// as owner). Returns the region and the server's features.
pub fn validate(v: &View, server_start: u64, pid: u32) -> Option<(usize, u32)> {
    if v.a64(H_MAGIC)?.load(Ordering::Acquire) != MAGIC
        || v.a32(H_VERSION)?.load(Ordering::Relaxed) != VERSION
        || v.a64(H_TOTAL)?.load(Ordering::Relaxed) != TOTAL_SIZE as u64
        || v.len < TOTAL_SIZE
        || v.a64(H_SERVER_START)?.load(Ordering::Relaxed) != server_start
    {
        return None;
    }
    let features = v.a32(H_FEATURES)?.load(Ordering::Relaxed);
    let region = find_region(v, pid)?;
    Some((region, features))
}

fn find_region(v: &View, pid: u32) -> Option<usize> {
    if pid == PID_EMPTY || pid == PID_TOMB {
        return None;
    }
    let mut i = hash_u32(pid, DIR_BITS);
    for _ in 0..DIR_SLOTS {
        let d = View::dir_slot(i);
        let p = v.a32(d + D_PID)?.load(Ordering::Acquire);
        if p == pid {
            let r = v.a32(d + D_REGION)?.load(Ordering::Relaxed) as usize;
            let owner = v
                .a64(View::queue(r.min(REGIONS - 1)))?
                .load(Ordering::Acquire);
            return (r < REGIONS && owner == pid as u64).then_some(r);
        }
        if p == PID_EMPTY {
            return None;
        }
        i = (i + 1) & (DIR_SLOTS - 1);
    }
    None
}

/// Uses `v` as this process's mirror (tests, and `open` after mapping).
pub fn attach(v: View, region: usize, features: u32, pid: u32) {
    LEN.store(v.len, Ordering::Relaxed);
    REGION.store(region as i32, Ordering::Relaxed);
    FEATURES.store(features, Ordering::Relaxed);
    PID.store(pid, Ordering::Relaxed);
    vmmate_bstats::unix::set_win_pid(pid);
    BASE.store(v.base, Ordering::Release);
}

/// Forgets the mirror (tests).
pub fn detach() {
    BASE.store(core::ptr::null_mut(), Ordering::Release);
    REGION.store(-1, Ordering::Relaxed);
    FEATURES.store(0, Ordering::Relaxed);
    super::words::client_detach();
}

/// Maps `path` and attaches this process's region. Returns the features (0: not used).
///
/// # Safety
/// `path` is NUL-terminated.
pub unsafe fn open(path: *const libc::c_char, server_start: u64, pid: u32) -> u32 {
    // SAFETY: plain libc calls; the mapping is kept for the life of the process.
    unsafe {
        let fd = libc::open(path, libc::O_RDWR | libc::O_CLOEXEC);
        if fd < 0 {
            return 0;
        }
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 || (st.st_size as u64) < TOTAL_SIZE as u64 {
            libc::close(fd);
            return 0;
        }
        let p = libc::mmap(
            core::ptr::null_mut(),
            TOTAL_SIZE,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        libc::close(fd);
        if p == libc::MAP_FAILED {
            return 0;
        }
        adopt(p.cast(), server_start, pid)
    }
}

/// CON3 (docs/designs/con3-srv-shm.md): where this process's mirror comes from. With
/// `VMMATE_SRV_SHM=1` (`shm`) the server's object, asked for first. `expect`: the server, which
/// reads the same environment, makes the mirror as an object (its kill switch is not set); then no
/// descriptor means no mirror and the path is never opened (neither a failed request
/// nor the server's fallback file can send it to a planted file). Without the switch, or with the
/// server's kill switch, the path as before. A descriptor that cannot be mapped leaves the mirror off.
/// Every process makes the one request: it carries the server's words object, which
/// never comes from a path.
/// Returns (features, from the object).
///
/// # Safety
/// `path` is NULL or NUL-terminated.
pub unsafe fn source(
    shm: bool,
    expect: bool,
    path: *const libc::c_char,
    server_start: u64,
    pid: u32,
) -> (u32, bool) {
    crate::shmobj::fetch_once(shm);
    if shm {
        let fd = crate::shmobj::take(crate::shmobj::tag::HANDLES);
        if fd >= 0 {
            // SAFETY: a descriptor the server sent, now ours.
            return (unsafe { open_fd(fd, server_start, pid) }, true);
        }
        if expect {
            return (0, false);
        }
    }
    if path.is_null() {
        return (0, false);
    }
    // SAFETY: caller contract.
    (unsafe { open(path, server_start, pid) }, false)
}

/// CON3: maps the mirror object the server sent (`fd`, closed in every case) and attaches this
/// process's region. Returns the features (0: not used).
///
/// # Safety
/// `fd` is a descriptor this process owns.
pub unsafe fn open_fd(fd: i32, server_start: u64, pid: u32) -> u32 {
    // SAFETY: the caller's descriptor.
    match unsafe { crate::shmobj::map_fd(fd, TOTAL_SIZE, true) } {
        Some(p) => adopt(p, server_start, pid),
        None => 0,
    }
}

/// Validates a fresh read-write mapping of TOTAL_SIZE bytes at `p` and attaches it, or unmaps it.
/// The server's words come with it: the descriptor the server sent for tag
/// `SRV_WORDS`, mapped read-only; without it the features that read the words are masked.
fn adopt(p: *mut u8, server_start: u64, pid: u32) -> u32 {
    let v = View {
        base: p,
        len: TOTAL_SIZE,
    };
    match validate(&v, server_start, pid) {
        Some((region, features)) if features != 0 => {
            // SAFETY: the descriptor the server sent (-1: none), now ours.
            let have = unsafe {
                super::words::client_open(
                    crate::shmobj::take(crate::shmobj::tag::SRV_WORDS),
                    server_start,
                )
            };
            if !have && features & super::words::FEATURES != 0 {
                // never silent with logging on; the tok1 census shows it as `words 0`
                crate::log::line(format_args!(
                    "handle mirror: no server words object, token and debug-port answers come from the server"
                ));
            }
            let features = super::words::mask(features, have);
            super::life::post_reset_in(&v, region); // K8c: a previous process's in-flight slots
            attach(v, region, features, pid);
            features
        }
        _ => {
            // SAFETY: the caller's mapping of TOTAL_SIZE bytes, not attached.
            unsafe { libc::munmap(p.cast(), TOTAL_SIZE) };
            0
        }
    }
}

/// This process's entry for handle index `index`.
#[inline]
pub fn entry(index: usize) -> Option<EntryVal> {
    let v = view()?;
    v.read_entry(region()?, index)
}

/// Whether this process still owns its region (a process the server already gave up on may
/// still run for a moment; it must not touch a region handed to another process).
#[inline]
pub fn owns_region() -> bool {
    let (Some(v), Some(r)) = (view(), region()) else {
        return false;
    };
    v.a64(View::queue(r))
        .is_some_and(|o| o.load(Ordering::Acquire) == PID.load(Ordering::Relaxed) as u64)
}

/// K4.3-wide: whether closes this process queued are still waiting for the server.
pub fn closes_pending() -> bool {
    let (Some(v), Some(r)) = (view(), region()) else {
        return false;
    };
    let q = View::queue(r);
    (1..=QUEUE_SLOTS).any(|s| {
        v.a64(q + s * 8)
            .is_some_and(|w| w.load(Ordering::Acquire) != 0)
    })
}

/// Queues the close of `(index, hgen)` in this process's queue and marks the region dirty.
/// Returns Some(ring): the pending flag went from 0 to 1 (ring the doorbell); None: the queue
/// is full (the caller closes through the server, whose request drains it first).
pub fn enqueue(index: usize, hgen: u32) -> Option<bool> {
    let v = view()?;
    let r = region()?;
    if !owns_region() || index >= REGION_ENTRIES {
        return None;
    }
    let q = View::queue(r);
    let val = ((index as u64 + 1) << 32) | hgen as u64;
    // start at a slot derived from the index: concurrent closers rarely collide
    let start = index % QUEUE_SLOTS;
    let mut queued = false;
    for k in 0..QUEUE_SLOTS {
        let s = 1 + (start + k) % QUEUE_SLOTS;
        let slot = v.a64(q + s * 8)?;
        if slot.load(Ordering::Relaxed) == 0
            && slot
                .compare_exchange(0, val, Ordering::Release, Ordering::Relaxed)
                .is_ok()
        {
            queued = true;
            break;
        }
    }
    if !queued {
        return None;
    }
    // the region's dirty bit, then the pending flag (the server clears the flag, then reads
    // the bits): a request that starts after this returns sees the close
    v.a64(H_DIRTY + (r / 64) * 8)?
        .fetch_or(1 << (r % 64), Ordering::SeqCst);
    Some(v.a32(H_PENDING)?.swap(1, Ordering::SeqCst) == 0)
}
