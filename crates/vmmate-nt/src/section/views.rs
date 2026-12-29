// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.3b: a process's view registrations queued for the wineserver (docs/designs/k5-sections.md §5).
//!
//! The server keeps every process's mapped views (`map_image_view`, `map_view`, `unmap_view`) to
//! answer other requests about them: another process's `get_image_view_info`, a mapped file's
//! name, `NtAreMappedFilesTheSame`, a debugger attaching (it is sent a load event per image view).
//! None of these is observable without a request, so a registration can wait in shared memory and
//! be applied before the server handles the next request from any process, as K2's queued closes
//! (docs/designs/k2-handles.md §2.3). The registering process then needs no round trip.
//!
//! It stays a round trip whenever the answer carries something the process cannot know: before
//! the server's process init is done (the main image's view sets the entry point and machine),
//! while the process is being debugged (load and unload events stop the thread), or for an image
//! whose status the process cannot predict (an unknown map address, a machine not yet seen
//! accepted). Verify mode never queues: it predicts, sends, and compares the status.
//!
//! `<server dir>/vmmate-views` (sparse, 0600, made by the wineserver):
//!
//! ```text
//! header   4 KiB    magic, version, size, server start, writer pid, pending flag, dirty bitmap
//! rings    512 x 16 KiB, one per K2 region: a 320-byte head (head u32, tail u32, K5.4b's
//!                   32 handle-pool cells u64, the pool opt-in u32), then 251 records of 64
//!                   bytes, written by the region's process, read by the server
//! images   at 9 MiB  K5.4c's image table and map-address allocator ([`super::images`])
//! kobj     after it  K5.4f's catalogue ([`super::kobj`])
//! files    after it  K4.3-wide's open summaries, pending opens and name slots
//!                   (`crate::file::share`)
//! ```
//!
//! Record: op u32 (1 image view, 2 view, 3 unmap, 4 image section created in the process, 5 a
//! published section opened in the process, 6 a file opened in the process, 7 a file renamed in
//! the process), mapping
//! handle u32, base u64, size u64, start (offset in the section) u64, access u32, then op 4's
//! extra words. The server checks every field as the request's handler would and trusts nothing
//! else in the mapping (a region's ring is reset when its process's table goes).
//!
//! **Handle pool (K5.4b).** A process that wants to create sections itself sets its ring's opt-in
//! word. The server then keeps the pool cells filled with handle indices it reserved in that
//! process's table (`(index + 1) << 32 | generation`, the mirror shows them reserved); the process
//! takes one with a compare-and-swap and names it in an op 4 record, which the server applies by
//! creating the section and placing it at exactly that index and generation.

use crate::obj::layout::REGIONS;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMVIEW1");
pub const VERSION: u32 = 7;
pub const HEADER: usize = 4096;
pub const RING: usize = 16384;
pub const REC: usize = 64;
/// The ring's head: head u32, tail u32, the handle pool, the pool opt-in (five record lines).
pub const HEAD: usize = 5 * REC;
pub const SLOTS: u32 = ((RING - HEAD) / REC) as u32;
/// K5.4c's area (section/images.rs) after the rings.
pub const IMAGES_OFF: usize = 9 << 20;
const _: () = assert!(HEADER + REGIONS * RING <= IMAGES_OFF);
/// K5.4f's catalogue of published named sections (section/kobj.rs) after the image table.
pub const KOBJ_OFF: usize = IMAGES_OFF + super::images::SIZE;
/// The largest host page (arm64 macOS: 16 KiB): the server-written areas clients map read-only
/// (the catalogue, the name sets) start and end on it.
pub const RO_ALIGN: usize = 16384;
const _: () = assert!(KOBJ_OFF.is_multiple_of(RO_ALIGN));
/// K4.3-wide's shared file state (file/share.rs) after the catalogue.
pub const FILES_OFF: usize = (KOBJ_OFF + super::kobj::SIZE + RO_ALIGN - 1) & !(RO_ALIGN - 1);
/// K5.5's name sets of object directories with published sections (section/kdirs.rs).
pub const KDIRS_OFF: usize =
    (FILES_OFF + crate::file::share::SIZE + RO_ALIGN - 1) & !(RO_ALIGN - 1);
/// K5.6b's answers for sections received from another process (section/answers.rs).
pub const ANS_OFF: usize = (KDIRS_OFF + super::kdirs::SIZE + RO_ALIGN - 1) & !(RO_ALIGN - 1);
pub const USED: usize = (ANS_OFF + super::answers::SIZE + RO_ALIGN - 1) & !(RO_ALIGN - 1);
/// The ranges clients map read-only (only the server writes them; a client's stray or forged write
/// into its own mapping faults instead of misleading other processes' lookups).
pub const CLIENT_RO: [(usize, usize); 2] = [(KOBJ_OFF, FILES_OFF), (KDIRS_OFF, USED)];
/// The file is longer than what is used so APFS keeps it sparse (crate::shm::SPARSE_MIN).
pub const TOTAL: usize = crate::shm::SPARSE_MIN;
const _: () = assert!(USED <= TOTAL);

