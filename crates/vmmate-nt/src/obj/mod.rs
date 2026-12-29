// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K2: the handle table and object manager (docs/designs/k2-handles.md), family OBJ.
//!
//! - [`layout`]: the handle mirror's shared layout (`<server dir>/vmmate-handles`).
//! - [`writer`]: the wineserver side (engine patch 0065, `server/handle.c`, `request.c`):
//!   publishes every handle-table entry, applies the processes' close queues.
//! - [`mirror`]: the client's view of its own entries and its close queue.
//! - [`slots`]: the client's per-index table: descriptors keyed by handle generation (the
//!   replacement for Wine's `fd_cache`) and the CLOSING marks of queued closes.
//!
//! ntdll's C reaches it through the `vmm_nt_obj_*` / `vmm_nt_fd_*` / `vmm_nt_close*` shims
//! declared in `engine/nt/vmmate_nt.h` (vmmate-nt.md §7: Wine's own C calls `NtClose` and
//! `server_get_unix_fd` directly, so the family hooks the top of those functions; the routing
//! switches apply exactly as to table entries).
//!
//! Switches (docs/designs/k2-handles.md §3): `VMMATE_NT=0` / `VMMATE_NT_OBJ=0` (everything
//! Wine's), `VMMATE_NT_OFF=NtClose` (closes through the server), `VMMATE_NT_OFF=push_fd` (no
//! descriptor with opens), `VMMATE_NT_OFF=get_handle_fd` (Wine's cache: the whole family),
//! `VMMATE_NT_OBJ_BELL=0|1|2` (doorbell never / before this process waits or signals, the
//! default / at every queued close), `VMMATE_NT_VERIFY=OBJ`, `VMMATE_NT_OBJ_STATS=1`.

pub mod layout;
pub mod life;
pub mod local;
pub mod mirror;
pub mod pending;
pub mod procself;
pub mod slots;
pub mod token;
pub mod tokopen;
pub mod words;
pub mod writer;

use crate::family::Family;
use crate::stats;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use layout::{ACCESS_PROTECT, F_DEFER, REGION_ENTRIES};
use slots::Cached;

/// Features returned by [`vmm_nt_obj_init`] (`VMM_OBJ_*` in vmmate_nt.h).
pub const OBJ_CACHE: u32 = 1;
pub const OBJ_PUSH: u32 = 2;
pub const OBJ_CLOSE: u32 = 4;
pub const OBJ_VERIFY: u32 = 8;
pub const OBJ_MIRROR: u32 = 16;

pub const STATUS_INVALID_HANDLE: u32 = 0xc000_0008;

static FEATURES: AtomicU32 = AtomicU32::new(0);
static DECIDED: AtomicBool = AtomicBool::new(false);
static BELL: AtomicI32 = AtomicI32::new(-1);
/// 0 never ring, 1 ring before a wait or signal while closes are queued, 2 ring at each close.
static BELL_MODE: AtomicU32 = AtomicU32::new(1);
/// Closes queued since this process last rang (mode 1).
static UNRUNG: AtomicBool = AtomicBool::new(false);
/// NtClose's and NtDuplicateObject's system-call ids + 1 (0: not installed), for the counters.
static CLOSE_ID: AtomicU32 = AtomicU32::new(0);
static DUP_ID: AtomicU32 = AtomicU32::new(0);

/// Counters of this process (`VMMATE_NT_OBJ_STATS=1` prints them at exit).
pub mod ctr {
    pub const PUSH_FD: usize = 0;
    pub const PUSH_NOFD: usize = 1;
    pub const HIT: usize = 2;
    pub const MISS: usize = 3;
    pub const ADD: usize = 4;
    pub const CLOSE_QUEUED: usize = 5;
    pub const CLOSE_SERVER: usize = 6;
    pub const BELL: usize = 7;
    pub const VERIFY: usize = 8;
    pub const VDIFF: usize = 9;
    pub const SHARE: usize = 10;
    pub const QUERY: usize = 11;
    pub const N: usize = 12;
    pub const NAMES: [&str; N] = [
        "push-fd",
        "push-nofd",
        "hit",
        "miss",
        "add",
        "close-queued",
        "close-server",
        "bell",
        "verified",
        "vdiff",
        "dup-shared",
        "query",
    ];
}
static COUNTERS: [AtomicU64; ctr::N] = [const { AtomicU64::new(0) }; ctr::N];

