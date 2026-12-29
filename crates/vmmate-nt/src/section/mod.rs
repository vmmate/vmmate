// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5: sections and image mapping in the process (docs/designs/k5-sections.md), family SECTION.
//!
//! K5.1 (engine patch 0071): the committed pages of pagefile-backed `SEC_RESERVE` sections live
//! in a bitmap after the section's data in its own backing file ([`commit`]). The wineserver
//! creates and formats it and answers its two requests from it; a process that maps a view
//! answers `NtAllocateVirtualMemory(MEM_COMMIT)` on the view and the committed-range part of
//! `NtQueryVirtualMemory` from its own mapping of the same bitmap, with no request.
//!
//! K5.2 ([`info`], 0071): a section's `get_mapping_info` answer comes with its handle and is kept.
//! K5.3a ([`same`], 0071/0077): Wine builtins mapped from the program's own section.
//! K5.3b ([`views`], 0077): view registrations queued for the server, applied before any request.
//! K5.3c/d (0077): map addresses with the section; NLS tables mapped from their files.
//! K5.4a ([`image`], 0078): image headers read in the process.
//! K5.4b-e ([`images`], [`local`], 0081): handle values the server reserves per process, the map
//! addresses in shared memory, the opens' share modes, image sections created in the process.
//!
//! Switches: `VMMATE_NT_SECTION=0` (the family: the wineserver makes no bitmaps and no view
//! queues, every process asks it), `VMMATE_NT_OFF=commit_local|section_info|builtin_same|
//! view_queue|nls_local` (one part off in this process), `VMMATE_NT_OFF=commit_bitmap|view_queue`
//! (read by the wineserver), `VMMATE_NT_VERIFY=SECTION` (each local answer is also asked of the
//! server and compared; views are never queued).

pub mod answers;
pub mod commit;
pub mod data;
pub mod image;
pub mod images;
pub mod info;
pub mod kdirs;
pub mod kobj;
pub mod local;
pub mod same;
pub mod views;

use crate::family::Family;
use commit::{Bitmap, Geometry};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Features (`VMM_SEC_*` in vmmate_nt.h).
pub const SEC_COMMIT_LOCAL: u32 = 1;
/// K5.2: get_mapping_info's answer kept per handle (needs K2's mirror).
pub const SEC_INFO_CACHE: u32 = 2;
/// K5.3a: builtin DLLs mapped from the program's own section when the files are identical, and
/// missing builtin candidates answered without an open.
pub const SEC_BUILTIN_SAME: u32 = 4;
/// K5.3b: view registrations queued for the server (needs K2's mirror: its region).
pub const SEC_VIEW_QUEUE: u32 = 8;
/// K5.3d: NLS tables mapped from their files (no named section).
pub const SEC_NLS_LOCAL: u32 = 16;
/// K5.4a: verify-only, NtCreateSection(SEC_IMAGE) compares its own reading of the image header
/// with the server's (`VMMATE_NT_VERIFY=image_parse` or `=SECTION`; needs K5.2's kept answer).
pub const SEC_IMAGE_VERIFY: u32 = 32;
/// K5.4b: the process asks the server for a pool of reserved handle indices (needs the queue).
pub const SEC_HANDLE_POOL: u32 = 64;
/// K5.4d/e: unnamed image sections of files opened without writers created in the process
/// (needs the pool, the kept answers and the descriptor cache).
pub const SEC_IMAGE_LOCAL: u32 = 128;
pub const SEC_VERIFY: u32 = 0x100;
/// K5.4f: published named sections (KnownDlls) opened in the process (needs the pool).
pub const SEC_KOBJ_LOCAL: u32 = 0x200;
/// K5.5: names not in a directory with published sections answered "not found" in the process
/// (`kobj_negative`; needs K5.4f).
pub const SEC_KOBJ_NEG: u32 = 0x400;
/// K5.6a: unnamed read-only data sections of files created in the process (`data_local`; needs
/// the pool, the kept answers and the descriptor cache).
pub const SEC_DATA_LOCAL: u32 = 0x800;
/// K5.6b: answers the server published for sections received from another process
/// (`section_received`; needs the kept answers).
pub const SEC_RECEIVED: u32 = 0x1000;
/// K5.7 (`crate::xproc`): another process's memory read and written through its task port in
/// the process (switch `VMMATE_NT_OFF=xproc_mem`).
pub const SEC_XP_MEM: u32 = 0x2000;
/// K5.7: another process's lasting `get_process_info` facts kept with the handle, and
/// `NtCompareObjects` with the current-process pseudo handle answered (`xproc_info`).
pub const SEC_XP_INFO: u32 = 0x4000;
/// K5.9 (`crate::xproc::vmm_xp_code_word`): a remote write that fully succeeded skips engine
/// patch arm64/0019's code check (an APC into the target) when the target's PEB word says no
/// translated page was writable (switch `VMMATE_NT_OFF=xproc_code`; needs `xproc_mem`).
pub const SEC_XP_CODE: u32 = 0x8000;
const DECIDED: u32 = 0x8000_0000;