const H_MAGIC: usize = 0;
const H_VERSION: usize = 8;
const H_TOTAL: usize = 16;
const H_SERVER_START: usize = 24;
const H_WRITER: usize = 32;
const H_PENDING: usize = 64;
const H_DIRTY: usize = 128;
const DIRTY_WORDS: usize = REGIONS / 64;

pub const OP_IMAGE: u32 = 1;
pub const OP_MAP: u32 = 2;
pub const OP_UNMAP: u32 = 3;
/// K5.4e: an image section this process created at a reserved handle index.
pub const OP_CREATE: u32 = 4;
/// K5.4f: a published named section this process opened at a reserved handle index.
pub const OP_KOPEN: u32 = 5;
/// K4.3-wide: a file this process opened itself at a reserved handle index (its descriptor
/// travels on the process's socket, its names in a name slot).
pub const OP_FOPEN: u32 = 6;
/// K4.3-wide: this process renamed the file of a handle itself (the new names in a name slot).
pub const OP_RENAMED: u32 = 7;

/// The ring head line: head u32, tail u32, then the handle pool.
const R_POOL: usize = 8;
pub const POOL_CELLS: usize = 32;
const R_OPTIN: usize = R_POOL + POOL_CELLS * 8;
const _: () = assert!(R_OPTIN + 4 <= HEAD);

pub const NAME: &[u8] = b"vmmate-views\0";
const TMP: &[u8] = b"vmmate-views.tmp\0";

/// A record (struct vmm_view_rec in vmmate_nt.h).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rec {
    pub op: u32,
    pub mapping: u32,
    pub base: u64,
    pub size: u64,
    pub start: u64,
    pub access: u32,
    pub pad: [u32; 7],
}
const _: () = assert!(core::mem::size_of::<Rec>() == REC);

/// A mapping of the file (server or client).
#[derive(Clone, Copy)]
pub struct Map {
    pub base: *mut u8,
}