#[inline]
pub fn count(which: usize) {
    COUNTERS[which].fetch_add(1, Ordering::Relaxed);
}

pub fn counter(which: usize) -> u64 {
    COUNTERS[which].load(Ordering::Relaxed)
}

/// Called for every system call name when a table is installed (the counters' ids).
pub fn note_name(id: u32, name: &[u8]) {
    match name {
        b"NtClose" => CLOSE_ID.store(id + 1, Ordering::Relaxed),
        b"NtDuplicateObject" => DUP_ID.store(id + 1, Ordering::Relaxed),
        _ => {}
    }
}

fn bump(id: &AtomicU32, which: usize) {
    if stats::enabled()
        && let Some(id) = id.load(Ordering::Relaxed).checked_sub(1)
    {
        stats::bump(id, which);
    }
}

#[inline]
pub fn features() -> u32 {
    FEATURES.load(Ordering::Relaxed)
}

#[inline]
pub fn decided() -> bool {
    DECIDED.load(Ordering::Acquire)
}

/// The handle index of a handle value (Wine's and NT's: the low two bits are tags).
#[inline]
/// K3's process-local sync handles (`crate::sync::HBASE` range) are never server handles: no index,
/// so they are never mirrored, cached, queued or answered here (K3 claims them first in NtClose
/// and the other hooks; they reach the server only after K3 promoted them).
pub fn index_of(handle: u32) -> Option<usize> {
    if crate::sync::is_local(handle as u64) {
        return None;
    }
    (handle >> 2).checked_sub(1).map(|i| i as usize)
}

/// The generation to key handle `index`'s cache slot with: Some(hgen) when the mirror covers the
/// index (None inside means "not a live handle"), None when it does not (no validation, as
/// Wine's cache).
#[inline]
fn mirror_gen(index: usize) -> Option<Option<u32>> {
    if features() & OBJ_MIRROR == 0 || index >= REGION_ENTRIES {
        return None;
    }
    Some(seen(index).map(|e| e.hgen))
}

/// This process's entry for `index`: the mirror's when live, or a handle this process created at
/// an index the server reserved for it whose creation is still queued (K5.4b, [`pending`]).
/// A token handle the program closed and TOK1 keeps is not seen: every fast path treats it as
/// closed, as the server does.
#[inline]
fn seen(index: usize) -> Option<layout::EntryVal> {
    seen_kept(index).filter(|e| !tokopen::hidden(index, e.hgen))
}

#[inline]
fn seen_kept(index: usize) -> Option<layout::EntryVal> {
    pending::resolve(index, mirror::entry(index)?)
}

/// K5.4b: whether `(index, hgen)` is still a queued creation of this process (its mirror entry is
/// reserved with that generation).
pub fn still_reserved(index: usize, hgen: u32) -> bool {
    mirror::entry(index)
        .is_some_and(|e| !e.live() && e.flags & layout::F_RESERVED != 0 && e.hgen == hgen)
}

/// The mirror entry of a live handle of this process that is not being closed (None: not
/// mirrored, not live, being closed, or no mirror: the caller asks Wine).
pub fn live(handle: u32) -> Option<layout::EntryVal> {
    live_in(handle, seen)
}

/// [`live`], a token handle TOK1 keeps hidden included ([`tokopen`] checks its own handles).
pub(super) fn live_kept(handle: u32) -> Option<layout::EntryVal> {
    live_in(handle, seen_kept)
}

