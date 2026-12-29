// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! What K3 needs from Wine's C side while Wine still owns the server objects, the thread
//! identity and the APC path (docs/designs/k3-sync.md §6). Engine patch 0064 fills this table
//! once in `start_main_thread` (`vmm_sync_init`), so the crate has no link-time dependency on
//! ntdll.so's symbols (its host tests register their own).
//!
//! The msync entries are thin wrappers over Wine's existing msync functions: K3 never speaks
//! msync's protocol itself, it asks Wine's code to.

use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

pub type Handle = u64;

#[repr(C)]
pub struct Host {
    /// `sizeof(struct vmm_sync_host)`: a short table (older patch) leaves the rest unset.
    pub size: u32,
    /// Wine runs with msync (`WINEMSYNC=1`): every server sync object has a shared record and
    /// each thread a wake word; without it K3 creates no local objects.
    pub msync: u32,
    /// The calling thread's Windows thread id.
    pub tid: unsafe extern "C" fn() -> u32,
    /// Sends the thread's kept window requests (patches 0050/0052) before another thread can
    /// see a signal or before this thread blocks.
    pub flush: unsafe extern "C" fn(),
    /// Creates the server object a local one is promoted to (`kind` as `obj::K_*`), with its
    /// state: event `a` = signaled; semaphore `a`/`b` = count/max; mutex `a` = recursion count
    /// owned by the calling thread (0 = free); timer `a` = signaled, `due` (100 ns, relative
    /// when < 0, 0 = not armed) and `period` (ms). Returns the NTSTATUS, the handle in `out`.
    pub create: unsafe extern "C" fn(
        kind: u32,
        access: u32,
        a: i32,
        b: i32,
        due: i64,
        period: u32,
        out: *mut Handle,
    ) -> u32,
    /// `NtClose` of a server handle.
    pub close: unsafe extern "C" fn(h: Handle) -> u32,
    /// The calling thread's msync wake word (`shm_tid_map[tid]`, shared memory): msync's server
    /// pump stores 0 and wakes it when an object the thread registered is signaled. NULL or a
    /// 4-byte-aligned `u32` in msync's shared mapping, which stays mapped for the life of the
    /// process and is only accessed atomically (use [`Host::tid_atomic`]).
    pub tid_word: unsafe extern "C" fn() -> *mut u32,
    /// The calling thread's msync APC alert record (its first word is non-zero while a user
    /// APC is queued); its msync index in `idx`. NULL without one; otherwise as `tid_word`
    /// (aligned, mapped for the process; use [`Host::alert_atomic`]).
    pub alert_word: unsafe extern "C" fn(idx: *mut i32) -> *mut u32,
    /// Registers (`on` = 1) or removes the thread's wait on msync records with Wine's pump
    /// (one Mach message each way); `alert` = the alert record's index or 0.
    pub register: unsafe extern "C" fn(idx: *const i32, n: u32, alert: i32, on: u32),
    /// Looks up a server handle's msync record (Wine's in-process sync cache: a reference is
    /// taken, released by `sync_unref`): NTSTATUS, index and type (`MSYNC_*`) in `idx`/`ty`.
    pub sync_ref: unsafe extern "C" fn(
        h: Handle,
        access: u32,
        idx: *mut i32,
        ty: *mut u32,
        r: *mut *mut libc::c_void,
    ) -> u32,
    pub sync_unref: unsafe extern "C" fn(r: *mut libc::c_void),
    /// Tries to acquire one msync record without blocking (Wine's own acquire rules): 0 =
    /// acquired, `STATUS_ABANDONED_WAIT_0` = acquired abandoned, `STATUS_TIMEOUT` = not
    /// signaled.
    pub try_acquire: unsafe extern "C" fn(idx: i32) -> u32,
    /// Runs the thread's pending user APCs (Wine's alertable server wait with a zero timeout):
    /// `STATUS_USER_APC`.
    pub run_apcs: unsafe extern "C" fn() -> u32,
    /// The process's timer resolution in 100 ns (vmmate-ntmem `timeres.rs`, patch 0047).
    pub timeres: unsafe extern "C" fn() -> u32,
    /// Wine's `NtWaitForSingleObject` (for a server handle).
    pub wait_single: unsafe extern "C" fn(h: Handle, alertable: u32, timeout: *const i64) -> u32,
    /// Patch 0075: copies the value of the process's Windows environment variable
    /// `VMMATE_NT_ALIAS` (ASCII, NUL-terminated) into `buf`; its length, 0 when absent.
    pub alias_env: unsafe extern "C" fn(buf: *mut u8, cap: u32) -> u32,
}

impl Host {
    /// The table has `alias_env` (patch 0075).
    pub fn has_alias(&self) -> bool {
        self.size as usize >= core::mem::size_of::<Host>()
    }

    /// The calling thread's msync wake word, None without one.
    pub fn tid_atomic(&self) -> Option<&'static AtomicU32> {
        // SAFETY: host call without arguments; what it returns is a msync word or null (Host
        // contract), as msync_word requires.
        unsafe { msync_word((self.tid_word)()) }
    }

    /// The calling thread's msync APC alert word (its msync index in `idx`), None without one.
    pub fn alert_atomic(&self, idx: &mut i32) -> Option<&'static AtomicU32> {
        // SAFETY: host call with a live out index; it returns a msync word or null (Host
        // contract), as msync_word requires.
        unsafe { msync_word((self.alert_word)(idx)) }
    }
}

/// A msync word as an atomic: None when `p` is null, or not 4-byte aligned (a host breaking
/// its contract then sends the caller down Wine's path instead of making a misaligned
/// `&AtomicU32`, which would be undefined behaviour).
///
/// # Safety
/// `p` is null or what the host's `tid_word` / `alert_word` returned: a `u32` in msync's
/// shared mapping, never unmapped while the process runs and only accessed atomically.
pub unsafe fn msync_word(p: *mut u32) -> Option<&'static AtomicU32> {
    if p.is_null() || !p.is_aligned() {
        return None;
    }
    // SAFETY: non-null and aligned (checked); valid for the process and only accessed
    // atomically (caller contract).
    Some(unsafe { AtomicU32::from_ptr(p) })
}

/// The msync word at `addr`, an address kept as an integer (a thread block's `tidword`, an
/// APC queue's `alert`/`word`).
///
/// # Safety
/// `addr` is the address of a word [`Host::tid_atomic`] or [`Host::alert_atomic`] returned
/// (`AtomicU32::as_ptr`), so non-null, aligned and mapped for the process.
pub unsafe fn word_at(addr: usize) -> &'static AtomicU32 {
    debug_assert!(addr != 0 && addr.is_multiple_of(4), "msync word {addr:#x}");
    // SAFETY: caller contract: a word msync_word accepted.
    unsafe { AtomicU32::from_ptr(addr as *mut u32) }
}