static FEATURES: AtomicU32 = AtomicU32::new(0);

pub mod ctr {
    pub const COMMIT_LOCAL: usize = 0;
    pub const COMMIT_SERVER: usize = 1;
    pub const QUERY_LOCAL: usize = 2;
    pub const QUERY_SERVER: usize = 3;
    pub const VIEWS: usize = 4;
    pub const VIEWS_NO_BITMAP: usize = 5;
    pub const VERIFY: usize = 6;
    pub const VDIFF: usize = 7;
    pub const INFO_PUT: usize = 8;
    pub const INFO_HIT: usize = 9;
    pub const INFO_MISS: usize = 10;
    pub const BUILTIN_MISSING: usize = 11;
    pub const BUILTIN_SAME: usize = 12;
    pub const BUILTIN_OTHER: usize = 13;
    pub const BUILTIN_COMPARED: usize = 14;
    pub const VIEWS_QUEUED: usize = 15;
    pub const VIEWS_SYNC: usize = 16;
    pub const NLS_LOCAL: usize = 17;
    pub const IMAGE_SAME: usize = 18;
    pub const IMAGE_DIFF: usize = 19;
    pub const IMAGE_REJECT: usize = 20;
    pub const IMAGE_LOCAL: usize = 21;
    pub const IMAGE_LOCAL_REJECT: usize = 22;
    pub const IMAGE_LOCAL_NOPOOL: usize = 23;
    pub const IMAGE_LOCAL_OTHER: usize = 24;
    pub const IMAGE_LOCAL_EARLY: usize = 25;
    pub const IMAGE_LOCAL_NOFILE: usize = 26;
    pub const IMAGE_BLOB_SAME: usize = 27;
    pub const IMAGE_BLOB_DIFF: usize = 28;
    pub const KOBJ_LOCAL: usize = 29;
    pub const KOBJ_MISS: usize = 30;
    pub const KOBJ_SAME: usize = 31;
    pub const KOBJ_DIFF: usize = 32;
    pub const KOBJ_NEG: usize = 33;
    pub const KOBJ_NEG_SAME: usize = 34;
    pub const KOBJ_NEG_DIFF: usize = 35;
    pub const DATA_LOCAL: usize = 36;
    pub const DATA_LOCAL_NOFILE: usize = 37;
    pub const DATA_LOCAL_WRITER: usize = 38;
    pub const DATA_LOCAL_NOPOOL: usize = 39;
    pub const DATA_LOCAL_OTHER: usize = 40;
    pub const DATA_LOCAL_WITHDRAWN: usize = 41;
    pub const DATA_BLOB_SAME: usize = 42;
    pub const DATA_BLOB_DIFF: usize = 43;
    pub const RECV_HIT: usize = 44;
    pub const XP_READ: usize = 45;
    pub const XP_WRITE: usize = 46;
    pub const XP_FAIL: usize = 47;
    pub const XP_FETCH: usize = 48;
    pub const XP_PORTS: usize = 49;
    pub const XP_FETCH_FAIL: usize = 50;
    pub const XP_INFO: usize = 51;
    pub const XP_SELF: usize = 52;
    pub const XP_SAME: usize = 53;
    pub const XP_DIFF: usize = 54;
    pub const XP_READ_FAIL: usize = 55;
    /// Verify mode's rights checks on a received port (K5.8; K5.9 split the refusals out into
    /// `XP_DENY_*`): a control port that could start a thread (and end it again), and one that
    /// could not, or whose thread could not be ended.
    pub const XP_RIGHTS_OK: usize = 56;
    pub const XP_RIGHTS_BAD: usize = 57;
    /// Copies of more than the locked size made after taking a port reference (K5.8).
    pub const XP_UNLOCKED: usize = 58;
    /// Verify mode's refusal checks (K5.9): the server refused the control port to a handle
    /// without the thread rights and sent none, or it did not.
    pub const XP_DENY_OK: usize = 59;
    pub const XP_DENY_BAD: usize = 60;
    /// K5.9: remote writes whose code check the target's PEB word made unneeded, writes that
    /// kept it (the word not clean, unreadable, no port), and in verify mode the writes the word
    /// cleared whose range the code check found executable (`xp-code-clean-exec`: executable bytes without
    /// live translations, e.g. code written before it ran; not an error, and not a count of redundant
    /// checks: it counts the cleared writes into executable memory).
    pub const XP_CODE_SKIP: usize = 61;
    pub const XP_CODE_CHECK: usize = 62;
    pub const XP_CODE_CLEAN_EXEC: usize = 63;
    pub const N: usize = 64;
    pub const NAMES: [&str; N] = [
        "commit-local",
        "commit-server",
        "query-local",
        "query-server",
        "views",
        "views-nobitmap",
        "sec-verified",
        "sec-vdiff",
        "info-kept",
        "info-hit",
        "info-miss",
        "builtin-missing",
        "builtin-same",
        "builtin-other",
        "builtin-compared",
        "views-queued",
        "image-views-sent",
        "nls-local",
        "image-same",
        "image-diff",
        "image-reject",
        "image-local",
        "image-local-reject",
        "image-local-nopool",
        "image-local-other",
        "image-local-early",
        "image-local-nofile",
        "image-blob-same",
        "image-blob-diff",
        "kobj-local",
        "kobj-miss",
        "kobj-same",
        "kobj-diff",
        "kobj-neg",
        "kobj-neg-same",
        "kobj-neg-diff",
        "data-local",
        "data-local-nofile",
        "data-local-writer",
        "data-local-nopool",
        "data-local-other",
        "data-local-withdrawn",
        "data-blob-same",
        "data-blob-diff",
        "recv-hit",
        "xp-read",
        "xp-write",
        "xp-fail",
        "xp-fetch",
        "xp-ports",
        "xp-fetch-fail",
        "xp-info",
        "xp-self",
        "xp-same",
        "xp-diff",
        "xp-read-fail",
        "xp-rights-ok",
        "xp-rights-bad",
        "xp-unlocked",
        "xp-deny-ok",
        "xp-deny-bad",
        "xp-code-skip",
        "xp-code-check",
        "xp-code-clean-exec",
    ];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

fn bump(which: usize) {
    COUNTERS[which].fetch_add(1, Ordering::Relaxed);
}

/// Decides the client features from the configuration and the OBJ features (pure; tested).
pub fn decide(cfg: &crate::config::Config, obj: u32) -> u32 {
    let mut f = 0;
    if cfg.routes_to_rust(b"commit_local", Family::Section) {
        f |= SEC_COMMIT_LOCAL;
    }
    // kept answers are keyed by K2's handle generations
    if obj & crate::obj::OBJ_MIRROR != 0 && cfg.routes_to_rust(b"section_info", Family::Section) {
        f |= SEC_INFO_CACHE;
    }
    if cfg.routes_to_rust(b"builtin_same", Family::Section) {
        f |= SEC_BUILTIN_SAME;
    }
    if cfg.routes_to_rust(b"nls_local", Family::Section) {
        f |= SEC_NLS_LOCAL;
    }
    if obj & crate::obj::OBJ_MIRROR != 0 && cfg.routes_to_rust(b"view_queue", Family::Section) {
        f |= SEC_VIEW_QUEUE;
    }
    if f & SEC_INFO_CACHE != 0 && cfg.verifies(b"image_parse", Family::Section) {
        f |= SEC_IMAGE_VERIFY;
    }
    if f & SEC_VIEW_QUEUE != 0 && cfg.routes_to_rust(b"handle_pool", Family::Section) {
        f |= SEC_HANDLE_POOL;
    }
    if f & SEC_HANDLE_POOL != 0
        && f & SEC_INFO_CACHE != 0
        && obj & crate::obj::OBJ_CACHE != 0
        && cfg.routes_to_rust(b"image_local", Family::Section)
    {
        f |= SEC_IMAGE_LOCAL;
    }
    if f & SEC_HANDLE_POOL != 0
        && f & SEC_INFO_CACHE != 0
        && obj & crate::obj::OBJ_CACHE != 0
        && cfg.routes_to_rust(b"kobj_local", Family::Section)
    {
        f |= SEC_KOBJ_LOCAL;
    }
    if f & SEC_HANDLE_POOL != 0
        && f & SEC_INFO_CACHE != 0
        && obj & crate::obj::OBJ_CACHE != 0
        && cfg.routes_to_rust(b"data_local", Family::Section)
    {
        f |= SEC_DATA_LOCAL;
    }
    if f & SEC_INFO_CACHE != 0 && cfg.routes_to_rust(b"section_received", Family::Section) {
        f |= SEC_RECEIVED;
    }
    // keyed by K2's handle identities
    if obj & crate::obj::OBJ_MIRROR != 0 && cfg.routes_to_rust(b"xproc_mem", Family::Section) {
        f |= SEC_XP_MEM;
    }
    if obj & crate::obj::OBJ_MIRROR != 0 && cfg.routes_to_rust(b"xproc_info", Family::Section) {
        f |= SEC_XP_INFO;
    }
    if f & SEC_XP_MEM != 0 && cfg.routes_to_rust(b"xproc_code", Family::Section) {
        f |= SEC_XP_CODE;
    }
    if f & SEC_KOBJ_LOCAL != 0 && cfg.routes_to_rust(b"kobj_negative", Family::Section) {
        f |= SEC_KOBJ_NEG;
    }
    if f != 0 && cfg.verifies(b"NtMapViewOfSection", Family::Section) {
        f |= SEC_VERIFY;
    }
    f
}

/// Whether the wineserver makes bitmaps (pure; tested).
pub fn server_decides(cfg: &crate::config::Config) -> bool {
    cfg.routes_to_rust(b"commit_bitmap", Family::Section)
}

/// The process's K5 features (decided on first use).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_features() -> u32 {
    let f = FEATURES.load(Ordering::Relaxed);
    if f & DECIDED != 0 {
        return f & !DECIDED;
    }
    // decided once the OBJ family decided (ntdll's first server contact maps the mirror)
    let obj = crate::obj::features();
    let f = decide(crate::config(), obj);
    if obj != 0 || !crate::config().routes_to_rust(b"get_handle_fd", Family::Obj) {
        FEATURES.store(f | DECIDED, Ordering::Relaxed);
    }
    f
}