impl Map {
    fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= USED && off.is_multiple_of(4));
        // SAFETY: inside the mapping, aligned; the mapping lives for the process.
        unsafe { &*self.base.add(off).cast::<AtomicU32>() }
    }
    fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= USED && off.is_multiple_of(8));
        // SAFETY: as a32.
        unsafe { &*self.base.add(off).cast::<AtomicU64>() }
    }
    fn ring(region: usize) -> usize {
        HEADER + region * RING
    }
    fn slot(region: usize, n: u32) -> usize {
        Self::ring(region) + HEAD + (n % SLOTS) as usize * REC
    }

    pub fn format(&self, server_start: u64, pid: u32) {
        self.a32(H_VERSION).store(VERSION, Ordering::Relaxed);
        self.a64(H_TOTAL).store(TOTAL as u64, Ordering::Relaxed);
        self.a64(H_SERVER_START)
            .store(server_start, Ordering::Relaxed);
        self.a32(H_WRITER).store(pid, Ordering::Relaxed);
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }

    pub fn valid(&self, server_start: u64) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
            && self.a32(H_VERSION).load(Ordering::Relaxed) == VERSION
            && self.a64(H_TOTAL).load(Ordering::Relaxed) == TOTAL as u64
            && self.a64(H_SERVER_START).load(Ordering::Relaxed) == server_start
    }

    /// Client: appends a record to `region`'s ring (one producer at a time: the caller's lock).
    /// False when the ring is full.
    pub fn push(&self, region: usize, rec: &Rec) -> bool {
        let r = Self::ring(region);
        let head = self.a32(r).load(Ordering::Relaxed);
        let tail = self.a32(r + 4).load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= SLOTS {
            return false;
        }
        let s = Self::slot(region, head);
        // SAFETY: a whole slot inside our region's ring; the server reads it only after `head`
        // (release below) says it is there.
        unsafe { core::ptr::write_volatile(self.base.add(s).cast::<Rec>(), *rec) };
        self.a32(r).store(head.wrapping_add(1), Ordering::Release);
        self.a64(H_DIRTY + region / 64 * 8)
            .fetch_or(1 << (region % 64), Ordering::AcqRel);
        self.a32(H_PENDING).store(1, Ordering::Release);
        true
    }

    /// Client: whether `region`'s ring can take a record (the caller is its only producer).
    pub fn has_room(&self, region: usize) -> bool {
        let r = Self::ring(region);
        let head = self.a32(r).load(Ordering::Relaxed);
        let tail = self.a32(r + 4).load(Ordering::Acquire);
        head.wrapping_sub(tail) < SLOTS
    }

    /// Server: whether any ring may hold records (clears the flag).
    pub fn drain_begin(&self) -> bool {
        self.a32(H_PENDING).load(Ordering::Acquire) != 0
            && self.a32(H_PENDING).swap(0, Ordering::AcqRel) != 0
    }

    /// Server: the dirty bits of word `w` (cleared).
    pub fn take_dirty(&self, w: usize) -> u64 {
        self.a64(H_DIRTY + w * 8).swap(0, Ordering::AcqRel)
    }

    /// Server: the next record of `region`'s ring.
    pub fn pop(&self, region: usize) -> Option<Rec> {
        let r = Self::ring(region);
        let head = self.a32(r).load(Ordering::Acquire);
        let tail = self.a32(r + 4).load(Ordering::Relaxed);
        if head == tail {
            return None;
        }
        if head.wrapping_sub(tail) > SLOTS {
            // a forged head: drop the ring's contents
            self.a32(r + 4).store(head, Ordering::Release);
            return None;
        }
        // SAFETY: a whole slot inside the ring, published by the producer's release of `head`.
        let rec = unsafe {
            core::ptr::read_volatile(self.base.add(Self::slot(region, tail)).cast::<Rec>())
        };
        self.a32(r + 4)
            .store(tail.wrapping_add(1), Ordering::Release);
        Some(rec)
    }

    /// Server: forget whatever `region`'s ring holds (its process is gone), its handle pool and
    /// its opt-in. Calls `dropped` with every queued op 4, 6 and 7 record (an image entry, pending
    /// counts or a name slot to give back).
    pub fn reset(&self, region: usize, mut dropped: impl FnMut(&Rec)) {
        let r = Self::ring(region);
        let mut n = 0;
        while let Some(rec) = self.pop(region) {
            if matches!(rec.op, OP_CREATE | OP_FOPEN | OP_RENAMED) {
                dropped(&rec);
            }
            n += 1;
            if n > SLOTS {
                break;
            }
        }
        let head = self.a32(r).load(Ordering::Acquire);
        self.a32(r + 4).store(head, Ordering::Release);
        self.a32(r + R_OPTIN).store(0, Ordering::Release);
        for c in 0..POOL_CELLS {
            self.a64(r + R_POOL + c * 8).store(0, Ordering::Release);
        }
    }

    /// Server: how many pool cells of `region` are empty, when its process opted in (else 0).
    pub fn pool_want(&self, region: usize) -> usize {
        let r = Self::ring(region);
        if self.a32(r + R_OPTIN).load(Ordering::Acquire) == 0 {
            return 0;
        }
        (0..POOL_CELLS)
            .filter(|c| self.a64(r + R_POOL + c * 8).load(Ordering::Acquire) == 0)
            .count()
    }

    /// Puts `val` (`(index + 1) << 32 | hgen`) into an empty pool cell of `region`. False when
    /// none is empty.
    pub fn pool_put(&self, region: usize, val: u64) -> bool {
        let r = Self::ring(region);
        (0..POOL_CELLS).any(|c| {
            self.a64(r + R_POOL + c * 8)
                .compare_exchange(0, val, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })
    }

    /// Client: takes a reserved `(index, hgen)` from `region`'s pool.
    pub fn pool_take(&self, region: usize) -> Option<(usize, u32)> {
        let r = Self::ring(region);
        for c in 0..POOL_CELLS {
            let cell = self.a64(r + R_POOL + c * 8);
            let v = cell.load(Ordering::Acquire);
            if v >> 32 == 0 || v >> 32 > crate::obj::layout::REGION_ENTRIES as u64 {
                continue;
            }
            if cell
                .compare_exchange(v, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                return Some(((v >> 32) as usize - 1, v as u32));
            }
        }
        None
    }

    /// Client: asks for a handle pool (or stops asking).
    pub fn pool_opt_in(&self, region: usize, on: bool) {
        self.a32(Self::ring(region) + R_OPTIN)
            .store(on as u32, Ordering::Release);
    }
}

// ---------------------------------------------------------------- wineserver side

static SERVER: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

fn server() -> Option<Map> {
    let p = SERVER.load(Ordering::Acquire);
    (!p.is_null()).then_some(Map { base: p })
}

/// Creates and maps `<server dir>/vmmate-views` (renamed into place with the magic written last).
/// Without it (`VMMATE_NT_SECTION=0`, `VMMATE_NT_OFF=view_queue`, a failure) clients queue nothing.
///
/// # Safety
/// `dir_fd` is the server directory's descriptor; called once at start.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_views_init(dir_fd: i32, server_start: u64) -> i32 {
    let c = crate::config();
    if !c.routes_to_rust(b"view_queue", crate::family::Family::Section) {
        return 0;
    }
    // SAFETY: the caller's directory descriptor.
    unsafe {
        if server_shm(c) {
            init_shm(dir_fd, server_start)
        } else {
            init_files(dir_fd, server_start)
        }
    }
}