/// What K3's same-process APCs need from Wine (patch 0072, `apc.rs`), registered by
/// `vmm_sync_apc_init` (a table of its own: the main one grows in other patches).
#[repr(C)]
pub struct ApcHost {
    pub size: u32,
    /// The Windows thread id of thread handle `h` (`NtQueryInformationThread`,
    /// `ThreadBasicInformation`), 0 when it cannot tell (not a thread, no access).
    pub query_tid: unsafe extern "C" fn(h: Handle) -> u32,
    /// Queues a user APC for the calling thread through the wineserver (`queue_apc`).
    pub queue_srv: unsafe extern "C" fn(func: u64, a1: u64, a2: u64, a3: u64) -> u32,
}

static APC_HOST: AtomicPtr<ApcHost> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the APC table (it must live for the process).
///
/// # Safety
/// `h` points to a fully initialised `ApcHost` that is never freed.
pub unsafe fn set_apc(h: *const ApcHost) {
    // SAFETY: caller contract (size checked before use).
    if !h.is_null() && unsafe { (*h).size } as usize >= core::mem::size_of::<ApcHost>() {
        APC_HOST.store(h as *mut ApcHost, Ordering::Release);
    }
}

/// The APC table, once registered.
pub fn get_apc() -> Option<&'static ApcHost> {
    let p = APC_HOST.load(Ordering::Acquire);
    // SAFETY: registered tables live for the process.
    (!p.is_null()).then(|| unsafe { &*p })
}

/// What K3's completion ports and keyed events need from Wine (patch 0080, `iocp.rs`,
/// `keyed.rs`), registered by `vmm_sync_port_init` (a table of its own, as `ApcHost`).
#[repr(C)]
pub struct PortHost {
    pub size: u32,
    /// Creates the server object a local one is promoted to: `kind` 7 = completion port
    /// (`create_completion`), 8 = keyed event (`create_keyed_event`). NTSTATUS, handle in `out`.
    pub create: unsafe extern "C" fn(kind: u32, access: u32, out: *mut Handle) -> u32,
    /// `add_completion` on a server port (a promoted port's queued packets, in order).
    pub post: unsafe extern "C" fn(h: Handle, key: u64, value: u64, status: u32, info: u64) -> u32,
    /// The process's default keyed event (`NtWaitForKeyedEvent(0, ...)`: Wine's `keyed_event`).
    pub default_keyed: unsafe extern "C" fn() -> Handle,
    /// A local port's feed (k3-sync.md 5.1, `iocp.rs`): takes up to `max` packets of server port
    /// `h` in one request (`vmm_remove_completions`), their number in `count`. NTSTATUS. Only
    /// read when `size` covers it ([`PortHost::fetch`]): a table without it has no feeds.
    pub fetch: unsafe extern "C" fn(h: Handle, out: *mut FeedPkt, max: u32, count: *mut u32) -> u32,
    /// Puts `n` packets back in front of server port `h`'s queue, in order, all or none (the same
    /// request with the packets as its data). NTSTATUS. Feeds only, as `fetch`.
    pub put_front: unsafe extern "C" fn(h: Handle, pkts: *const FeedPkt, n: u32) -> u32,
    /// A second handle of server port `h` with `access` (`NtDuplicateObject`), in `out`: a port
    /// promoted through its feed. NTSTATUS. Feeds only, as `fetch`.
    pub dup: unsafe extern "C" fn(h: Handle, access: u32, out: *mut Handle) -> u32,
    /// K9e (k9-server-trips.md §8c): a packet ring for feed `h` (`vmm_port_ring`): the server
    /// makes and sizes the shm object, ntdll maps it ([`cring::SIZE`](super::cring::SIZE) bytes,
    /// for the process's life) and returns its address in `out`. NTSTATUS (the server refuses
    /// without `VMMATE_NT_ON=cring`). Only read when `size` covers it ([`PortHost::ring_ops`]).
    pub ring: unsafe extern "C" fn(h: Handle, out: *mut u64) -> u32,
    /// K9e: feed `h`'s ring goes off for good; the server moves its packets to the front of the
    /// feed's list (`vmm_remove_completions` with the detach flag). NTSTATUS.
    pub ring_detach: unsafe extern "C" fn(h: Handle) -> u32,
    /// k9g stage A (k9-server-trips.md §9c): completes a ring data packet's read, in two steps,
    /// both only after the record's commit (k9k, the IOSB; k9l, k9k review
    /// MED-A: the data too). Data step (`a` not null, `iosb` 0): copies up to the read's buffer
    /// size of the `alen` + `blen` bytes at `a`, then `b` into the buffer of `user` (the read's
    /// `async_irp`) under the virtual mutex with its write check; returns `status`, or the
    /// copy's failure (then the IOSB and the packet carry it, E3). IOSB step (`a` null): stores
    /// the IOSB at `iosb` (information, then the status with release) under the virtual mutex
    /// with its write check (k9l, an IOSB that is not writable is skipped, so
    /// no fault unwinds a thread out of its commit); returns `status`. Both idempotent.
    /// Only read when `size` covers it ([`PortHost::data_ops`]).
    pub data_copy: unsafe extern "C" fn(
        user: u64,
        iosb: u64,
        a: *const u8,
        alen: u32,
        b: *const u8,
        blen: u32,
        status: u32,
        info: u64,
    ) -> u32,
    /// k9g stage A: frees `user` (the read's `async_irp`, `release_fileio`) once its packet is
    /// consumed from the ring.
    pub data_release: unsafe extern "C" fn(user: u64),
}

/// The data entries of [`PortHost`] (k9g stage A).
#[derive(Clone, Copy)]
pub struct DataOps {
    pub copy: unsafe extern "C" fn(u64, u64, *const u8, u32, *const u8, u32, u32, u64) -> u32,
    pub release: unsafe extern "C" fn(u64),
}

/// The ring entries of [`PortHost`].
#[derive(Clone, Copy)]
pub struct RingOps {
    pub ring: unsafe extern "C" fn(Handle, *mut u64) -> u32,
    pub detach: unsafe extern "C" fn(Handle) -> u32,
}

/// The entries of [`PortHost`] that feeds need, all present or none.
#[derive(Clone, Copy)]
pub struct FeedOps {
    pub fetch: unsafe extern "C" fn(Handle, *mut FeedPkt, u32, *mut u32) -> u32,
    pub put_front: unsafe extern "C" fn(Handle, *const FeedPkt, u32) -> u32,
    pub dup: unsafe extern "C" fn(Handle, u32, *mut Handle) -> u32,
}