#[inline]
fn live_in(handle: u32, seen: fn(usize) -> Option<layout::EntryVal>) -> Option<layout::EntryVal> {
    if features() & OBJ_MIRROR == 0 {
        return None;
    }
    let index = index_of(handle)?;
    if index >= REGION_ENTRIES || handle as i32 >= -6 && (handle as i32) < 0 {
        return None;
    }
    let e = seen(index)?;
    (!slots::is_closing(index, e.hgen)).then_some(e)
}

/// Result of a settled handle-mirror observation ([`live_settled`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveObs {
    /// A live handle of this process, read from a stable even seqlock publication with unchanged
    /// handle generation, not hidden and not queued for close.
    Live(layout::EntryVal),
    /// Not a live mirrored handle (mirror off, pseudo/local/out-of-range handle, stable
    /// closed/empty entry, hidden token handle, or queued close).
    None,
    /// Covered mirrored index whose seqlock read stayed transient (odd or torn publication) past
    /// the bounded settle budget, or whose handle generation changed while settling.
    Busy,
}

/// Bounded spin count for [`live_settled`] while waiting for an in-flight seqlock publication on
/// a covered handle index to finish.
const SETTLE_SPINS: u32 = 64;

/// One bounded spin-and-validate pass over `(region, index)` against `sampled_gen`. Returns
/// `None` only when every attempt observed a transient (odd or torn) seqlock read; a stable read
/// with a changed generation returns `Some(LiveObs::Busy)` without invoking any slow path.
fn settle_pass(
    v: &layout::View,
    region: usize,
    index: usize,
    sampled_gen: u32,
    spins: u32,
) -> Option<LiveObs> {
    for attempt in 0..=spins {
        if let Some(raw) = v.read_entry(region, index) {
            if raw.hgen != sampled_gen {
                return Some(LiveObs::Busy);
            }
            let Some(e) = pending::resolve(index, raw) else {
                return Some(LiveObs::None);
            };
            if tokopen::hidden(index, e.hgen) || slots::is_closing(index, e.hgen) {
                return Some(LiveObs::None);
            }
            return Some(LiveObs::Live(e));
        }
        if attempt < spins {
            core::hint::spin_loop();
        }
    }
    None
}

/// Observes a covered handle entry at `(region, index)` in `v` using `sampled_gen` as the
/// pre-sampled `E_GEN` identity witness. Retries only on transient seqlock reads (`None` from
/// [`layout::View::read_entry`]) up to `spins` times. When all attempts remain transient (not on
/// a known generation mismatch) and `on_transient` is `Some`, invokes `on_transient` once as a
/// serialization opportunity and runs one bounded reread pass under the same `sampled_gen`.
/// Returns [`LiveObs::Busy`] if the entry stays transient or changes generation from
/// `sampled_gen`. For stable entries with the same generation, preserves [`pending::resolve`],
/// [`tokopen::hidden`], and [`slots::is_closing`].
pub(crate) fn live_settled_with_gen(
    v: &layout::View,
    region: usize,
    index: usize,
    sampled_gen: u32,
    spins: u32,
    on_transient: Option<impl FnOnce()>,
) -> LiveObs {
    if region >= layout::REGIONS
        || index >= REGION_ENTRIES
        || !v.ok(layout::View::entry(region, index), layout::ENTRY_SIZE)
    {
        return LiveObs::None;
    }
    if let Some(obs) = settle_pass(v, region, index, sampled_gen, spins) {
        return obs;
    }
    if let Some(serialize) = on_transient {
        serialize();
        if let Some(obs) = settle_pass(v, region, index, sampled_gen, spins) {
            return obs;
        }
    }
    LiveObs::Busy
}