/// Counts a K5 event (`what`: `ctr::*`); for `ctr::VERIFY`, `same` 0 records a difference.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_count(what: u32, same: i32) {
    let w = what as usize;
    if w < ctr::N {
        bump(w);
    }
    if w == ctr::VERIFY && same == 0 {
        bump(ctr::VDIFF);
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            crate::log::line(format_args!("verify section: a difference"));
        }
    }
}

// ---------------------------------------------------------------- mapping a bitmap area

/// Maps the bitmap area of a section of `size` bytes from its backing file `fd`. Null on failure.
fn map_area(fd: i32, size: u64, g: &Geometry) -> *mut AtomicU64 {
    // SAFETY: a fresh shared mapping of a range of the caller's descriptor.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            g.len as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            commit::area_offset(size) as libc::off_t,
        )
    };
    if p == libc::MAP_FAILED {
        core::ptr::null_mut()
    } else {
        p.cast()
    }
}

/// # Safety
/// `p` is a mapping of `g.len` bytes made by [`map_area`].
unsafe fn area<'a>(p: *mut AtomicU64, g: &Geometry) -> &'a [AtomicU64] {
    // SAFETY: caller contract; the mapping stays until its owner unmaps it.
    unsafe { core::slice::from_raw_parts(p, (g.len / 8) as usize) }
}