/// One packet as `vmm_remove_completions` returns it (32 bytes).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FeedPkt {
    pub key: u64,
    pub value: u64,
    pub info: u64,
    pub status: u32,
    pub pad: u32,
}

impl PortHost {
    /// The feed entries, when the registered table has them.
    pub fn feed_ops(&self) -> Option<FeedOps> {
        // read only when the table has the fields (a shorter table ends before them)
        if self.size as usize >= core::mem::offset_of!(PortHost, ring) {
            Some(FeedOps {
                fetch: self.fetch,
                put_front: self.put_front,
                dup: self.dup,
            })
        } else {
            None
        }
    }

    /// The ring entries (K9e), when the registered table has them.
    pub fn ring_ops(&self) -> Option<RingOps> {
        if self.size as usize >= core::mem::offset_of!(PortHost, data_copy) {
            Some(RingOps {
                ring: self.ring,
                detach: self.ring_detach,
            })
        } else {
            None
        }
    }
}

impl PortHost {
    /// k9g stage A: the data entries, when the registered table has them (without them a data
    /// packet cannot be completed here: the process then never asks for data packets, and a
    /// server that sends one anyway is handled as a ring that cannot be read).
    pub fn data_ops(&self) -> Option<DataOps> {
        if self.size as usize >= core::mem::size_of::<PortHost>() {
            Some(DataOps {
                copy: self.data_copy,
                release: self.data_release,
            })
        } else {
            None
        }
    }
}

static PORT_HOST: AtomicPtr<PortHost> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the port table (it must live for the process). A table that ends before `fetch`
/// (patch 0080's) is accepted: only feeds need that entry.
///
/// # Safety
/// `h` points to a fully initialised `PortHost` (at least `size` bytes) that is never freed.
pub unsafe fn set_port(h: *const PortHost) {
    // SAFETY: caller contract (size checked before use).
    if !h.is_null() && unsafe { (*h).size } as usize >= core::mem::offset_of!(PortHost, fetch) {
        PORT_HOST.store(h as *mut PortHost, Ordering::Release);
    }
}

/// The port table, once registered.
pub fn get_port() -> Option<&'static PortHost> {
    let p = PORT_HOST.load(Ordering::Acquire);
    // SAFETY: registered tables live for the process.
    (!p.is_null()).then(|| unsafe { &*p })
}

static HOST: AtomicPtr<Host> = AtomicPtr::new(core::ptr::null_mut());

/// Registers the table (it must live for the process).
///
/// # Safety
/// `h` points to a fully initialised `Host` of `h.size` bytes that is never freed.
pub unsafe fn set(h: *const Host) {
    // SAFETY: caller contract.
    if h.is_null() || unsafe { (*h).size } < core::mem::size_of::<Host>() as u32 {
        return;
    }
    HOST.store(h as *mut Host, Ordering::Release);
}

#[inline]
pub fn get() -> Option<&'static Host> {
    let p = HOST.load(Ordering::Acquire);
    // SAFETY: registered by `set`, valid forever.
    (!p.is_null()).then(|| unsafe { &*p })
}

#[cfg(test)]
pub mod test_host {
    //! A host for the unit tests: tids from a counter, server objects as fake handles, and the
    //! msync words as per-thread words the tests drive themselves.
    use super::*;
    use crate::sync::status::*;
    use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::cell::Cell;

    static NEXT_TID: AtomicU32 = AtomicU32::new(0x100);
    static NEXT_H: AtomicU32 = AtomicU32::new(0x40);
    pub static CREATED: AtomicU32 = AtomicU32::new(0);
    pub static CLOSED: AtomicU32 = AtomicU32::new(0);
    pub static REGISTERED: AtomicU32 = AtomicU32::new(0);
    pub static APCS: AtomicU32 = AtomicU32::new(0);
    // Every test thread's words live in leaked boxes (other threads reach them through
    // `alert_of_current`).
    thread_local! {
        static TID: Cell<u32> = const { Cell::new(0) };
        static TIDWORD: &'static AtomicU32 = Box::leak(Box::new(AtomicU32::new(0)));
        static ALERT: &'static AtomicU32 = Box::leak(Box::new(AtomicU32::new(0)));
    }

    unsafe extern "C" fn tid() -> u32 {
        TID.with(|t| {
            if t.get() == 0 {
                t.set(NEXT_TID.fetch_add(4, Ordering::Relaxed));
            }
            t.get()
        })
    }
    unsafe extern "C" fn flush() {}
    /// The last mutex made (kind 4): `(a as u32) << 32 | b as u32` (count, owner).
    pub static LAST_MUTEX: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn create(
        k: u32,
        _acc: u32,
        a: i32,
        b: i32,
        _due: i64,
        _p: u32,
        out: *mut Handle,
    ) -> u32 {
        if k == 4 {
            LAST_MUTEX.store((a as u32 as u64) << 32 | b as u32 as u64, Ordering::SeqCst);
        }
        CREATED.fetch_add(1, Ordering::Relaxed);
        // SAFETY: test host: the code under test passes a live out handle (the Host contract).
        unsafe { *out = NEXT_H.fetch_add(4, Ordering::Relaxed) as Handle };
        STATUS_SUCCESS
    }
    unsafe extern "C" fn close(_h: Handle) -> u32 {
        CLOSED.fetch_add(1, Ordering::Relaxed);
        STATUS_SUCCESS
    }
    unsafe extern "C" fn tid_word() -> *mut u32 {
        let w = TIDWORD.with(|w| w.as_ptr());
        // SAFETY: the test host's tid() only touches a thread-local.
        let t = unsafe { tid() };
        let mut tw = TIDWORDS.lock().unwrap();
        if !tw.iter().any(|x| x.0 == t) {
            tw.push((t, w as usize));
        }
        w
    }
    /// Every thread's (tid, tid word) once it asked for its word (the ring's "msync_wake_thread").
    static TIDWORDS: std::sync::Mutex<Vec<(u32, usize)>> = std::sync::Mutex::new(Vec::new());
    fn wake_tid(t: u32) {
        let w = TIDWORDS
            .lock()
            .unwrap()
            .iter()
            .find(|x| x.0 == t)
            .map(|x| x.1);
        if let Some(w) = w {
            // SAFETY: a leaked per-thread word (TIDWORD).
            let w = unsafe { &*(w as *const AtomicU32) };
            w.store(0, Ordering::Release);
            crate::sync::os::wake_all(w, true);
        }
    }