/// Samples `E_GEN` once in advance on `v` for `(region, index)` and runs
/// [`live_settled_with_gen`].
pub(crate) fn live_settled_in_view(
    v: &layout::View,
    region: usize,
    index: usize,
    spins: u32,
    on_transient: Option<impl FnOnce()>,
) -> LiveObs {
    if region >= layout::REGIONS
        || index >= REGION_ENTRIES
        || !v.ok(layout::View::entry(region, index), layout::ENTRY_SIZE)
    {
        return LiveObs::None;
    }
    let Some(gen_atom) = v.a32(layout::View::entry(region, index) + layout::E_GEN) else {
        return LiveObs::None;
    };
    let sampled_gen = gen_atom.load(Ordering::Acquire);
    live_settled_with_gen(v, region, index, sampled_gen, spins, on_transient)
}

/// Settled observation of `handle` in this process's handle mirror for callers that must
/// distinguish a transient mid-publication seqlock or generation change ([`LiveObs::Busy`]) from
/// a stable invalid or unmirrored handle ([`LiveObs::None`]). When `on_transient` is `Some`, it
/// is invoked at most once on odd/torn spin exhaustion (outside any mirror lock) before one
/// bounded reread pass under the originally sampled generation.
pub(crate) fn live_settled(handle: u32, on_transient: Option<impl FnOnce()>) -> LiveObs {
    if features() & OBJ_MIRROR == 0 {
        return LiveObs::None;
    }
    if (-6..0).contains(&(handle as i32)) {
        return LiveObs::None;
    }
    let Some(index) = index_of(handle) else {
        return LiveObs::None;
    };
    if index >= REGION_ENTRIES {
        return LiveObs::None;
    }
    let (Some(v), Some(region)) = (mirror::view(), mirror::region()) else {
        return LiveObs::None;
    };
    live_settled_in_view(&v, region, index, SETTLE_SPINS, on_transient)
}

/// Decides the features from the configuration and the server's mirror (pure; tested).
pub fn decide(cfg: &crate::config::Config, server: u32, bell_ok: bool) -> u32 {
    let on = |name: &[u8]| cfg.routes_to_rust(name, Family::Obj);
    if !on(b"get_handle_fd") {
        return 0;
    }
    let mut f = OBJ_CACHE;
    let verify = cfg.verifies(b"NtClose", Family::Obj);
    if verify {
        f |= OBJ_VERIFY;
    }
    if server != 0 {
        f |= OBJ_MIRROR;
        if server & layout::FEAT_PUSH_FD != 0 && on(b"push_fd") {
            f |= OBJ_PUSH;
        }
        // verify mode queues none of the program's closes: each is predicted, sent and compared
        // (TOK1's stale drain queues its own kept handles whatever this switch says: tokopen.rs)
        if server & layout::FEAT_CLOSE_QUEUE != 0 && on(b"NtClose") && bell_ok && !verify {
            f |= OBJ_CLOSE;
        }
    }
    f
}

fn env_is(name: &[u8], val: &[u8]) -> bool {
    // SAFETY: NUL-terminated name; ntdll reads the environment before threads change it.
    unsafe {
        let p = libc::getenv(name.as_ptr().cast());
        !p.is_null() && core::ffi::CStr::from_ptr(p).to_bytes() == val
    }
}

extern "C" fn print_stats() {
    use core::fmt::Write;
    let mut b = crate::log::Buf::<1024>::new();
    // SAFETY: plain libc call.
    let _ = write!(b, "obj pid {}:", unsafe { libc::getpid() });
    for (i, n) in ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", counter(i));
    }

    for (i, n) in token::ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", token::counter(i));
    }
    for (i, n) in tokopen::ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", tokopen::counter(i));
    }
    for (i, n) in procself::ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", procself::counter(i));
    }
    for (i, n) in life::ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", life::counter(i));
    }
    crate::log::line(format_args!("{}", crate::log::Bytes(b.as_bytes())));
    let mut f = crate::log::Buf::<1024>::new();
    // SAFETY: plain libc call.
    let _ = write!(f, "file pid {}:", unsafe { libc::getpid() });
    for (i, n) in crate::file::ctr::NAMES.iter().enumerate() {
        let _ = write!(f, " {n} {}", crate::file::counter(i));
    }
    crate::log::line(format_args!("{}", crate::log::Bytes(f.as_bytes())));
    let mut s = crate::log::Buf::<1024>::new();
    // SAFETY: plain libc call.
    let _ = write!(s, "section pid {}:", unsafe { libc::getpid() });
    for (i, n) in crate::section::ctr::NAMES.iter().enumerate() {
        let _ = write!(s, " {n} {}", crate::section::counter(i));
    }
    crate::log::line(format_args!("{}", crate::log::Bytes(s.as_bytes())));
}