// ---------------------------------------------------------------- wineserver side (server/mapping.c)

/// Size the backing file of a new pagefile-backed `SEC_RESERVE` section of `size` bytes must have
/// so it carries a bitmap; 0: none (the server keeps Wine's ranges for it).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_commit_file_size(size: u64) -> u64 {
    static ON: AtomicU32 = AtomicU32::new(0);
    let mut on = ON.load(Ordering::Relaxed);
    if on == 0 {
        on = if server_decides(crate::config()) {
            1
        } else {
            2
        };
        ON.store(on, Ordering::Relaxed);
    }
    if on != 1 {
        return 0;
    }
    commit::file_size(size).unwrap_or(0)
}

/// Maps and formats the bitmap of a section of `size` bytes whose backing file `fd` was created
/// [`vmm_sec_commit_file_size`] long. Null: no bitmap (the magic is not written, so clients
/// never use it either).
///
/// # Safety
/// `fd` is the section's backing file.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_commit_server_map(fd: i32, size: u64) -> *mut libc::c_void {
    let Some(g) = Geometry::of(size) else {
        return core::ptr::null_mut();
    };
    let p = map_area(fd, size, &g);
    if p.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: fresh mapping of g.len bytes.
    if Bitmap::format(g, unsafe { area(p, &g) }).is_none() {
        // SAFETY: our mapping.
        unsafe { libc::munmap(p.cast(), g.len as usize) };
        return core::ptr::null_mut();
    }
    p.cast()
}