    // K9e: feeds with a ring (tests turn this on): the "server's" ring state per feed.
    thread_local! {
        /// Set by a test thread: the feeds it makes get rings.
        pub static RING_ON: Cell<bool> = const { Cell::new(false) };
        /// The ring is made on the "server" but the process fails to map it.
        pub static RING_MAP_FAILS: Cell<bool> = const { Cell::new(false) };
        /// k9f: turning a ring off fails (the server is out of memory).
        pub static DETACH_FAILS: Cell<bool> = const { Cell::new(false) };
    }
    /// k9f: ports made as feeds of this process (kind 0x107): the only ones that get rings.
    pub static MARKED: std::sync::Mutex<Vec<Handle>> = std::sync::Mutex::new(Vec::new());
    /// k9f: fetches fail (the request errs) while set; the feed keeps its packets.
    pub static FETCH_FAILS: AtomicBool = AtomicBool::new(false);
    /// k9g: fetches fail for good (STATUS_INVALID_HANDLE, a bad feed handle).
    pub static FETCH_FAILS_HARD: AtomicBool = AtomicBool::new(false);
    pub struct SrvBox(pub crate::sync::cring::Srv);
    // SAFETY: the mapping is leaked (lives for the test process); used under RINGS' lock.
    unsafe impl Send for SrvBox {}
    pub static RINGS: std::sync::Mutex<Vec<(Handle, SrvBox)>> = std::sync::Mutex::new(Vec::new());
    /// The calling test thread makes feeds with rings.
    pub fn ring_on() -> bool {
        RING_ON.with(|r| r.get())
    }
    /// Ring setups the test host answered.
    pub static RING_SETUPS: AtomicU32 = AtomicU32::new(0);
    fn ring_pkt(key: u64) -> crate::sync::cring::Pkt {
        crate::sync::cring::Pkt {
            key,
            value: key * 10,
            info: key * 100,
            status: 0x77,
            pad: 0,
        }
    }
    /// Moves feed `h`'s ring packets to the front of its list (the server's put-front, detach),
    /// FEEDS' lock held by the caller through `q`.
    fn ring_to_list(h: Handle, q: &mut std::collections::VecDeque<u64>, kill: bool) -> u32 {
        let mut r = RINGS.lock().unwrap();
        let Some(e) = r.iter_mut().find(|x| x.0 == h) else {
            return STATUS_SUCCESS;
        };
        if e.1.0.has_data() {
            // k9g stage A: data packets never go to the list (the server's STATUS_DEVICE_BUSY)
            return 0x8000_0011;
        }
        let mut buf = [crate::sync::cring::Pkt::default(); crate::sync::cring::CAP as usize];
        let n = e.1.0.take(&mut buf);
        for p in buf[..n].iter().rev() {
            q.push_front(p.key);
        }
        if kill {
            e.1.0.detach();
        }
        e.1.0.set_spill(q.len() as u32);
        STATUS_SUCCESS
    }
    unsafe extern "C" fn port_ring(h: Handle, out: *mut u64) -> u32 {
        if !RING_ON.with(|r| r.get()) || !MARKED.lock().unwrap().contains(&resolve(h)) {
            return 0xC000_00BB; // STATUS_NOT_SUPPORTED (the server's answer for an unmarked port too)
        }
        RING_SETUPS.fetch_add(1, Ordering::Relaxed);
        let l = std::alloc::Layout::from_size_align(crate::sync::cring::SIZE, 16384).unwrap();
        // SAFETY: non-zero layout; leaked (rings live for the process).
        let m = unsafe { std::alloc::alloc_zeroed(l) };
        let mut srv = crate::sync::cring::Srv::NONE;
        // SAFETY: a fresh zeroed mapping of SIZE bytes.
        unsafe { crate::sync::cring::vmm_cring_init(&mut srv, m) };
        RINGS.lock().unwrap().push((resolve(h), SrvBox(srv)));
        if RING_MAP_FAILS.with(|r| r.get()) {
            // the server made its ring, this side could not map it (k9e's first engine run)
            return 0xC000_0017;
        }
        // SAFETY: test host: a live out pointer (the PortHost contract).
        unsafe { *out = m as u64 };
        STATUS_SUCCESS
    }
    unsafe extern "C" fn port_ring_detach(h: Handle) -> u32 {
        if DETACH_FAILS.with(|r| r.get()) {
            return 0xC000_0017; // STATUS_NO_MEMORY
        }
        let h = resolve(h);
        let mut f = FEEDS.lock().unwrap();
        let Some(e) = f.iter_mut().find(|(x, _)| *x == h) else {
            return STATUS_INVALID_HANDLE;
        };
        ring_to_list(h, &mut e.1, true)
    }
    unsafe extern "C" fn alert_word(idx: *mut i32) -> *mut u32 {
        // SAFETY: test host: the code under test passes a live out index (the Host contract).
        unsafe { *idx = 7 };
        ALERT.with(|w| w.as_ptr())
    }
    /// The tid words of threads asleep with server records registered (the "pump").
    static PUMP: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    unsafe extern "C" fn register(_i: *const i32, n: u32, _alert: i32, on: u32) {
        if on != 0 {
            REGISTERED.fetch_add(1, Ordering::Relaxed);
        }
        if n != 0 {
            let w = TIDWORD.with(|w| *w as *const AtomicU32 as usize);
            let mut p = PUMP.lock().unwrap();
            if on != 0 {
                p.push(w);
            } else if let Some(i) = p.iter().position(|&x| x == w) {
                p.swap_remove(i);
            }
        }
    }