// ---------------------------------------------------------------- FFI for ntdll (patch 0065)

/// Sets the process's OBJ features up: maps the handle mirror at `mirror_path` (NULL: none),
/// opens the doorbell at `bell_path`, finds the process's region by `pid`. Returns the
/// features (`VMM_OBJ_*`); 0 means Wine's paths throughout. Called once (ntdll's lazy init,
/// under `fd_cache_mutex`); later calls return the first answer.
///
/// # Safety
/// The paths are NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_obj_init(
    mirror_path: *const libc::c_char,
    bell_path: *const libc::c_char,
    server_start: u64,
    pid: u32,
) -> u32 {
    static DONE: AtomicU32 = AtomicU32::new(0);
    if DONE.swap(1, Ordering::AcqRel) != 0 {
        return features();
    }
    let cfg = crate::config();
    if !cfg.routes_to_rust(b"get_handle_fd", Family::Obj) {
        DECIDED.store(true, Ordering::Release);
        return 0;
    }
    // SAFETY: caller contract (CON3: the server's object with VMMATE_SRV_SHM=1, else the path).
    let (server, from_shm) = unsafe {
        mirror::source(
            cfg.srv_shm,
            writer::server_shm(cfg),
            mirror_path,
            server_start,
            pid,
        )
    };
    let mut bell_ok = false;
    if server & layout::FEAT_CLOSE_QUEUE != 0 && (from_shm || !bell_path.is_null()) {
        if env_is(b"VMMATE_NT_OBJ_BELL\0", b"0") {
            BELL_MODE.store(0, Ordering::Relaxed);
            bell_ok = true;
        } else {
            if env_is(b"VMMATE_NT_OBJ_BELL\0", b"2") {
                BELL_MODE.store(2, Ordering::Relaxed);
            }
            // CON3: the doorbell pipe's write end (non-blocking, close-on-exec, as the server made it)
            let fd = if from_shm {
                crate::shmobj::take(crate::shmobj::tag::BELL)
            } else {
                // SAFETY: NUL-terminated path (caller contract).
                unsafe {
                    libc::open(
                        bell_path,
                        libc::O_WRONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
                    )
                }
            };
            if fd >= 0 {
                BELL.store(fd, Ordering::Relaxed);
                bell_ok = true;
            }
        }
    }
    let f = decide(cfg, server, bell_ok);
    FEATURES.store(f, Ordering::Relaxed);
    DECIDED.store(true, Ordering::Release);
    if env_is(b"VMMATE_NT_OBJ_STATS\0", b"1") || cfg.log {
        // SAFETY: registering a plain extern "C" function.
        unsafe { libc::atexit(print_stats) };
    }
    if cfg.log {
        crate::log::line(format_args!(
            "obj: features {f:#x} (mirror {server:#x}{}, region {:?})",
            if from_shm { " shm" } else { "" },
            mirror::region()
        ));
    }
    f
}

/// The process's OBJ features (0 before init or when off).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_obj_features() -> u32 {
    features()
}

/// The generation of `handle` in the mirror (0: not mirrored or not a live handle). Read
/// before a `get_handle_fd` request and passed to [`vmm_nt_fd_add`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_handle_gen(handle: u32) -> u32 {
    match index_of(handle).and_then(mirror_gen) {
        Some(Some(g)) => g,
        _ => 0,
    }
}