/// CON3 (docs/designs/con3-srv-shm.md): the queues as an unresizable object handed out as tag 4
/// instead of a file (VMMATE_SRV_SHM=1; kill VMMATE_NT_OFF=srv_shm_views, read by the server
/// only). When the object cannot be made, the file ([`init_files`]), before any client asks:
/// nothing published always means the server made the file.
///
/// # Safety
/// As [`vmm_views_init`].
pub(crate) unsafe fn init_shm(dir_fd: i32, server_start: u64) -> i32 {
    // SAFETY: plain libc calls on NUL-terminated names relative to the server directory.
    unsafe {
        libc::unlinkat(dir_fd, NAME.as_ptr().cast(), 0);
        libc::unlinkat(dir_fd, TMP.as_ptr().cast(), 0);
    }
    let Some(obj) = crate::shmobj::create(USED, false) else {
        // SAFETY: the caller's directory descriptor.
        return unsafe { init_files(dir_fd, server_start) };
    };
    // SAFETY: a fresh read-write mapping of USED bytes, kept for the server's life.
    unsafe { server_format(obj.base, server_start) };
    crate::shmobj::publish(crate::shmobj::tag::VIEWS, obj.fd);
    // SAFETY: the shared areas are in use from here.
    unsafe { server_publish(obj.base) };
    1
}

/// The queue file ([`vmm_views_init`] without the switch, and [`init_shm`]'s fallback).
///
/// # Safety
/// As [`vmm_views_init`].
unsafe fn init_files(dir_fd: i32, server_start: u64) -> i32 {
    // SAFETY: plain libc calls on NUL-terminated names relative to the server directory.
    unsafe {
        libc::unlinkat(dir_fd, TMP.as_ptr().cast(), 0);
        let fd = libc::openat(
            dir_fd,
            TMP.as_ptr().cast(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return 0;
        }
        if libc::ftruncate(fd, TOTAL as libc::off_t) != 0 {
            libc::close(fd);
            libc::unlinkat(dir_fd, TMP.as_ptr().cast(), 0);
            return 0;
        }
        let p = libc::mmap(
            core::ptr::null_mut(),
            USED,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        );
        libc::close(fd);
        if p == libc::MAP_FAILED {
            libc::unlinkat(dir_fd, TMP.as_ptr().cast(), 0);
            return 0;
        }
        server_format(p.cast(), server_start);
        if libc::renameat(dir_fd, TMP.as_ptr().cast(), dir_fd, NAME.as_ptr().cast()) != 0 {
            libc::munmap(p, USED);
            libc::unlinkat(dir_fd, TMP.as_ptr().cast(), 0);
            return 0;
        }
        server_publish(p.cast());
    }
    1
}

/// CON3 (docs/designs/con3-srv-shm.md): this process's mapping of the view queues (USED bytes,
/// read-write) and whether it is the server's object. With `VMMATE_SRV_SHM=1` (`shm`) the object
/// (tag 4, fetched with the mirror's) when the server sent one. `expect`: the server makes the
/// queues as an object (same environment, kill switch not set); then no descriptor means no queues
/// and the path is never opened. Otherwise, and without the switch always, the file at
/// `path`. A descriptor that cannot be mapped leaves the queues off.
///
/// # Safety
/// `path` is NULL or NUL-terminated.
pub(crate) unsafe fn client_source(
    shm: bool,
    expect: bool,
    path: *const libc::c_char,
) -> Option<(*mut u8, bool)> {
    use crate::shmobj::{fetch_once, map_fd, tag::VIEWS, take};
    if shm {
        fetch_once(true);
        let fd = take(VIEWS);
        if fd >= 0 {
            // SAFETY: a descriptor the server sent, now ours.
            return unsafe { map_fd(fd, USED, true) }.map(|p| (p, true));
        }
        if expect {
            return None;
        }
    }
    if path.is_null() {
        return None;
    }
    // SAFETY: caller's path; a shared mapping of the server's file.
    unsafe {
        let fd = libc::open(path, libc::O_RDWR | libc::O_CLOEXEC);
        if fd < 0 {
            return None;
        }
        let mut st: libc::stat = core::mem::zeroed();
        let ok = libc::fstat(fd, &mut st) == 0 && st.st_size as usize >= USED;
        let p = if ok {
            libc::mmap(
                core::ptr::null_mut(),
                USED,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        } else {
            libc::MAP_FAILED
        };
        libc::close(fd);
        (p != libc::MAP_FAILED).then_some((p.cast(), false))
    }
}

/// CON3: the server makes the view queues as an object (`VMMATE_SRV_SHM=1`; kill
/// `VMMATE_NT_OFF=srv_shm_views`, read by the server only: a client takes what the server made).
pub fn server_shm(c: &crate::config::Config) -> bool {
    c.srv_shm && c.routes_to_rust(b"srv_shm_views", crate::family::Family::Section)
}

/// Formats the areas and then the header (its magic last) of a fresh mapping of USED bytes.
///
/// # Safety
/// `p` is a read-write mapping of USED bytes; the server is single-threaded here.
unsafe fn server_format(p: *mut u8, server_start: u64) {
    // SAFETY: offsets inside the caller's mapping.
    unsafe {
        let m = Map { base: p };
        // K5.4c's image table first, then the header (its magic last)
        super::images::Area {
            base: p.add(IMAGES_OFF),
        }
        .format();
        super::kobj::Area {
            base: p.add(KOBJ_OFF),
        }
        .format();
        super::kdirs::Area {
            base: p.add(KDIRS_OFF),
        }
        .format();
        super::answers::Area {
            base: p.add(ANS_OFF),
        }
        .format();
        // K4.3-wide: formatted only when the file family's local opens or links are on
        if crate::file::server_wants_area() {
            let files = crate::file::share::Area {
                base: p.add(FILES_OFF),
            };
            files.format();
            // K4.6: the server's umask (read back at once; the server is single-threaded here)
            let mask = libc::umask(0o022);
            libc::umask(mask);
            files.set_umask(mask as u32);
            crate::file::server_attach(p.add(FILES_OFF));
        }
        m.format(server_start, libc::getpid() as u32);
    }
}

/// The mapping is the server's view queues from now on.
///
/// # Safety
/// `p` was formatted by [`server_format`] and stays mapped for the server's life.
unsafe fn server_publish(p: *mut u8) {
    SERVER.store(p, Ordering::Release);
    // the shared image table is in use only once the file is in place (a failure above leaves
    // the server on its own allocator)
    super::images::server_started();
}

/// # Safety
/// `dir_fd` is the server directory's descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_views_remove(dir_fd: i32) {
    // SAFETY: plain libc call.
    unsafe { libc::unlinkat(dir_fd, NAME.as_ptr().cast(), 0) };
}

/// Dirty regions snapshotted by the current drain (the server is single-threaded).
struct Drain(core::cell::UnsafeCell<[u64; DIRTY_WORDS]>);
// SAFETY: only the wineserver's one thread drains.
unsafe impl Sync for Drain {}
static DRAIN: Drain = Drain(core::cell::UnsafeCell::new([0; DIRTY_WORDS]));

/// 1 when queues may hold records: then call [`vmm_views_take`] until it returns 0.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_views_drain_begin() -> i32 {
    let Some(m) = server() else { return 0 };
    if !m.drain_begin() {
        return 0;
    }
    // SAFETY: single-threaded server.
    let snap = unsafe { &mut *DRAIN.0.get() };
    for (w, s) in snap.iter_mut().enumerate() {
        *s |= m.take_dirty(w);
    }
    1
}