    /// Fake server ports that can feed a local port (every completion port the test host makes):
    /// handle -> queued keys. A feed's "msync record" is its handle as the index; it is signaled
    /// while keys are queued.
    pub static FEEDS: std::sync::Mutex<Vec<(Handle, std::collections::VecDeque<u64>)>> =
        std::sync::Mutex::new(Vec::new());
    /// Fetch requests the test host answered.
    pub static FETCHES: AtomicU32 = AtomicU32::new(0);
    /// The "server" completes I/O on a file bound to feed `h`: a packet with key `key`, then the
    /// pump wakes the threads registered with it.
    pub fn feed_post(h: Handle, key: u64) {
        let h = resolve(h);
        let waiter = {
            let mut f = FEEDS.lock().unwrap();
            let e = f.iter_mut().find(|(x, _)| *x == h).expect("a test feed");
            let mut r = RINGS.lock().unwrap();
            match r.iter_mut().find(|x| x.0 == h) {
                Some(rs) => {
                    // the server's add_completion: the ring while the list is empty
                    if !(e.1.is_empty() && rs.1.0.push(&ring_pkt(key))) {
                        e.1.push_back(key);
                    }
                    rs.1.0.set_spill(e.1.len() as u32);
                    rs.1.0.waiter()
                }
                None => {
                    e.1.push_back(key);
                    0
                }
            }
        };
        if waiter != 0 {
            wake_tid(waiter);
        }
        for &w in PUMP.lock().unwrap().iter() {
            // SAFETY: a leaked per-thread word (TIDWORD).
            let w = unsafe { &*(w as *const AtomicU32) };
            w.store(0, Ordering::Release);
            crate::sync::os::wake_all(w, true);
        }
    }
    /// Second handles of test ports (`port_dup`): (handle, the port's first handle, access).
    pub static ALIASES: std::sync::Mutex<Vec<(Handle, Handle, u32)>> =
        std::sync::Mutex::new(Vec::new());
    /// The port's first handle for any of its handles.
    pub fn resolve(h: Handle) -> Handle {
        ALIASES
            .lock()
            .unwrap()
            .iter()
            .find(|a| a.0 == h)
            .map_or(h, |a| a.1)
    }
    /// k9g: another process waits on feed `h` (the server's completion_get_sync for a foreign
    /// process): its ring is sealed, the ring's waiter woken; nothing is taken.
    pub fn ring_seal(h: Handle) {
        let h = resolve(h);
        let waiter = {
            let mut r = RINGS.lock().unwrap();
            let e = r.iter_mut().find(|x| x.0 == h).expect("a ring");
            if e.1.0.seal() { e.1.0.waiter() } else { 0 }
        };
        if waiter != 0 {
            wake_tid(waiter);
        }
    }
    /// k9g stage A: put-backs the "server" refused because a data packet was in the ring.
    pub static PUT_FRONT_BUSY: AtomicU32 = AtomicU32::new(0);
    /// k9g stage A: the host's `data_copy` data steps, as (user, iosb, bytes, status, info); k9k:
    /// `iosb` is 0 until the record's IOSB step fills it in (the last data step of that user).
    #[allow(clippy::type_complexity, reason = "a test record")]
    pub static DATA_COPIES: std::sync::Mutex<Vec<(u64, u64, Vec<u8>, u32, u64)>> =
        std::sync::Mutex::new(Vec::new());
    /// k9k: the IOSB steps, as (user, iosb, status), in order.
    pub static DATA_IOSBS: std::sync::Mutex<Vec<(u64, u64, u32)>> =
        std::sync::Mutex::new(Vec::new());
    /// k9g stage A: the `async_irp`s `data_release` freed, in order.
    pub static DATA_RELEASED: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
    /// k9g stage A: copies fail (the read's buffer is not writable).
    pub static DATA_COPY_FAILS: AtomicBool = AtomicBool::new(false);
    /// k9g stage A: a copy whose user is this one (not 0) sleeps this long first (µs).
    pub static DATA_COPY_SLOW: AtomicU64 = AtomicU64::new(0);
    pub static DATA_COPY_SLOW_US: AtomicU32 = AtomicU32::new(0);
    /// k9i: `data_copy` calls begun.
    pub static DATA_COPY_ENTERED: AtomicU32 = AtomicU32::new(0);
    /// k9l (k9k verify MED-1): `data_copy` calls (either step) made without the signals held
    /// back (`signals::inside` false).
    pub static DATA_COPY_OUTSIDE: AtomicU32 = AtomicU32::new(0);
    #[allow(clippy::too_many_arguments, reason = "the C table's entry")]
    unsafe extern "C" fn data_copy(
        user: u64,
        iosb: u64,
        a: *const u8,
        alen: u32,
        b: *const u8,
        blen: u32,
        status: u32,
        info: u64,
    ) -> u32 {
        if !crate::sync::signals::inside() {
            DATA_COPY_OUTSIDE.fetch_add(1, Ordering::SeqCst);
        }
        if a.is_null() {
            DATA_IOSBS.lock().unwrap().push((user, iosb, status));
            let mut c = DATA_COPIES.lock().unwrap();
            if let Some(e) = c.iter_mut().rev().find(|e| e.0 == user && e.1 == 0) {
                e.1 = iosb;
            }
            return status;
        }
        DATA_COPY_ENTERED.fetch_add(1, Ordering::SeqCst);
        if user != 0 && DATA_COPY_SLOW.load(Ordering::Relaxed) == user {
            std::thread::sleep(std::time::Duration::from_micros(
                DATA_COPY_SLOW_US.load(Ordering::Relaxed) as u64,
            ));
        }
        let mut v = Vec::new();
        // SAFETY: test host: the code under test passes live parts of the mapping.
        unsafe {
            v.extend_from_slice(core::slice::from_raw_parts(a, alen as usize));
            v.extend_from_slice(core::slice::from_raw_parts(b, blen as usize));
        }
        let st = if DATA_COPY_FAILS.load(Ordering::Relaxed) {
            0xC000_00E8 // STATUS_INVALID_USER_BUFFER
        } else {
            status
        };
        DATA_COPIES.lock().unwrap().push((user, iosb, v, st, info));
        st
    }
    unsafe extern "C" fn data_release(user: u64) {
        DATA_RELEASED.lock().unwrap().push(user);
    }
    /// k9g stage A: the "server" finishes a read on a file bound to feed `h`: a data packet
    /// (key `key`, the read's `user`, `bytes`) when the list is empty and the ring has room
    /// (true), else nothing (false: Wine's path; the test posts a plain packet instead).
    pub fn feed_post_data(h: Handle, key: u64, user: u64, bytes: &[u8]) -> bool {
        let h = resolve(h);
        let (ok, waiter) = {
            let f = FEEDS.lock().unwrap();
            let e = f.iter().find(|(x, _)| *x == h).expect("a test feed");
            let mut r = RINGS.lock().unwrap();
            let Some(rs) = r.iter_mut().find(|x| x.0 == h) else {
                return false;
            };
            let p = ring_pkt(key);
            let hd = crate::sync::cring::DataHdr {
                user,
                iosb: user + 8,
                len: 0,
                status: p.status,
                info: bytes.len() as u64,
            };
            let ok = e.1.is_empty()
                && rs.1.0.push_data(
                    &crate::sync::cring::Pkt {
                        info: bytes.len() as u64,
                        ..p
                    },
                    &hd,
                    bytes,
                );
            (ok, if ok { rs.1.0.waiter() } else { 0 })
        };
        if waiter != 0 {
            wake_tid(waiter);
        }
        ok
    }
    /// k9i: the "server" takes feed `h`'s ring back (`Srv::reclaim`, as completion.c's
    /// vmm_ring_reclaim): `None` while the process holds it; else the keys of the data packets
    /// it took back unconsumed (the server finishes those reads on Wine's path: here they are
    /// only recorded) and the plain ones go to the front of the feed's list.
    pub fn ring_reclaim(h: Handle) -> Option<Vec<u64>> {
        let h = resolve(h);
        let mut f = FEEDS.lock().unwrap();
        let e = f.iter_mut().find(|(x, _)| *x == h).expect("a test feed");
        let mut r = RINGS.lock().unwrap();
        let rs = r.iter_mut().find(|x| x.0 == h).expect("a ring");
        let mut buf = [crate::sync::cring::Pkt::default(); crate::sync::cring::CAP as usize];
        let n = rs.1.0.reclaim(&mut buf)?;
        let mut data = vec![];
        for p in buf[..n].iter().rev() {
            if p.pad & crate::sync::cring::PAD_DATA != 0 {
                data.push(p.key);
            } else {
                e.1.push_front(p.key);
            }
        }
        data.reverse();
        rs.1.0.set_spill(e.1.len() as u32);
        Some(data)
    }
    /// k9j: as [`feed_post_data`], returning the record's start (the server's `vmm_rstart`).
    pub fn feed_post_data_at(h: Handle, key: u64, user: u64, bytes: &[u8]) -> Option<u32> {
        let start = {
            let r = RINGS.lock().unwrap();
            r.iter().find(|x| x.0 == resolve(h)).map(|x| x.1.0.dtail)?
        };
        feed_post_data(h, key, user, bytes).then_some(start)
    }
    /// k9j: the "server" takes the read whose record starts at `start` back while the ring stays
    /// the process's (completion.c vmm_ring_take): `None` while the process holds the ring.
    pub fn ring_take(h: Handle, start: u32) -> Option<bool> {
        let h = resolve(h);
        let mut r = RINGS.lock().unwrap();
        let rs = r.iter_mut().find(|x| x.0 == h).expect("a ring");
        match rs.1.0.claim_begin() {
            crate::sync::cring::Claim::Held => None,
            crate::sync::cring::Claim::Perm => Some(false),
            crate::sync::cring::Claim::Temp => {
                let ok = rs.1.0.mark_taken(start);
                rs.1.0.claim_end();
                Some(ok)
            }
        }
    }
    /// k9j: a short server claim on feed `h`'s ring begins (true) / ends.
    pub fn ring_claim_begin(h: Handle) -> crate::sync::cring::Claim {
        let h = resolve(h);
        let mut r = RINGS.lock().unwrap();
        r.iter_mut()
            .find(|x| x.0 == h)
            .expect("a ring")
            .1
            .0
            .claim_begin()
    }
    pub fn ring_claim_end(h: Handle) {
        let h = resolve(h);
        let mut r = RINGS.lock().unwrap();
        r.iter_mut()
            .find(|x| x.0 == h)
            .expect("a ring")
            .1
            .0
            .claim_end();
    }
    /// k9j: the "server" forces feed `h`'s ring back ([`crate::sync::cring::Srv::reclaim_force`]):
    /// the data keys it took, whether a record was being committed; plain packets to the list.
    pub fn ring_reclaim_force(h: Handle) -> (Vec<u64>, bool) {
        let h = resolve(h);
        let mut f = FEEDS.lock().unwrap();
        let e = f.iter_mut().find(|(x, _)| *x == h).expect("a test feed");
        let mut r = RINGS.lock().unwrap();
        let rs = r.iter_mut().find(|x| x.0 == h).expect("a ring");
        let mut buf = [crate::sync::cring::Pkt::default(); crate::sync::cring::CAP as usize];
        let (n, c) = rs.1.0.reclaim_force(&mut buf).expect("mapped");
        let mut data = vec![];
        for p in buf[..n].iter().rev() {
            if p.pad & crate::sync::cring::PAD_DATA != 0 {
                data.push(p.key);
            } else {
                e.1.push_front(p.key);
            }
        }
        data.reverse();
        rs.1.0.set_spill(e.1.len() as u32);
        (data, c)
    }
    /// k9l: a process thread has committed a record of feed `h`'s ring
    /// ([`crate::sync::cring::Srv::committing`]).
    pub fn ring_committing(h: Handle) -> bool {
        let h = resolve(h);
        let r = RINGS.lock().unwrap();
        r.iter()
            .find(|x| x.0 == h)
            .expect("a ring")
            .1
            .0
            .committing()
    }
    /// k9i: feed `h`'s ring's `dhead` as the server reads it (`None`: invalid).
    pub fn ring_dhead(h: Handle) -> Option<(u32, u32)> {
        let h = resolve(h);
        let r = RINGS.lock().unwrap();
        let e = r.iter().find(|x| x.0 == h).expect("a ring");
        e.1.0.dhead().map(|d| (d, e.1.0.dtail))
    }
    /// k9g: feed `h`'s ring as the server sees it: (packets in it, sealed, dead).
    pub fn ring_srv(h: Handle) -> (u32, bool, bool) {
        let h = resolve(h);
        let mut r = RINGS.lock().unwrap();
        let e = r.iter_mut().find(|x| x.0 == h).expect("a ring");
        (e.1.0.len(), e.1.0.sealed != 0, e.1.0.dead != 0)
    }
    /// The keys queued on test port `h`, in order.
    /// k9f: the `waiter` hint in feed `h`'s ring (0 without a ring).
    pub fn ring_waiter(h: Handle) -> u32 {
        let h = resolve(h);
        RINGS
            .lock()
            .unwrap()
            .iter()
            .find(|x| x.0 == h)
            .map_or(0, |x| x.1.0.waiter())
    }
    pub fn feed_keys(h: Handle) -> Vec<u64> {
        let h = resolve(h);
        FEEDS
            .lock()
            .unwrap()
            .iter()
            .find(|(x, _)| *x == h)
            .map(|(_, q)| q.iter().copied().collect())
            .unwrap_or_default()
    }
    /// Takes the first key queued on test port `h` (a Wine removal after promotion).
    pub fn feed_take(h: Handle) -> Option<u64> {
        let h = resolve(h);
        FEEDS
            .lock()
            .unwrap()
            .iter_mut()
            .find(|(x, _)| *x == h)
            .and_then(|(_, q)| q.pop_front())
    }
    /// U4 tests: the server takes test port `h`'s newest list packet back (the list shrinks without
    /// the process seeing it, as a data read the server completes itself).
    pub fn feed_take_back(h: Handle) -> Option<u64> {
        let h = resolve(h);
        let mut f = FEEDS.lock().unwrap();
        let e = f.iter_mut().find(|(x, _)| *x == h)?;
        let k = e.1.pop_back();
        if let Some(rs) = RINGS.lock().unwrap().iter_mut().find(|x| x.0 == h) {
            rs.1.0.set_spill(e.1.len() as u32);
        }
        k
    }
    fn feed_len(h: Handle) -> Option<usize> {
        let h = resolve(h);
        FEEDS
            .lock()
            .unwrap()
            .iter()
            .find(|(x, _)| *x == h)
            .map(|(_, q)| q.len())
    }
    unsafe extern "C" fn sync_ref(
        h: Handle,
        _acc: u32,
        idx: *mut i32,
        _ty: *mut u32,
        r: *mut *mut libc::c_void,
    ) -> u32 {
        if feed_len(h).is_none() {
            return STATUS_INVALID_HANDLE;
        }
        // SAFETY: test host: the code under test passes live out parameters.
        unsafe {
            *idx = h as i32;
            *r = core::ptr::null_mut();
        }
        STATUS_SUCCESS
    }
    unsafe extern "C" fn sync_unref(_r: *mut libc::c_void) {}
    unsafe extern "C" fn try_acquire(i: i32) -> u32 {
        // a feed's sync is a manual-reset event: signaled while packets are queued, not consumed
        if feed_len(i as Handle).is_some_and(|n| n > 0) {
            STATUS_SUCCESS
        } else {
            STATUS_TIMEOUT
        }
    }
    unsafe extern "C" fn run_apcs() -> u32 {
        // as Wine's server_select with patch 0072's hook: the server's APCs first, then the ring
        if ALERT.with(|w| w.swap(0, Ordering::Relaxed)) != 0 {
            APCS.fetch_add(1, Ordering::Relaxed);
            return STATUS_USER_APC;
        }
        let mut a = crate::sync::apc::Apc::default();
        if crate::sync::apc::enter(0, false, &mut a) == crate::sync::apc::ENTER_TAKEN {
            APCS.fetch_add(1, Ordering::Relaxed);
            RAN.with(|r| r.borrow_mut().push(a.func));
        }
        STATUS_USER_APC
    }
    unsafe extern "C" fn query_tid(h: Handle) -> u32 {
        // test thread handles: TEST_THREAD | tid
        if h & !0xffff == TEST_THREAD {
            (h & 0xffff) as u32
        } else {
            0
        }
    }
    unsafe extern "C" fn queue_srv(func: u64, _a1: u64, _a2: u64, _a3: u64) -> u32 {
        SRV_QUEUED.with(|r| r.borrow_mut().push(func));
        STATUS_SUCCESS
    }