/// Looks `handle` up in the local table: 0 with the descriptor and its info (the descriptor
/// stays owned by the table), STATUS_INVALID_HANDLE when nothing usable is cached (Wine's
/// "ask the server" answer), or the cached error of a handle without a descriptor.
///
/// # Safety
/// The out pointers are NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_fd_get(
    handle: u32,
    fd: *mut i32,
    ty: *mut u32,
    access: *mut u32,
    options: *mut u32,
) -> u32 {
    let Some(index) = index_of(handle) else {
        return STATUS_INVALID_HANDLE;
    };
    let hgen = match mirror_gen(index) {
        Some(None) => {
            count(ctr::MISS);
            return STATUS_INVALID_HANDLE;
        }
        Some(Some(g)) => Some(g),
        None => None,
    };
    match slots::get(index, hgen) {
        Cached::Fd(f, t, a, o) => {
            count(ctr::HIT);
            // SAFETY: caller contract.
            unsafe {
                if !fd.is_null() {
                    *fd = f;
                }
                if !ty.is_null() {
                    *ty = t;
                }
                if !access.is_null() {
                    *access = a;
                }
                if !options.is_null() {
                    *options = o;
                }
            }
            0
        }
        Cached::Err(s) => {
            count(ctr::HIT);
            s
        }
        Cached::Miss => {
            count(ctr::MISS);
            STATUS_INVALID_HANDLE
        }
    }
}

/// Caches `fd` for `handle` (generation `gen` from [`vmm_nt_handle_gen`] before the request;
/// with a mirror, 0 means the handle was not live then and nothing is cached). Returns 1 when
/// the table took the descriptor, 0 when the caller keeps it (and must close it after use).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_add(
    handle: u32,
    hgen: u32,
    fd: i32,
    ty: u32,
    access: u32,
    options: u32,
) -> i32 {
    let Some(index) = index_of(handle) else {
        return 0;
    };
    let mirrored = features() & OBJ_MIRROR != 0 && index < REGION_ENTRIES;
    if mirrored && hgen == 0 {
        return 0;
    }
    let ok = slots::add(
        index,
        if mirrored { hgen } else { 0 },
        fd,
        0,
        slots::info(ty, access, options),
    );
    if ok {
        count(ctr::ADD);
    }
    ok as i32
}

/// Caches the server's error for a handle without a descriptor (Wine caches those too).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_add_error(handle: u32, hgen: u32, status: u32) -> i32 {
    let Some(index) = index_of(handle) else {
        return 0;
    };
    let mirrored = features() & OBJ_MIRROR != 0 && index < REGION_ENTRIES;
    if mirrored && hgen == 0 {
        return 0;
    }
    slots::add(index, if mirrored { hgen } else { 0 }, -1, status, 0) as i32
}

/// K4: marks `handle`'s cached descriptor with information bits (`VMM_FD_*`: 1 this process
/// opened the object, 2 the hidden bit is known, 4 hidden, 8 no writer can exist (K5.4d), 16
/// FILE_SKIP_COMPLETION_PORT_ON_SUCCESS set through this handle (IO1)). Returns 1 when the slot holds
/// the handle's descriptor.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_mark(handle: u32, set: u32, clear: u32) -> i32 {
    let Some(index) = index_of(handle) else {
        return 0;
    };
    let hgen = match mirror_gen(index) {
        Some(None) => return 0,
        Some(Some(g)) => Some(g),
        None => None,
    };
    slots::change_flags(index, hgen, flag_bits(set), flag_bits(clear)) as i32
}

/// K4.3's census: the fd type of `handle`'s cached descriptor (0 when none is cached), without
/// counting a cache hit or miss.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_type(handle: u32) -> u32 {
    let Some(index) = index_of(handle) else {
        return 0;
    };
    let hgen = match mirror_gen(index) {
        Some(None) => return 0,
        Some(Some(g)) => Some(g),
        None => None,
    };
    match slots::get(index, hgen) {
        Cached::Fd(_, t, _, _) => t,
        _ => 0,
    }
}