/// The next queued record (its region in `*region`). 0: none left.
///
/// # Safety
/// The out pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_views_take(region: *mut i32, out: *mut Rec) -> i32 {
    let Some(m) = server() else { return 0 };
    // SAFETY: single-threaded server.
    let snap = unsafe { &mut *DRAIN.0.get() };
    for (w, bits) in snap.iter_mut().enumerate() {
        while *bits != 0 {
            let r = w * 64 + bits.trailing_zeros() as usize;
            if let Some(rec) = m.pop(r) {
                if !(OP_IMAGE..=OP_RENAMED).contains(&rec.op) {
                    continue;
                }
                // SAFETY: caller contract.
                unsafe {
                    *region = r as i32;
                    *out = rec;
                }
                return 1;
            }
            *bits &= *bits - 1;
        }
    }
    0
}

/// K2 freed `region` (its process's handle table went): drop its queued records (the image
/// entries their op 4 records counted are released) and its handle pool.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_views_region_gone(region: i32) {
    if let Some(m) = server()
        && region >= 0
        && (region as usize) < REGIONS
    {
        m.reset(region as usize, |rec| match rec.op {
            OP_CREATE if super::data::is_data_rec(rec) => {
                crate::file::open::server_data_map_done(rec.start)
            }
            OP_CREATE => super::images::server_create_dropped(rec),
            _ => crate::file::server_record_dropped(region as usize, rec),
        });
        crate::file::server_region_gone(region as usize);
    }
}

/// K5.4b: how many handle indices `region`'s process wants reserved now (0: it did not opt in,
/// or its pool is full).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_views_pool_want(region: i32) -> i32 {
    match server() {
        Some(m) if region >= 0 && (region as usize) < REGIONS => {
            m.pool_want(region as usize) as i32
        }
        _ => 0,
    }
}

/// K5.4b: hands reserved `(index, hgen)` to `region`'s process. 1 when a cell took it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_views_pool_put(region: i32, index: u32, hgen: u32) -> i32 {
    match server() {
        Some(m) if region >= 0 && (region as usize) < REGIONS && hgen != 0 => {
            m.pool_put(region as usize, ((index as u64 + 1) << 32) | hgen as u64) as i32
        }
        _ => 0,
    }
}