    /// A thread handle of the test host (`query_tid` answers it, the K2 mirror is skipped).
    pub const TEST_THREAD: u64 = 0x7fff_0000;
    thread_local! {
        /// The ring APCs this thread ran, in order.
        pub static RAN: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
        /// APCs this thread moved to the "server".
        pub static SRV_QUEUED: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The calling thread's Windows tid in the test host.
    pub fn current_tid() -> u32 {
        // SAFETY: the test host's tid() only touches a thread-local.
        unsafe { tid() }
    }
    unsafe extern "C" fn timeres() -> u32 {
        156_250
    }
    unsafe extern "C" fn wait_single(_h: Handle, _a: u32, _t: *const i64) -> u32 {
        STATUS_INVALID_HANDLE
    }

    /// This thread's alert word (a test "queues an APC" by storing 1 and waking the thread's
    /// tid word, as Wine's server and pump do).
    pub fn alert_of_current() -> (&'static AtomicU32, &'static AtomicU32) {
        (ALERT.with(|w| *w), TIDWORD.with(|w| *w))
    }

    static TABLE: Host = Host {
        size: core::mem::size_of::<Host>() as u32,
        msync: 1,
        tid,
        flush,
        create,
        close,
        tid_word,
        alert_word,
        register,
        sync_ref,
        sync_unref,
        try_acquire,
        run_apcs,
        timeres,
        wait_single,
        alias_env,
    };
    static APC_TABLE: ApcHost = ApcHost {
        size: core::mem::size_of::<ApcHost>() as u32,
        query_tid,
        queue_srv,
    };

    /// The test's `VMMATE_NT_ALIAS` (set by a test before K3's first lookup miss).
    pub static ALIAS: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
    unsafe extern "C" fn alias_env(buf: *mut u8, cap: u32) -> u32 {
        let a = ALIAS.lock().unwrap();
        let n = a.len().min(cap as usize - 1);
        // SAFETY: the code under test passes `buf` writable for `cap` (>= 1) bytes; n <= cap - 1
        // leaves room for the NUL.
        unsafe {
            core::ptr::copy_nonoverlapping(a.as_ptr(), buf, n);
            *buf.add(n) = 0;
        }
        n as u32
    }

    /// Packets posted to promoted ports, as (port, key).
    pub static POSTED: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());
    unsafe extern "C" fn port_create(kind: u32, _acc: u32, out: *mut Handle) -> u32 {
        CREATED.fetch_add(1, Ordering::Relaxed);
        let h = NEXT_H.fetch_add(4, Ordering::Relaxed) as Handle;
        if kind == 0x107 {
            MARKED.lock().unwrap().push(h);
        }
        if kind & 0xff == 7 {
            FEEDS
                .lock()
                .unwrap()
                .push((h, std::collections::VecDeque::new()));
        }
        // SAFETY: test host: the code under test passes a live out handle (the PortHost contract).
        unsafe { *out = h };
        STATUS_SUCCESS
    }
    unsafe extern "C" fn port_fetch(h: Handle, out: *mut FeedPkt, max: u32, n: *mut u32) -> u32 {
        FETCHES.fetch_add(1, Ordering::Relaxed);
        if FETCH_FAILS.load(Ordering::Relaxed) {
            return 0xC000_0017; // STATUS_NO_MEMORY
        }
        if FETCH_FAILS_HARD.load(Ordering::Relaxed) {
            return STATUS_INVALID_HANDLE;
        }
        let h = resolve(h);
        let d = FETCH_DELAY_US.load(Ordering::Relaxed);
        let mut f = FEEDS.lock().unwrap();
        let Some(e) = f.iter_mut().find(|(x, _)| *x == h) else {
            return STATUS_INVALID_HANDLE;
        };
        let mut k = 0;
        {
            // K9e: the ring's packets first (they are older than the list's)
            let mut r = RINGS.lock().unwrap();
            if let Some(rs) = r.iter_mut().find(|x| x.0 == h) {
                let mut buf = [crate::sync::cring::Pkt::default(); 64];
                let n = rs.1.0.take(&mut buf[..(max as usize).min(64)]);
                for p in &buf[..n] {
                    // SAFETY: test host: the code under test passes `max` writable packets.
                    unsafe {
                        *out.add(k) = FeedPkt {
                            key: p.key,
                            value: p.value,
                            info: p.info,
                            status: p.status,
                            pad: p.pad,
                        }
                    };
                    k += 1;
                }
            }
        }
        while k < max as usize {
            let Some(key) = e.1.pop_front() else { break };
            // SAFETY: test host: the code under test passes `max` writable packets.
            unsafe {
                *out.add(k) = FeedPkt {
                    key,
                    value: key * 10,
                    info: key * 100,
                    status: 0x77,
                    pad: 0,
                }
            };
            k += 1;
        }
        if let Some(rs) = RINGS.lock().unwrap().iter_mut().find(|x| x.0 == h) {
            rs.1.0.set_spill(e.1.len() as u32);
        }
        drop(f);
        if RAISE_IN_FETCH.swap(false, Ordering::AcqRel) {
            // Wine's SIGUSR1 (a system APC) reaches the fetching thread
            // SAFETY: a signal to the calling thread; the test installed its handler.
            unsafe { libc::pthread_kill(libc::pthread_self(), libc::SIGUSR1) };
        }
        let ph = PROMOTE_IN_FETCH.swap(0, Ordering::AcqRel);
        if ph != 0 {
            // a system APC promoting the port on the fetching thread, inside the request
            let _ = crate::sync::promote(ph);
        }
        if d != 0 {
            // a slow request: the packets are out of the server, not yet in the port
            std::thread::sleep(std::time::Duration::from_micros(d as u64));
        }
        // SAFETY: as above.
        unsafe { *n = k as u32 };
        STATUS_SUCCESS
    }
    /// Tests: each fetch takes this long after it took the packets (0 = at once).
    pub static FETCH_DELAY_US: AtomicU32 = AtomicU32::new(0);
    /// Tests: the next fetch raises SIGUSR1 on its thread once it took the packets.
    pub static RAISE_IN_FETCH: core::sync::atomic::AtomicBool =
        core::sync::atomic::AtomicBool::new(false);
    /// Tests: the next fetch promotes this local port (0 = none) once it took the packets.
    pub static PROMOTE_IN_FETCH: AtomicU64 = AtomicU64::new(0);
    /// A put-back whose first key is this one (not 0) fails, as when the server runs out of memory.
    pub static FAIL_FRONT_KEY: AtomicU64 = AtomicU64::new(0);
    /// The next this-many put-backs fail (out of memory).
    pub static FAIL_FRONT_TIMES: AtomicU32 = AtomicU32::new(0);
    unsafe extern "C" fn port_put_front(h: Handle, p: *const FeedPkt, n: u32) -> u32 {
        // SAFETY: test host: the code under test passes `n` readable packets.
        let pk = unsafe { core::slice::from_raw_parts(p, n as usize) };
        let fail = FAIL_FRONT_KEY.load(Ordering::Relaxed);
        if fail != 0 && pk.first().is_some_and(|q| q.key == fail) {
            return 0xC000_0017;
        }
        if FAIL_FRONT_TIMES
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
            .is_ok()
        {
            return 0xC000_0017;
        }
        let h = resolve(h);
        let mut f = FEEDS.lock().unwrap();
        let Some(e) = f.iter_mut().find(|(x, _)| *x == h) else {
            return STATUS_INVALID_HANDLE;
        };
        // K9e: in front of the ring's packets too
        let st = ring_to_list(h, &mut e.1, false);
        if st != STATUS_SUCCESS {
            PUT_FRONT_BUSY.fetch_add(1, Ordering::Relaxed);
            return st;
        }
        for q in pk.iter().rev() {
            e.1.push_front(q.key);
        }
        if let Some(rs) = RINGS.lock().unwrap().iter_mut().find(|x| x.0 == h) {
            rs.1.0.set_spill(e.1.len() as u32);
        }
        STATUS_SUCCESS
    }
    unsafe extern "C" fn port_dup(h: Handle, access: u32, out: *mut Handle) -> u32 {
        let d = NEXT_H.fetch_add(4, Ordering::Relaxed) as Handle;
        let first = resolve(h);
        ALIASES.lock().unwrap().push((d, first, access));
        // SAFETY: test host: a live out handle (the PortHost contract).
        unsafe { *out = d };
        STATUS_SUCCESS
    }
    /// A post of this key (not 0) to a promoted port fails, as when the server runs out of memory.
    pub static FAIL_KEY: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn port_post(h: Handle, key: u64, _v: u64, _st: u32, _i: u64) -> u32 {
        if key != 0 && FAIL_KEY.load(Ordering::Relaxed) == key {
            return 0xC000_0017; // STATUS_NO_MEMORY
        }
        POSTED.lock().unwrap().push((h, key));
        STATUS_SUCCESS
    }
    unsafe extern "C" fn default_keyed() -> Handle {
        0x1234
    }
    static PORT_TABLE: PortHost = PortHost {
        size: core::mem::size_of::<PortHost>() as u32,
        create: port_create,
        post: port_post,
        default_keyed,
        fetch: port_fetch,
        put_front: port_put_front,
        dup: port_dup,
        ring: port_ring,
        ring_detach: port_ring_detach,
        data_copy,
        data_release,
    };

    pub fn install() {
        // SAFETY: TABLE is a fully initialised static Host of its declared size, never freed.
        unsafe { set(&TABLE) };
        // SAFETY: APC_TABLE is a fully initialised static ApcHost, never freed.
        unsafe { set_apc(&APC_TABLE) };
        // SAFETY: PORT_TABLE is a fully initialised static PortHost, never freed.
        unsafe { set_port(&PORT_TABLE) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msync_words_must_be_aligned() {
        let mut w = [0u32; 2];
        let p = w.as_mut_ptr();
        // SAFETY: a live local array standing in for msync's mapping; accessed only through
        // the atomic below while `w` lives.
        let a = unsafe { msync_word(p) }.expect("aligned word");
        a.store(7, Ordering::Relaxed);
        assert_eq!(a.load(Ordering::Relaxed), 7);
        // SAFETY: null is allowed.
        assert!(unsafe { msync_word(core::ptr::null_mut()) }.is_none());
        // A host breaking the alignment promise: refused, not turned into an &AtomicU32.
        let odd = p.cast::<u8>().wrapping_add(1).cast::<u32>();
        // SAFETY: never dereferenced (msync_word refuses it first).
        assert!(unsafe { msync_word(odd) }.is_none());
    }
}