/// K4: the information bits of `handle`'s cached descriptor (`VMM_FD_*`; 0 when nothing is known).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_flags(handle: u32) -> u32 {
    let Some(index) = index_of(handle) else {
        return 0;
    };
    let hgen = match mirror_gen(index) {
        Some(None) => return 0,
        Some(Some(g)) => Some(g),
        None => None,
    };
    let st = slots::info_flags(index, hgen);
    (st & slots::ST_OWN != 0) as u32
        | ((st & slots::ST_NAME != 0) as u32) << 1
        | ((st & slots::ST_HIDDEN != 0) as u32) << 2
        | ((st & slots::ST_NOWRITERS != 0) as u32) << 3
        | ((st & slots::ST_SKIPPORT != 0) as u32) << 4
}

fn flag_bits(f: u32) -> u8 {
    (if f & 1 != 0 { slots::ST_OWN } else { 0 })
        | (if f & 2 != 0 { slots::ST_NAME } else { 0 })
        | (if f & 4 != 0 { slots::ST_HIDDEN } else { 0 })
        | (if f & 8 != 0 { slots::ST_NOWRITERS } else { 0 })
        | (if f & 16 != 0 { slots::ST_SKIPPORT } else { 0 })
}

/// Takes `handle`'s cached descriptor out of the table: the caller closes it (-1: none).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_remove(handle: u32) -> i32 {
    index_of(handle).map_or(-1, slots::remove)
}

/// After `NtDuplicateObject` in this process (Wine's `fd_cache_mutex` held): the new handle
/// shares the source's cached descriptor (`dup`: the same open file description the server's
/// own descriptor would give), with the new handle's access. 1 when cached.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_fd_share(src: u32, dst: u32) -> i32 {
    let (Some(s), Some(d), Some(si), Some(di)) =
        (live(src), live(dst), index_of(src), index_of(dst))
    else {
        return 0;
    };
    if s.obj != d.obj || si == di {
        return 0;
    }
    let Cached::Fd(fd, ty, _, options) = slots::get(si, Some(s.hgen)) else {
        return 0;
    };
    // SAFETY: duplicating a descriptor the table owns.
    let new = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if new < 0 {
        return 0;
    }
    if slots::add(di, d.hgen, new, 0, slots::info(ty, d.access & 7, options)) {
        count(ctr::SHARE);
        1
    } else {
        // SAFETY: our own duplicate.
        unsafe { libc::close(new) };
        0
    }
}

/// What a close would do: 1 when it can be queued (the handle is live in the mirror, closable
/// in the queue, not protected, and not already being closed).
fn closable(index: usize) -> Option<u32> {
    if features() & (OBJ_CLOSE | OBJ_VERIFY) == 0 || index >= REGION_ENTRIES {
        return None;
    }
    let e = seen(index)?;
    (e.live()
        && e.flags & F_DEFER != 0
        && e.access & ACCESS_PROTECT == 0
        && !slots::is_closing(index, e.hgen))
    .then_some(e.hgen)
}

/// `NtClose(handle)` in process (docs/designs/k2-handles.md §2.3), called by Wine's `NtClose`
/// inside its `fd_cache_mutex` section, after the pseudo-handle and recycled-event checks.
/// Returns 1 when the close was queued (the result is STATUS_SUCCESS; `*fd` is the cached
/// descriptor for the caller to close, or -1), 0 when the caller must close through the server.
///
/// # Safety
/// `fd` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_close(handle: u32, fd: *mut i32) -> i32 {
    // SAFETY: caller contract.
    unsafe { *fd = -1 };
    if features() & OBJ_CLOSE == 0 {
        return 0;
    }
    let queued = index_of(handle).and_then(|index| {
        let hgen = closable(index)?;
        if !slots::mark_closing(index, hgen) {
            return None;
        }
        match mirror::enqueue(index, hgen) {
            Some(ring) => {
                queued_bell(ring);
                Some(slots::finish_close(index, hgen))
            }
            None => {
                slots::unmark_closing(index, hgen);
                None
            }
        }
    });
    match queued {
        Some(f) => {
            count(ctr::CLOSE_QUEUED);
            bump(&CLOSE_ID, stats::RUST);
            // K4.3-wide: which file this queued close still holds open in the server
            crate::file::open::note_queued_close(f);
            // SAFETY: caller contract.
            unsafe { *fd = f };
            1
        }
        None => {
            count(ctr::CLOSE_SERVER);
            bump(&CLOSE_ID, stats::FALLBACK);
            0
        }
    }
}