/// # Safety
/// `p` came from [`vmm_sec_commit_server_map`] for `size`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_commit_server_unmap(p: *mut libc::c_void, size: u64) {
    if let Some(g) = Geometry::of(size)
        && !p.is_null()
    {
        // SAFETY: caller contract.
        unsafe { libc::munmap(p, g.len as usize) };
    }
}

/// `add_mapping_committed_range` on a view starting `start` bytes into the section, `view_size`
/// long. 1: done; 0: invalid parameters (the server sets STATUS_INVALID_PARAMETER).
///
/// # Safety
/// `p` came from [`vmm_sec_commit_server_map`] for `size`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_commit_server_add(
    p: *mut libc::c_void,
    size: u64,
    start: u64,
    view_size: u64,
    offset: u64,
    len: u64,
) -> i32 {
    let Some(g) = Geometry::of(size) else {
        return 0;
    };
    // SAFETY: caller contract.
    let Some(bm) = Bitmap::open(size, unsafe { area(p.cast(), &g) }) else {
        return 0;
    };
    commit::add(&bm, start, view_size, offset, len) as i32
}

/// `get_mapping_committed_range`: 1 with `*committed` and `*run` (bytes) set; 0: invalid.
///
/// # Safety
/// `p` came from [`vmm_sec_commit_server_map`] for `size`; the out pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_commit_server_find(
    p: *mut libc::c_void,
    size: u64,
    start: u64,
    view_size: u64,
    offset: u64,
    committed: *mut i32,
    run: *mut u64,
) -> i32 {
    let Some(g) = Geometry::of(size) else {
        return 0;
    };
    // SAFETY: caller contract.
    let Some(bm) = Bitmap::open(size, unsafe { area(p.cast(), &g) }) else {
        return 0;
    };
    match commit::query(&bm, start, view_size, offset) {
        Some((c, n)) => {
            // SAFETY: caller contract.
            unsafe {
                *committed = c as i32;
                *run = n;
            }
            1
        }
        None => 0,
    }
}

// ---------------------------------------------------------------- client side (ntdll virtual.c)