/// The images area of the server's mapping (K5.4c), if the file exists.
pub fn server_base() -> Option<*mut u8> {
    server().map(|m| m.base)
}

/// The images area of this process's mapping (K5.4c), if mapped.
pub fn client_base() -> Option<*mut u8> {
    let p = CLIENT.load(Ordering::Acquire);
    (!p.is_null()).then_some(p)
}

// ---------------------------------------------------------------- client side (ntdll)

static CLIENT: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static READY: AtomicBool = AtomicBool::new(false);
static PUSH_LOCK: AtomicBool = AtomicBool::new(false);
/// Machines whose image views the server accepted for this process after init (0: free slot).
static MACHINES: [AtomicU32; 8] = [const { AtomicU32::new(0) }; 8];

/// Maps the environment's view queues (`path`, NULL: none) after K2's mirror gave this process a
/// region. 1: queues usable.
///
/// # Safety
/// `path` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_views_open(path: *const libc::c_char, server_start: u64) -> i32 {
    if super::vmm_sec_features() & super::SEC_VIEW_QUEUE == 0
        || crate::obj::mirror::region().is_none()
    {
        return 0;
    }
    let cfg = crate::config();
    // SAFETY: caller's path.
    let Some((p, from_shm)) = (unsafe { client_source(cfg.srv_shm, server_shm(cfg), path) }) else {
        return 0;
    };
    if from_shm && crate::config().log {
        crate::log::line(format_args!(
            "section: view queues from the server's object"
        ));
    }
    // SAFETY: a shared mapping of USED bytes of the server's object or file.
    unsafe {
        let p: *mut libc::c_void = p.cast();
        if !(Map { base: p.cast() }).valid(server_start) {
            libc::munmap(p, USED);
            return 0;
        }
        // the catalogue and the name sets are the server's alone
        for (lo, hi) in CLIENT_RO {
            if libc::mprotect(p.cast::<u8>().add(lo).cast(), hi - lo, libc::PROT_READ) != 0 {
                libc::munmap(p, USED);
                return 0;
            }
        }
        CLIENT.store(p.cast(), Ordering::Release);
        // K5.4b: a handle pool for image sections created in the process
        if super::vmm_sec_features() & (super::SEC_HANDLE_POOL | super::SEC_VERIFY)
            == super::SEC_HANDLE_POOL
            && let Some(region) = crate::obj::mirror::region()
        {
            (Map { base: p.cast() }).pool_opt_in(region, true);
        }
    }
    1
}

/// The server's init_process_done for this process is done: from now on no image view is the
/// main image and none raises a debug event unless a debugger is attached.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_views_ready() {
    READY.store(true, Ordering::Release);
}

fn machine_ok(machine: u32) -> bool {
    machine != 0
        && MACHINES
            .iter()
            .any(|m| m.load(Ordering::Relaxed) == machine)
}

/// A map_image_view went to the server for `machine` and answered `status`; `same` is whether the
/// predicted status matched (-1: not predicted). Teaches the queue which machines the server
/// accepts, and counts verify comparisons.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_view_seen(machine: u32, status: u32, same: i32) {
    const STATUS_IMAGE_NOT_AT_BASE: u32 = 0x4000_0003;
    // only what the queue would have predicted is compared: a machine it has seen accepted
    let comparable = machine_ok(machine);
    if READY.load(Ordering::Acquire)
        && (status == 0 || status == STATUS_IMAGE_NOT_AT_BASE)
        && !machine_ok(machine)
    {
        for m in &MACHINES {
            if m.compare_exchange(0, machine, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break;
            }
        }
    }
    super::bump(super::ctr::VIEWS_SYNC);
    if same >= 0 && comparable && super::vmm_sec_features() & super::SEC_VERIFY != 0 {
        if same == 0 {
            crate::log::line(format_args!(
                "verify section: map_image_view machine {machine:#x} answered {status:#x}, predicted otherwise"
            ));
        }
        super::vmm_sec_count(super::ctr::VERIFY as u32, same);
    }
}