/// The doorbell step after `mirror::enqueue` queued a close (`ring`: it set the pending flag):
/// mode 2 rings at once, mode 1 leaves the ring to the next wait or signal ([`vmm_nt_obj_flush`]).
/// Every caller of `enqueue` runs it (TOK1's stale drain too): the caller that sets the pending
/// flag owes the ring, and later closes in any process rely on it.
pub(crate) fn queued_bell(ring: bool) {
    match BELL_MODE.load(Ordering::Relaxed) {
        2 if ring => ring_bell(),
        1 => UNRUNG.store(true, Ordering::Relaxed),
        _ => {}
    }
}

/// K4.3-wide: wakes the server to apply this process's queued closes now.
pub fn ring_bell_now() {
    ring_bell();
}

fn ring_bell() {
    let bell = BELL.load(Ordering::Relaxed);
    if bell >= 0 {
        count(ctr::BELL);
        // SAFETY: one byte from a static into our FIFO descriptor; a full FIFO (EAGAIN) already
        // holds a ring.
        unsafe { libc::write(bell, b"c".as_ptr().cast(), 1) };
    }
}

/// Before this thread waits or signals (ntdll's `vmm_server_flush`): if this process queued
/// closes since it last rang and the server has not applied them yet, ring the doorbell, so
/// nothing another thread could wait for in process stays behind a queued close.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_obj_flush() {
    if !UNRUNG.load(Ordering::Relaxed) || !UNRUNG.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(v) = mirror::view()
        && v.a32(layout::H_PENDING)
            .is_some_and(|p| p.load(Ordering::SeqCst) != 0)
    {
        ring_bell();
    }
}

/// Verify mode: 1 when `handle`'s close would have been queued (its predicted result is
/// STATUS_SUCCESS), so the caller compares the server's result with that.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_close_predict(handle: u32) -> i32 {
    if features() & OBJ_VERIFY == 0 {
        return 0;
    }
    index_of(handle).and_then(closable).is_some() as i32
}

/// Verify mode: records one comparison (`same` 0 = a difference, logged with `what` and the
/// two values).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_obj_verified(what: u32, same: i32, expected: u64, got: u64) {
    count(ctr::VERIFY);
    if same == 0 {
        count(ctr::VDIFF);
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            crate::log::line(format_args!(
                "verify obj {what}: expected {expected:#x}, server {got:#x}"
            ));
        }
    }
}

/// Counts a pushed descriptor message (`has_fd` 0: the object had none to send).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_obj_pushed(has_fd: i32) {
    count(if has_fd != 0 {
        ctr::PUSH_FD
    } else {
        ctr::PUSH_NOFD
    });
}

/// The obj statics are process-wide: tests that touch them hold this.
#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn set_features_for_tests(f: u32, bell: i32) {
    FEATURES.store(f, Ordering::Relaxed);
    DECIDED.store(true, Ordering::Release);
    BELL.store(bell, Ordering::Relaxed);
    BELL_MODE.store(if bell >= 0 { 2 } else { 1 }, Ordering::Relaxed);
    UNRUNG.store(false, Ordering::Relaxed);
}

#[cfg(test)]
mod tests;