/// A view of a `SEC_RESERVE` section whose bitmap this process mapped.
#[derive(Clone, Copy)]
struct View {
    base: u64,
    view_size: u64,
    start: u64,
    section: u64,
    area: *mut AtomicU64,
}

const EMPTY: View = View {
    base: 0,
    view_size: 0,
    start: 0,
    section: 0,
    area: core::ptr::null_mut(),
};

/// Open addressing on the view base, linear probing, backward-shift deletion.
const SLOTS: usize = 1024;

struct Views {
    lock: AtomicBool,
    slots: UnsafeCell<[View; SLOTS]>,
    count: UnsafeCell<usize>,
}
// SAFETY: every access to the slots holds `lock`.
unsafe impl Sync for Views {}

static VIEWS: Views = Views {
    lock: AtomicBool::new(false),
    slots: UnsafeCell::new([EMPTY; SLOTS]),
    count: UnsafeCell::new(0),
};

struct Guard;
impl Guard {
    fn take() -> Guard {
        // ntdll calls in under virtual_mutex with signals blocked, so this never spins in
        // practice; it only keeps the table sound on its own.
        while VIEWS
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        Guard
    }
    #[allow(
        clippy::mut_from_ref,
        reason = "returns table state behind the spin lock, which `self` (Guard) holds"
    )]
    fn slots(&self) -> &mut [View; SLOTS] {
        // SAFETY: the lock is held for the guard's life.
        unsafe { &mut *VIEWS.slots.get() }
    }
    #[allow(
        clippy::mut_from_ref,
        reason = "returns table state behind the spin lock, which `self` (Guard) holds"
    )]
    fn count(&self) -> &mut usize {
        // SAFETY: as above.
        unsafe { &mut *VIEWS.count.get() }
    }
}
impl Drop for Guard {
    fn drop(&mut self) {
        VIEWS.lock.store(false, Ordering::Release);
    }
}

fn home(base: u64) -> usize {
    ((base >> 12).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 54) as usize % SLOTS
}

fn find(slots: &[View; SLOTS], base: u64) -> Option<usize> {
    let mut i = home(base);
    for _ in 0..SLOTS {
        if slots[i].base == base {
            return Some(i);
        }
        if slots[i].base == 0 {
            return None;
        }
        i = (i + 1) % SLOTS;
    }
    None
}

fn insert(g: &Guard, v: View) -> bool {
    let slots = g.slots();
    if *g.count() >= SLOTS * 3 / 4 || find(slots, v.base).is_some() {
        return false;
    }
    let mut i = home(v.base);
    while slots[i].base != 0 {
        i = (i + 1) % SLOTS;
    }
    slots[i] = v;
    *g.count() += 1;
    true
}

fn remove(g: &Guard, base: u64) -> Option<View> {
    let slots = g.slots();
    let mut i = find(slots, base)?;
    let gone = slots[i];
    slots[i] = EMPTY;
    *g.count() -= 1;
    // backward shift: move later members of the probe run into the hole
    let mut j = i;
    loop {
        j = (j + 1) % SLOTS;
        if slots[j].base == 0 {
            break;
        }
        let h = home(slots[j].base);
        let between = if i <= j {
            i < h && h <= j
        } else {
            i < h || h <= j
        };
        if !between {
            slots[i] = slots[j];
            slots[j] = EMPTY;
            i = j;
        }
    }
    Some(gone)
}