/// Queues a view registration instead of its request. Returns 1 when queued (the caller treats
/// the request as answered: success, or its predicted status), 0 when the request must be sent.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_view_queue(
    op: u32,
    mapping: u32,
    base: u64,
    size: u64,
    start: u64,
    access: u32,
    machine: u32,
) -> i32 {
    let f = super::vmm_sec_features();
    if f & super::SEC_VIEW_QUEUE == 0
        || f & super::SEC_VERIFY != 0
        || !READY.load(Ordering::Acquire)
    {
        return 0;
    }
    let p = CLIENT.load(Ordering::Acquire);
    let Some(region) = crate::obj::mirror::region() else {
        return 0;
    };
    if p.is_null() || base == 0 {
        return 0;
    }
    if op != OP_UNMAP {
        // the handle the server will look up: a live section handle granting the access
        let Some(e) = crate::obj::live(mapping) else {
            return 0;
        };
        let granted = e.access & !crate::obj::layout::ACCESS_RESERVED;
        if e.ty != crate::obj::layout::ty::SECTION || granted & access != access {
            return 0;
        }
        if op == OP_IMAGE && !machine_ok(machine) {
            return 0;
        }
    }
    let rec = Rec {
        op,
        mapping,
        base,
        size,
        start,
        access,
        pad: [0; 7],
    };
    let ok = push(Map { base: p }, region, &rec);
    if ok {
        super::bump(super::ctr::VIEWS_QUEUED);
    }
    ok as i32
}

/// Appends `rec` to this process's ring (one producer at a time).
fn push(m: Map, region: usize, rec: &Rec) -> bool {
    // every signal blocked: a thread suspended while it holds the lock would stall its suspender
    let _signals = crate::sig::Blocked::new();
    while PUSH_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let ok = m.push(region, rec);
    PUSH_LOCK.store(false, Ordering::Release);
    ok
}

/// K5.4b/e/f: this process's ring, when creations and opens may be queued (the queue is mapped
/// and the region is ours). Unlike view registrations they need no part of the server's init of
/// the process (no entry point, no machine, no debug event): only the handle the record names.
pub(crate) fn client_ring() -> Option<(Map, usize)> {
    let p = CLIENT.load(Ordering::Acquire);
    let region = crate::obj::mirror::region()?;
    (!p.is_null() && crate::obj::mirror::owns_region()).then_some((Map { base: p }, region))
}

/// K5.4e: queues an op 4 record (the caller took its handle from the pool).
pub(super) fn push_create(m: Map, region: usize, rec: &Rec) -> bool {
    push(m, region, rec)
}

/// K4.3-wide: under the queue's lock, when the ring has room, runs `act` and queues `rec` if it
/// succeeded (a rename and its record, a descriptor sent and its op 6 record: no other record of
/// this process comes between, and the record cannot be refused once `act` is done). False when
/// nothing was done. The caller blocks signals.
pub(crate) fn push_rec_with(m: Map, region: usize, rec: &Rec, act: impl FnOnce() -> bool) -> bool {
    while PUSH_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    let ok = m.has_room(region) && act() && m.push(region, rec);
    PUSH_LOCK.store(false, Ordering::Release);
    ok
}