/// Registers a view of a `SEC_RESERVE` section that this process just mapped: `base`/`view_size`
/// as the server's map_view request names it, `start` its offset in the section of `section`
/// bytes, `fd` the section's backing file. Maps the bitmap when the file carries one. Returns 1
/// when the view's committed ranges are answered in process from now on, else 0 (Wine's path).
/// Called under ntdll's virtual_mutex.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_view_add(
    base: u64,
    view_size: u64,
    fd: i32,
    section: u64,
    start: u64,
) -> i32 {
    if vmm_sec_features() & SEC_COMMIT_LOCAL == 0 || base == 0 {
        return 0;
    }
    let Some(g) = Geometry::of(section) else {
        bump(ctr::VIEWS_NO_BITMAP);
        return 0;
    };
    let Some(need) = commit::file_size(section) else {
        return 0;
    };
    // SAFETY: fstat into a zeroed buffer.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it.
    if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_size as u64) < need {
        bump(ctr::VIEWS_NO_BITMAP);
        return 0;
    }
    let p = map_area(fd, section, &g);
    if p.is_null() {
        bump(ctr::VIEWS_NO_BITMAP);
        return 0;
    }
    // SAFETY: fresh mapping of g.len bytes.
    let ok = Bitmap::open(section, unsafe { area(p, &g) }).is_some()
        && insert(
            &Guard::take(),
            View {
                base,
                view_size,
                start,
                section,
                area: p,
            },
        );
    if !ok {
        // SAFETY: our mapping.
        unsafe { libc::munmap(p.cast(), g.len as usize) };
        bump(ctr::VIEWS_NO_BITMAP);
        return 0;
    }
    bump(ctr::VIEWS);
    1
}

/// Forgets the view at `base` (ntdll's delete_view of a `SEC_RESERVE` view) and unmaps its
/// bitmap. Harmless for a view never registered.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_view_gone(base: u64) {
    let gone = remove(&Guard::take(), base);
    if let Some(v) = gone
        && let Some(g) = Geometry::of(v.section)
    {
        // SAFETY: the mapping made in vmm_sec_view_add, no longer reachable from the table.
        unsafe { libc::munmap(v.area.cast(), g.len as usize) };
    }
}

fn with_view<R>(base: u64, f: impl FnOnce(&View, &Bitmap) -> R) -> Option<R> {
    let g = Guard::take();
    let i = find(g.slots(), base)?;
    let v = g.slots()[i];
    let geo = Geometry::of(v.section)?;
    // SAFETY: registered mappings stay until vmm_sec_view_gone, which takes the lock.
    let bm = Bitmap::open(v.section, unsafe { area(v.area, &geo) })?;
    Some(f(&v, &bm))
}

/// The committed state at `offset` (view-relative) of the view at `base` and the length of the
/// run of that state, in bytes. -1: not a registered view (ask the server); 0: invalid (the
/// server would fail: report nothing); 1: answered.
///
/// # Safety
/// The out pointers are valid.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_sec_commit_query(
    base: u64,
    offset: u64,
    committed: *mut i32,
    run: *mut u64,
) -> i32 {
    let r = with_view(base, |v, bm| {
        commit::query(bm, v.start, v.view_size, offset)
    });
    match r {
        None => -1,
        Some(None) => {
            bump(ctr::QUERY_LOCAL);
            0
        }
        Some(Some((c, n))) => {
            bump(ctr::QUERY_LOCAL);
            // SAFETY: caller contract.
            unsafe {
                *committed = c as i32;
                *run = n;
            }
            1
        }
    }
}

/// Commits `[offset, offset + size)` (view-relative) of the view at `base`. -1: not a registered
/// view (ask the server); 0: invalid (nothing changed); 1: done.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_sec_commit_note(base: u64, offset: u64, size: u64) -> i32 {
    match with_view(base, |v, bm| {
        commit::add(bm, v.start, v.view_size, offset, size)
    }) {
        None => -1,
        Some(ok) => {
            bump(ctr::COMMIT_LOCAL);
            ok as i32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn features_from_switches() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            Config::from_env(&|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes()))
        };
        let m = crate::obj::OBJ_MIRROR | crate::obj::OBJ_CACHE;
        let all = SEC_COMMIT_LOCAL
            | SEC_INFO_CACHE
            | SEC_BUILTIN_SAME
            | SEC_VIEW_QUEUE
            | SEC_NLS_LOCAL
            | SEC_HANDLE_POOL
            | SEC_IMAGE_LOCAL
            | SEC_KOBJ_LOCAL
            | SEC_KOBJ_NEG
            | SEC_DATA_LOCAL
            | SEC_RECEIVED
            | SEC_XP_MEM
            | SEC_XP_INFO
            | SEC_XP_CODE;
        assert_eq!(decide(&Config::default(), m), all);
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "xproc_code")]), m),
            all & !SEC_XP_CODE
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "xproc_mem")]), m),
            all & !(SEC_XP_MEM | SEC_XP_CODE),
            "the code word is read through the port"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "xproc_info")]), m),
            all & !SEC_XP_INFO
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "section_received")]), m),
            all & !SEC_RECEIVED
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "data_local")]), m),
            all & !SEC_DATA_LOCAL
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "kobj_negative")]), m),
            all & !SEC_KOBJ_NEG
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "kobj_local")]), m),
            all & !(SEC_KOBJ_LOCAL | SEC_KOBJ_NEG),
            "negative answers come with the catalogue"
        );
        assert_eq!(
            decide(&Config::default(), 0),
            SEC_COMMIT_LOCAL | SEC_BUILTIN_SAME | SEC_NLS_LOCAL,
            "no mirror, no kept answers or queued views"
        );
        assert_eq!(decide(&cfg(&[("VMMATE_NT_SECTION", "0")]), m), 0);
        assert_eq!(decide(&cfg(&[("VMMATE_NT", "0")]), m), 0);
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "commit_local")]), m),
            all & !SEC_COMMIT_LOCAL
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "section_info")]), m),
            all & !(SEC_INFO_CACHE
                | SEC_IMAGE_LOCAL
                | SEC_KOBJ_LOCAL
                | SEC_KOBJ_NEG
                | SEC_DATA_LOCAL
                | SEC_RECEIVED),
            "a section made in the process keeps its answer"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "builtin_same")]), m),
            all & !SEC_BUILTIN_SAME
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "image_local")]), m),
            all & !SEC_IMAGE_LOCAL
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "handle_pool")]), m),
            all & !(SEC_HANDLE_POOL
                | SEC_IMAGE_LOCAL
                | SEC_KOBJ_LOCAL
                | SEC_KOBJ_NEG
                | SEC_DATA_LOCAL),
            "no pool, no local sections"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_OFF", "view_queue")]), m),
            all & !(SEC_VIEW_QUEUE
                | SEC_HANDLE_POOL
                | SEC_IMAGE_LOCAL
                | SEC_KOBJ_LOCAL
                | SEC_KOBJ_NEG
                | SEC_DATA_LOCAL),
            "the pool and the creations ride in the view queue"
        );
        assert_eq!(
            decide(&cfg(&[("VMMATE_NT_VERIFY", "SECTION")]), m),
            all | SEC_VERIFY | SEC_IMAGE_VERIFY
        );
        assert!(server_decides(&Config::default()));
        assert!(!server_decides(&cfg(&[("VMMATE_NT_SECTION", "0")])));
        assert!(!server_decides(&cfg(&[("VMMATE_NT_OFF", "commit_bitmap")])));
        assert!(server_decides(&cfg(&[("VMMATE_NT_OFF", "commit_local")])));
    }

    #[test]
    fn view_table_insert_find_remove() {
        let g = Guard::take();
        let base0 = 0x7000_0000_0000u64;
        // colliding and non-colliding bases, then removal from the middle of probe runs
        let bases: [u64; 64] = core::array::from_fn(|i| base0 + (i as u64) * 0x10000);
        for &b in &bases {
            assert!(insert(&g, View { base: b, ..EMPTY }));
        }
        assert!(
            !insert(
                &g,
                View {
                    base: bases[3],
                    ..EMPTY
                }
            ),
            "duplicate"
        );
        for (n, &b) in bases.iter().enumerate() {
            if n % 3 == 0 {
                assert!(remove(&g, b).is_some());
            }
        }
        for (n, &b) in bases.iter().enumerate() {
            assert_eq!(find(g.slots(), b).is_some(), n % 3 != 0, "base {b:#x}");
        }
        for (n, &b) in bases.iter().enumerate() {
            if n % 3 != 0 {
                assert!(remove(&g, b).is_some());
            }
        }
        assert_eq!(*g.count(), 0);
        assert!(g.slots().iter().all(|s| s.base == 0));
    }
}