/// K5.4b: gives a pool entry back (a creation that did not happen). False when no cell is free:
/// the index then stays reserved, unused, until the process exits.
pub(crate) fn pool_return(m: Map, region: usize, index: usize, hgen: u32) -> bool {
    m.pool_put(region, ((index as u64 + 1) << 32) | hgen as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn area() -> Vec<u64> {
        std::vec![0u64; USED / 8]
    }

    #[test]
    fn a_full_ring_runs_no_action() {
        // a descriptor is sent (the action) only when its record is certain to be queued
        let mut v = area();
        let m = Map {
            base: v.as_mut_ptr().cast(),
        };
        m.format(7, 1);
        let rec = Rec {
            op: OP_FOPEN,
            ..Rec::default()
        };
        let mut acts = 0;
        for _ in 0..SLOTS {
            assert!(push_rec_with(m, 2, &rec, || {
                acts += 1;
                true
            }));
        }
        assert!(!push_rec_with(m, 2, &rec, || {
            acts += 1;
            true
        }));
        assert_eq!(acts, SLOTS, "no action once the ring is full");
        assert!(m.pop(2).is_some());
        assert!(
            !push_rec_with(m, 2, &rec, || false),
            "a failed action queues nothing"
        );
        assert!(push_rec_with(m, 2, &rec, || true));
    }

    #[test]
    fn push_pop_in_order_and_full() {
        let mut v = area();
        let m = Map {
            base: v.as_mut_ptr().cast(),
        };
        m.format(7, 1);
        assert!(m.valid(7) && !m.valid(8));
        assert!(!m.drain_begin());
        let rec = |i: u64| Rec {
            op: OP_MAP,
            mapping: 4,
            base: i,
            size: 1,
            ..Rec::default()
        };
        for i in 0..SLOTS as u64 {
            assert!(m.push(3, &rec(i)));
        }
        assert!(!m.push(3, &rec(999)), "full");
        assert!(m.drain_begin());
        assert_eq!(m.take_dirty(0), 1 << 3);
        for i in 0..SLOTS as u64 {
            assert_eq!(m.pop(3), Some(rec(i)));
        }
        assert_eq!(m.pop(3), None);
        assert!(m.push(3, &rec(5)), "room again, wrapped");
        assert_eq!(m.pop(3), Some(rec(5)));
    }

    /// CON3: the queues as a server-made object (tag 4's): a client maps it from a copy of the
    /// descriptor, produces records, the server drains them in order, while an attacker holding
    /// the client's descriptor tries to resize it.
    #[test]
    fn con3_queues_in_an_object_nobody_can_resize() {
        use crate::shmobj::{create, map_fd, tests::dup, tests::try_resize};
        let o = create(USED, false).expect("USED is whole pages");
        let srv = Map { base: o.base };
        srv.format(9, 1);
        // SAFETY: the test's own copy, closed by map_fd.
        let base = unsafe { map_fd(dup(o.fd), USED, true) }.expect("client mapping");
        let c = Map { base };
        assert!(c.valid(9) && !c.valid(10));
        let attacker = dup(o.fd);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let rounds = std::sync::Arc::new(AtomicU32::new(0));
        let (s, rn) = (stop.clone(), rounds.clone());
        let t = std::thread::spawn(move || {
            let mut n = 0;
            while !s.load(Ordering::Relaxed) {
                n += try_resize(attacker, USED);
                #[cfg(target_os = "linux")]
                {
                    n += crate::shmobj::tests::try_resize_reopened(attacker, USED);
                }
                rn.fetch_add(1, Ordering::Relaxed);
            }
            // SAFETY: the thread's descriptor.
            unsafe { libc::close(attacker) };
            n
        });
        let rec = |i: u64| Rec {
            op: OP_MAP,
            mapping: 4,
            base: i,
            size: 1,
            ..Rec::default()
        };
        while rounds.load(Ordering::Relaxed) < 1 {
            std::thread::yield_now();
        }
        let mut next = 0u64;
        for i in 0..20_000u64 {
            while !c.push(7, &rec(i)) {
                srv.drain_begin();
                while let Some(r) = srv.pop(7) {
                    assert_eq!(r, rec(next), "in order");
                    next += 1;
                }
            }
        }
        while let Some(r) = srv.pop(7) {
            assert_eq!(r, rec(next));
            next += 1;
        }
        while rounds.load(Ordering::Relaxed) < 3 {
            std::thread::yield_now();
        }
        stop.store(true, Ordering::Relaxed);
        assert!(t.join().unwrap() >= 5, "the attacker ran");
        assert_eq!(next, 20_000, "every record drained once");
        assert!(c.valid(9), "the header is intact");
    }

    #[test]
    fn reset_and_forged_heads() {
        let mut v = area();
        let m = Map {
            base: v.as_mut_ptr().cast(),
        };
        m.format(1, 1);
        let rec = Rec {
            op: OP_UNMAP,
            base: 0x1000,
            ..Rec::default()
        };
        assert!(m.push(511, &rec));
        assert!(m.push(511, &rec));
        m.reset(511, |_| {});
        assert_eq!(m.pop(511), None);
        // a forged head far ahead of the tail drops the ring
        m.a32(Map::ring(5)).store(SLOTS + 10, Ordering::Release);
        assert_eq!(m.pop(5), None);
        assert_eq!(m.pop(5), None);
    }

    #[test]
    fn handle_pool_cells() {
        let mut v = area();
        let m = Map {
            base: v.as_mut_ptr().cast(),
        };
        m.format(1, 1);
        assert_eq!(m.pool_want(9), 0, "not opted in");
        m.pool_opt_in(9, true);
        assert_eq!(m.pool_want(9), POOL_CELLS);
        for i in 0..POOL_CELLS as u64 {
            assert!(m.pool_put(9, ((i + 11) << 32) | 3));
        }
        assert!(!m.pool_put(9, (99 << 32) | 3), "full");
        assert_eq!(m.pool_want(9), 0);
        assert_eq!(m.pool_take(9), Some((10, 3)));
        assert_eq!(m.pool_want(9), 1);
        assert_eq!(m.pool_take(8), None, "another region's pool");
        // forged cells are never taken
        m.a64(Map::ring(8) + R_POOL)
            .store(u64::MAX, Ordering::Relaxed);
        assert_eq!(m.pool_take(8), None);
        // the process goes: its records are dropped (op 4 reported), pool and opt-in cleared
        let rec = Rec {
            op: OP_CREATE,
            start: 5,
            ..Rec::default()
        };
        assert!(m.push(9, &rec));
        assert!(m.push(
            9,
            &Rec {
                op: OP_UNMAP,
                ..Rec::default()
            }
        ));
        let mut dropped = 0;
        m.reset(9, |r| {
            assert_eq!(r.start, 5);
            dropped += 1;
        });
        assert_eq!(dropped, 1);
        assert_eq!(m.pool_want(9), 0);
        m.pool_opt_in(9, true);
        assert_eq!(m.pool_want(9), POOL_CELLS, "cells emptied");
        assert_eq!(m.pop(9), None);
    }
}
