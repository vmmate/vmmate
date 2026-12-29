// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The handle mirror's writer, called by the wineserver (engine patch 0065, `server/handle.c`)
//! at every change of a handle-table entry, and the server side of the close queues
//! (docs/designs/k2-handles.md §2.1, §2.3).
//!
//! The wineserver is single-threaded, so the writer's private state needs no locking; it is kept
//! in atomics only so the statics are `Sync`. Clients write only the queue slots and the
//! pending/dirty words; the writer trusts nothing it reads back: a queue slot is applied only
//! when its `(index, hgen)` names the entry the server itself last published, live.

use super::layout::*;
use super::words::{self, W_DEBUG_SEEN, W_TOKEN_DEATHS, W_TOKEN_EPOCH, W_TOKEN_IMP};
use core::sync::atomic::{
    AtomicI32, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence,
};

static BASE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static LEN: AtomicUsize = AtomicUsize::new(0);
/// Regions in use (bit per region).
static USED: [AtomicU64; DIRTY_WORDS] = [const { AtomicU64::new(0) }; DIRTY_WORDS];
/// Next region to try (round robin, so a freed region is reused as late as possible).
static NEXT: AtomicU32 = AtomicU32::new(0);
/// Drain cursor: the dirty word being scanned, its remaining bits, the region and slot.
static CUR_WORD: AtomicUsize = AtomicUsize::new(DIRTY_WORDS);
static CUR_BITS: AtomicU64 = AtomicU64::new(0);
static CUR_REGION: AtomicI32 = AtomicI32::new(-1);
static CUR_SLOT: AtomicUsize = AtomicUsize::new(0);
/// The server's words: the values live here, private to the server, whether or not
/// the words object exists; [`publish_words`] and the two hooks below only store them into the
/// object clients read (crate::obj::words). Nothing is ever loaded back from shared memory.
/// K7b: every change a token query could see.
static TOKEN_EPOCH: AtomicU64 = AtomicU64::new(0);
/// K7b: token objects freed.
static TOKEN_DEATHS: AtomicU64 = AtomicU64::new(0);
/// K7b: threads holding an impersonation token (see [`token_features`]).
static TOKEN_IMP: AtomicU32 = AtomicU32::new(0);
/// K7c: 1 once any process was given a debug object.
static DEBUG_SEEN: AtomicU32 = AtomicU32::new(0);
/// TOK1: the server's own record of which entries are token handles a client may
/// keep (type TOKEN, access inside `tokopen::KEEPABLE`, no reserved bit): one bit per entry of
/// every region, set and cleared where the handle table publishes an entry ([`set`], [`clear`]).
/// [`vmm_ht_hidden`] honours a hidden slot only for such an entry, so the type and access it
/// decides on never come from memory a client writes. 1 MiB of zero-fill memory, touched only
/// where a process has handles.
static KEEPABLE_TOKEN: [AtomicU64; REGIONS * REGION_ENTRIES / 64] =
    [const { AtomicU64::new(0) }; REGIONS * REGION_ENTRIES / 64];
const _: () = assert!(REGION_ENTRIES.is_multiple_of(64));
/// TOK1: whether this server's own configuration has the token fast path on
/// (0 not read yet, 1 on, 2 off).
static TOKEN_FAST: AtomicU8 = AtomicU8::new(0);
/// TOK1: set before `main` by the glue in server/token.c that bumps the token epoch on
/// `token_set_sd`; only then does the mirror announce `FEAT_TOKEN_SD`.
static TOKEN_SD_HOOK: AtomicU32 = AtomicU32::new(0);

pub const MIRROR_NAME: &[u8] = b"vmmate-handles\0";
pub const MIRROR_TMP: &[u8] = b"vmmate-handles.tmp\0";
pub const BELL_NAME: &[u8] = b"vmmate-handles-bell\0";

pub(crate) fn view() -> Option<View> {
    let base = BASE.load(Ordering::Relaxed);
    (!base.is_null()).then(|| View {
        base,
        len: LEN.load(Ordering::Relaxed),
    })
}

/// Uses `v` as the mirror (tests, and `vmm_ht_init` after mapping the file).
pub fn attach(v: View) {
    LEN.store(v.len, Ordering::Relaxed);
    BASE.store(v.base, Ordering::Release);
    for w in &USED {
        w.store(0, Ordering::Relaxed);
    }
    NEXT.store(0, Ordering::Relaxed);
    CUR_WORD.store(DIRTY_WORDS, Ordering::Relaxed);
    CUR_REGION.store(-1, Ordering::Relaxed);
}

/// `features` as the header may announce them while `imp` threads impersonate: the token
/// counters (`FEAT_TOKEN_EPOCH`) are refused when any thread already impersonates. The server
/// formats its mirror at startup, before any client exists, so this never happens; a re-format
/// after impersonation began keeps token caching off.
pub fn token_features(features: u32, imp: u32) -> u32 {
    if imp != 0 {
        features & !FEAT_TOKEN_EPOCH
    } else {
        features
    }
}

/// Writes the header (magic last).
pub fn format(v: &View, server_start: u64, pid: u32, features: u32) {
    let imp = TOKEN_IMP.load(Ordering::Relaxed);
    debug_assert!(
        imp == 0 || features & FEAT_TOKEN_EPOCH == 0,
        "handle mirror formatted with token counters while {imp} threads impersonate"
    );
    let features = token_features(features, imp);
    let (Some(ver), Some(feat), Some(total), Some(start), Some(writer), Some(magic)) = (
        v.a32(H_VERSION),
        v.a32(H_FEATURES),
        v.a64(H_TOTAL),
        v.a64(H_SERVER_START),
        v.a32(H_WRITER_PID),
        v.a64(H_MAGIC),
    ) else {
        return;
    };
    ver.store(VERSION, Ordering::Relaxed);
    feat.store(features, Ordering::Relaxed);
    total.store(v.len as u64, Ordering::Relaxed);
    start.store(server_start, Ordering::Relaxed);
    writer.store(pid, Ordering::Relaxed);
    magic.store(MAGIC, Ordering::Release);
}

fn stat(v: &View, which: usize, n: u64) {
    if let Some(a) = v.a64(H_STATS + which * 8) {
        a.fetch_add(n, Ordering::Relaxed);
    }
}

fn dir_find(v: &View, pid: u32) -> Option<usize> {
    let mut i = hash_u32(pid, DIR_BITS);
    for _ in 0..DIR_SLOTS {
        let p = v.a32(View::dir_slot(i) + D_PID)?.load(Ordering::Relaxed);
        if p == pid {
            return Some(i);
        }
        if p == PID_EMPTY {
            return None;
        }
        i = (i + 1) & (DIR_SLOTS - 1);
    }
    None
}

fn dir_insert(v: &View, pid: u32, region: u32) -> bool {
    if let Some(i) = dir_find(v, pid) {
        // a stale slot of a reused pid: point it at the new region
        if let Some(r) = v.a32(View::dir_slot(i) + D_REGION) {
            r.store(region, Ordering::Release);
        }
        return true;
    }
    let mut i = hash_u32(pid, DIR_BITS);
    for _ in 0..DIR_SLOTS {
        let d = View::dir_slot(i);
        let (Some(p), Some(r)) = (v.a32(d + D_PID), v.a32(d + D_REGION)) else {
            return false;
        };
        let cur = p.load(Ordering::Relaxed);
        if cur == PID_EMPTY || cur == PID_TOMB {
            r.store(region, Ordering::Relaxed);
            p.store(pid, Ordering::Release);
            return true;
        }
        i = (i + 1) & (DIR_SLOTS - 1);
    }
    false
}

/// Empties a region's close queue and TOK1 hidden slots, then names its owner.
fn clear_queue(v: &View, region: usize, owner: u32) {
    let q = View::queue(region);
    for s in 1..=QUEUE_SLOTS {
        if let Some(a) = v.a64(q + s * 8) {
            a.store(0, Ordering::Relaxed);
        }
    }
    for s in 0..HIDDEN_SLOTS {
        if let Some(a) = v.a64(View::hidden(region, s)) {
            a.store(0, Ordering::Relaxed);
        }
    }
    if let Some(a) = v.a64(q) {
        a.store(owner as u64, Ordering::Release);
    }
}

/// A new process table: its region (or None: the process runs without a mirror).
pub fn proc_new(pid: u32) -> Option<usize> {
    let v = view()?;
    if pid == PID_EMPTY || pid == PID_TOMB {
        return None;
    }
    let start = NEXT.load(Ordering::Relaxed) as usize % REGIONS;
    for k in 0..REGIONS {
        let r = (start + k) % REGIONS;
        let (w, bit) = (r / 64, 1u64 << (r % 64));
        if USED[w].load(Ordering::Relaxed) & bit != 0 {
            continue;
        }
        USED[w].fetch_or(bit, Ordering::Relaxed);
        NEXT.store(((r + 1) % REGIONS) as u32, Ordering::Relaxed);
        for k in &KEEPABLE_TOKEN[r * (REGION_ENTRIES / 64)..(r + 1) * (REGION_ENTRIES / 64)] {
            k.store(0, Ordering::Relaxed);
        }
        clear_queue(&v, r, pid);
        super::life::prio_class_clear_in(&v, r);
        if !dir_insert(&v, pid, r as u32) {
            USED[w].fetch_and(!bit, Ordering::Relaxed);
            clear_queue(&v, r, 0);
            return None;
        }
        return Some(r);
    }
    None
}

/// A process table is gone: its entries were cleared by the caller (`clear` per live entry).
pub fn proc_gone(region: usize, pid: u32) {
    let Some(v) = view() else { return };
    if region >= REGIONS {
        return;
    }
    if let Some(i) = dir_find(&v, pid)
        && let (Some(p), Some(r)) = (
            v.a32(View::dir_slot(i) + D_PID),
            v.a32(View::dir_slot(i) + D_REGION),
        )
        && r.load(Ordering::Relaxed) as usize == region
    {
        p.store(PID_TOMB, Ordering::Release);
    }
    clear_queue(&v, region, 0);
    if CUR_REGION.load(Ordering::Relaxed) == region as i32 {
        CUR_REGION.store(-1, Ordering::Relaxed);
    }
    USED[region / 64].fetch_and(!(1u64 << (region % 64)), Ordering::Relaxed);
}

/// Publishes entry `index` of `region`: `new_handle` when the index was just allocated (a new
/// generation), else an in-place change of a live handle (access, attributes, closability).
pub fn set(
    region: usize,
    index: usize,
    access: u32,
    obj: u64,
    ty: u8,
    flags: u8,
    new_handle: bool,
) {
    note_keepable(
        region,
        index,
        ty == ty::TOKEN && access & !super::tokopen::KEEPABLE == 0,
    );
    if let Some(v) = view() {
        v.write_entry(
            region,
            index,
            access,
            word_b(obj, ty, flags | F_LIVE),
            new_handle,
        );
    }
}

/// Clears entry `index` of `region` (closed; the generation stays).
pub fn clear(region: usize, index: usize) {
    note_keepable(region, index, false);
    if let Some(v) = view() {
        v.write_entry(region, index, 0, 0, false);
    }
}

/// K5.4b: reserves entry `index` of `region` for a handle the process will create itself: a new
/// generation, not live, `F_RESERVED`. Returns the generation (the handle's once the server
/// places the object there with [`set`] and `new_handle` false), or None.
pub fn reserve(region: usize, index: usize) -> Option<u32> {
    note_keepable(region, index, false);
    view()?.write_entry(region, index, 0, word_b(0, ty::SECTION, F_RESERVED), true)
}

/// Records whether entry `index` of `region` is a token handle a client may keep
/// ([`KEEPABLE_TOKEN`]).
fn note_keepable(region: usize, index: usize, keepable: bool) {
    if region >= REGIONS || index >= REGION_ENTRIES {
        return;
    }
    let n = region * REGION_ENTRIES + index;
    let (w, bit) = (&KEEPABLE_TOKEN[n / 64], 1u64 << (n % 64));
    // one writer (the single-threaded server): a plain read avoids dirtying a page for nothing
    let cur = w.load(Ordering::Relaxed);
    let new = if keepable { cur | bit } else { cur & !bit };
    if new != cur {
        w.store(new, Ordering::Relaxed);
    }
}

fn keepable_token(region: usize, index: usize) -> bool {
    if region >= REGIONS || index >= REGION_ENTRIES {
        return false;
    }
    let n = region * REGION_ENTRIES + index;
    KEEPABLE_TOKEN[n / 64].load(Ordering::Relaxed) & (1 << (n % 64)) != 0
}

/// Whether this server's own configuration has the token fast path on (the decision its clients
/// make from the same switches, crate::obj::tokopen `decide`), read once.
fn token_fast() -> bool {
    match TOKEN_FAST.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = super::tokopen::decide(crate::config()) & super::tokopen::F_ON != 0;
            TOKEN_FAST.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Tests: the server's token switch (None: read the configuration again).
#[cfg(test)]
pub fn set_token_fast_for_tests(on: Option<bool>) {
    TOKEN_FAST.store(
        match on {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Ordering::Relaxed,
    );
}

/// The features this server announces (the file mirror and the object mirror alike):
/// the token and debug words only when the words object exists (crate::obj::words), TOK1's
/// `FEAT_TOKEN_SD` only with the `token_set_sd` glue and the token fast path on in this server
/// (its `get_handle` then honours the hidden slots), the close queue only with a doorbell.
pub(crate) fn server_features(bell: bool) -> u32 {
    let mut f = FEAT_PUSH_FD | FEAT_LIFE | FEAT_START;
    if bell {
        f |= FEAT_CLOSE_QUEUE;
    }
    if words::server_view().is_some() {
        f |= FEAT_TOKEN_EPOCH | FEAT_DEBUG_SEEN;
        if TOKEN_SD_HOOK.load(Ordering::Relaxed) != 0 && token_fast() {
            f |= FEAT_TOKEN_SD;
        }
    }
    f
}

/// The server's one line on its stderr (the engine log) when it has no words object: written
/// whatever the logging switches say, because nothing else in the server shows it.
fn words_lost() {
    WORDS_LOST.fetch_add(1, Ordering::Relaxed);
    crate::log::line(format_args!(
        "wineserver: the server words object could not be made; token queries, token opens and debug-port queries are answered by the server (K7b, K7c and TOK1 off)"
    ));
}

/// Times [`words_lost`] wrote its line (tests).
static WORDS_LOST: AtomicU32 = AtomicU32::new(0);

#[cfg(test)]
pub fn words_lost_for_tests() -> u32 {
    WORDS_LOST.load(Ordering::Relaxed)
}

/// Stores the server's private words into the words object (after it is made or attached).
pub fn publish_words() {
    let Some(w) = words::server_view() else {
        return;
    };
    if let (Some(e), Some(d), Some(i), Some(s)) = (
        w.a64(W_TOKEN_EPOCH),
        w.a64(W_TOKEN_DEATHS),
        w.a32(W_TOKEN_IMP),
        w.a32(W_DEBUG_SEEN),
    ) {
        s.store(DEBUG_SEEN.load(Ordering::Relaxed), Ordering::Release);
        i.store(TOKEN_IMP.load(Ordering::Relaxed), Ordering::Release);
        d.store(TOKEN_DEATHS.load(Ordering::Relaxed), Ordering::Release);
        e.store(TOKEN_EPOCH.load(Ordering::Relaxed), Ordering::Release);
    }
}

/// Tests: the token counters of a fresh server (the impersonation count and the debug word stay,
/// as a test left them).
#[cfg(test)]
pub fn reset_token_counters_for_tests() {
    TOKEN_EPOCH.store(0, Ordering::Relaxed);
    TOKEN_DEATHS.store(0, Ordering::Relaxed);
}

/// Starts a drain pass: true when a client may have queued closes since the last pass. The
/// pending flag is cleared before the dirty bits are read (a client sets its bit, then the flag).
pub fn drain_begin() -> bool {
    let Some(v) = view() else { return false };
    let Some(p) = v.a32(H_PENDING) else {
        return false;
    };
    if p.load(Ordering::Relaxed) == 0 {
        return false;
    }
    p.store(0, Ordering::Relaxed);
    fence(Ordering::SeqCst);
    CUR_WORD.store(0, Ordering::Relaxed);
    CUR_BITS.store(0, Ordering::Relaxed);
    CUR_REGION.store(-1, Ordering::Relaxed);
    stat(&v, STAT_DRAINS, 1);
    true
}

/// The next queued close of this pass whose `(index, hgen)` is still the live entry, as
/// (region, index); None when the pass is done.
pub fn take() -> Option<(usize, usize)> {
    let v = view()?;
    loop {
        let r = CUR_REGION.load(Ordering::Relaxed);
        if r >= 0 {
            let r = r as usize;
            let q = View::queue(r);
            let mut s = CUR_SLOT.load(Ordering::Relaxed);
            while s <= QUEUE_SLOTS {
                let slot = v.a64(q + s * 8)?.swap(0, Ordering::Acquire);
                s += 1;
                if slot == 0 {
                    continue;
                }
                CUR_SLOT.store(s, Ordering::Relaxed);
                let index = (slot >> 32) as usize;
                let hgen = slot as u32;
                if index == 0 || index > REGION_ENTRIES {
                    stat(&v, STAT_STALE, 1);
                    continue;
                }
                match v.read_entry(r, index - 1) {
                    // closability itself is the server's call (protect flag, the object's
                    // close_handle); a DEFER cleared after the client queued it must not leak.
                    // A reserved entry of that generation is a handle the process created
                    // itself whose creation (queued before this close) the caller applies first
                    // (K5.4b).
                    Some(e) if (e.live() || e.flags & F_RESERVED != 0) && e.hgen == hgen => {
                        stat(&v, STAT_CLOSED, 1);
                        return Some((r, index - 1));
                    }
                    _ => stat(&v, STAT_STALE, 1),
                }
            }
            CUR_REGION.store(-1, Ordering::Relaxed);
        }
        // the next dirty region
        let mut bits = CUR_BITS.load(Ordering::Relaxed);
        let mut w = CUR_WORD.load(Ordering::Relaxed);
        while bits == 0 {
            if w >= DIRTY_WORDS {
                CUR_WORD.store(w, Ordering::Relaxed);
                return None;
            }
            bits = v.a64(H_DIRTY + w * 8)?.swap(0, Ordering::Acquire);
            w += 1;
            if bits != 0 {
                break;
            }
        }
        let b = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        CUR_BITS.store(bits, Ordering::Relaxed);
        CUR_WORD.store(w, Ordering::Relaxed);
        let region = (w - 1) * 64 + b;
        if USED[region / 64].load(Ordering::Relaxed) & (1 << (region % 64)) != 0 {
            CUR_REGION.store(region as i32, Ordering::Relaxed);
            CUR_SLOT.store(1, Ordering::Relaxed);
        }
    }
}

/// Counts a doorbell wake-up (informational).
pub fn note_bell() {
    if let Some(v) = view() {
        stat(&v, STAT_BELLS, 1);
    }
}

/// Counts a refresh of entries after a disposition or pending unlink change.
pub fn note_refresh(n: u64) {
    if let Some(v) = view() {
        stat(&v, STAT_REFRESH, n);
    }
}

// ---------------------------------------------------------------- FFI (server/handle.c, request.c)

fn getenv_is_zero(name: &[u8]) -> bool {
    // SAFETY: NUL-terminated name; the environment is not changed concurrently in the server.
    unsafe {
        let p = libc::getenv(name.as_ptr().cast());
        !p.is_null() && core::ffi::CStr::from_ptr(p).to_bytes() == b"0"
    }
}

/// Creates `<server dir>/vmmate-handles` (sparse, 0600, renamed into place with the magic
/// written last) and the doorbell FIFO, and maps the mirror. Returns the FIFO's read
/// descriptor (non-blocking; the server polls it), or -1 when the mirror is off
/// (`VMMATE_HANDLEMIRROR=0`) or anything failed (clients then fall back).
///
/// # Safety
/// `dir_fd` is the server directory's descriptor. Called once, at server start.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ht_init(dir_fd: i32, server_start: u64) -> i32 {
    if getenv_is_zero(b"VMMATE_HANDLEMIRROR\0") {
        return -1;
    }
    // The words object first (the features depend on it), whatever VMMATE_SRV_SHM says
    if words::server_init(server_start) {
        publish_words();
    } else {
        // never silent: K7b's token cache, K7c's debug-port answer and TOK1 go
        // off with the object, and a client only shows it as `words 0` in its census
        words_lost();
    }
    if process_server_shm() {
        // SAFETY: the caller's directory descriptor.
        return unsafe { init_shm(dir_fd, server_start) };
    }
    // SAFETY: the caller's directory descriptor.
    unsafe { init_files(dir_fd, server_start) }
}

/// The mirror file and the doorbell FIFO ([`vmm_ht_init`] without the switch, and [`init_shm`]'s
/// fallback).
///
/// # Safety
/// As [`vmm_ht_init`].
unsafe fn init_files(dir_fd: i32, server_start: u64) -> i32 {
    // SAFETY: plain libc calls on NUL-terminated names relative to the caller's directory.
    unsafe {
        libc::unlinkat(dir_fd, MIRROR_TMP.as_ptr().cast(), 0);
        let fd = libc::openat(
            dir_fd,
            MIRROR_TMP.as_ptr().cast(),
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600,
        );
        if fd < 0 {
            return -1;
        }
        if libc::ftruncate(fd, TOTAL_SIZE as libc::off_t) != 0 {
            libc::close(fd);
            libc::unlinkat(dir_fd, MIRROR_TMP.as_ptr().cast(), 0);
            return -1;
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
            libc::unlinkat(dir_fd, MIRROR_TMP.as_ptr().cast(), 0);
            return -1;
        }
        libc::unlinkat(dir_fd, BELL_NAME.as_ptr().cast(), 0);
        let bell = if libc::mkfifoat(dir_fd, BELL_NAME.as_ptr().cast(), 0o600) == 0 {
            // O_RDWR keeps a writer open, so the FIFO never reports end of file
            libc::openat(
                dir_fd,
                BELL_NAME.as_ptr().cast(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        } else {
            -1
        };
        let v = View {
            base: p.cast(),
            len: TOTAL_SIZE,
        };
        attach(v);
        let features = server_features(bell >= 0);
        format(&v, server_start, libc::getpid() as u32, features);
        if libc::renameat(
            dir_fd,
            MIRROR_TMP.as_ptr().cast(),
            dir_fd,
            MIRROR_NAME.as_ptr().cast(),
        ) != 0
        {
            BASE.store(core::ptr::null_mut(), Ordering::Release);
            libc::munmap(p, TOTAL_SIZE);
            libc::unlinkat(dir_fd, MIRROR_TMP.as_ptr().cast(), 0);
            if bell >= 0 {
                libc::close(bell);
            }
            return -1;
        }
        bell
    }
}

/// CON3 (docs/designs/con3-srv-shm.md): the wineserver makes the mirror and its doorbell as
/// objects it hands out (`VMMATE_SRV_SHM=1`; kill `VMMATE_NT_OFF=srv_shm_handles`, read here only:
/// a client takes whatever the server made).
pub fn server_shm(c: &crate::config::Config) -> bool {
    c.srv_shm && c.routes_to_rust(b"srv_shm_handles", crate::family::Family::Obj)
}

/// Tests: [`vmm_ht_init`]'s CON3 switch (0: this process's configuration, 1 on, 2 off), so a test
/// states the mode it runs in instead of inheriting the test process's `VMMATE_SRV_SHM`.
#[cfg(test)]
static SRV_SHM_FOR_TESTS: AtomicU8 = AtomicU8::new(0);

/// Tests: [`vmm_ht_init`]'s CON3 switch `on` until the returned guard drops (then this process's
/// configuration again, also when the test panics).
#[cfg(test)]
#[must_use]
pub fn set_srv_shm_for_tests(on: bool) -> SrvShmForTests {
    SRV_SHM_FOR_TESTS.store(if on { 1 } else { 2 }, Ordering::Relaxed);
    SrvShmForTests
}

/// [`set_srv_shm_for_tests`]'s guard: [`vmm_ht_init`] follows the configuration again.
#[cfg(test)]
pub struct SrvShmForTests;

#[cfg(test)]
impl Drop for SrvShmForTests {
    fn drop(&mut self) {
        SRV_SHM_FOR_TESTS.store(0, Ordering::Relaxed);
    }
}

/// [`server_shm`] of this process's configuration (tests: [`set_srv_shm_for_tests`] first).
fn process_server_shm() -> bool {
    #[cfg(test)]
    match SRV_SHM_FOR_TESTS.load(Ordering::Relaxed) {
        1 => return true,
        2 => return false,
        _ => {}
    }
    server_shm(crate::config())
}

/// CON3: the mirror as an unresizable object (tag 3) and the doorbell as a pipe whose write end
/// clients get (tag 5); no file in the server directory (a previous server's are removed).
/// Returns the pipe's read end, as [`vmm_ht_init`] returns the FIFO's. When the object or the pipe
/// cannot be made, today's files instead ([`init_files`]), before any client can ask: nothing
/// published then always means the server made the files.
///
/// # Safety
/// `dir_fd` is the server directory's descriptor. Called once, at server start.
pub(crate) unsafe fn init_shm(dir_fd: i32, server_start: u64) -> i32 {
    use crate::shmobj;
    // SAFETY: plain libc calls on NUL-terminated names relative to the caller's directory.
    unsafe {
        for name in [MIRROR_NAME, MIRROR_TMP, BELL_NAME] {
            libc::unlinkat(dir_fd, name.as_ptr().cast(), 0);
        }
    }
    let Some((bell, bell_w)) = shmobj::bell_pipe() else {
        // SAFETY: the caller's directory descriptor.
        return unsafe { init_files(dir_fd, server_start) };
    };
    let Some(obj) = shmobj::create(TOTAL_SIZE, false) else {
        // SAFETY: the pipe this function made; the caller's directory descriptor.
        unsafe {
            libc::close(bell);
            libc::close(bell_w);
            return init_files(dir_fd, server_start);
        }
    };
    let v = View {
        base: obj.base,
        len: TOTAL_SIZE,
    };
    attach(v);
    // SAFETY: plain libc call.
    format(
        &v,
        server_start,
        unsafe { libc::getpid() } as u32,
        server_features(true),
    );
    shmobj::publish(shmobj::tag::HANDLES, obj.fd);
    shmobj::publish(shmobj::tag::BELL, bell_w);
    bell
}

/// Removes the mirror and the doorbell (server exit).
///
/// # Safety
/// `dir_fd` is the server directory's descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ht_remove(dir_fd: i32) {
    // SAFETY: plain libc calls.
    unsafe {
        libc::unlinkat(dir_fd, MIRROR_NAME.as_ptr().cast(), 0);
        libc::unlinkat(dir_fd, BELL_NAME.as_ptr().cast(), 0);
    }
}

/// K7b: a change token queries could see (`death` 0: bumps the token epoch), or a token freed
/// (`death` 1: bumps the deaths); `imp_delta` adds to the impersonating-thread count
/// (wrapping: a count that went wrong stays non-zero, which only turns the `-6` answers off).
///
/// The counts are the server's own (kept without a words object too) and are only stored into
/// the object clients read: the impersonation count first, then the epoch, so a
/// client that sees the old epoch around its reads saw a count no older than that epoch's.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_token_changed(imp_delta: i32, death: i32) {
    let delta = imp_delta as u32;
    let imp = TOKEN_IMP
        .fetch_add(delta, Ordering::Relaxed)
        .wrapping_add(delta);
    let (ctr, off) = if death != 0 {
        (&TOKEN_DEATHS, W_TOKEN_DEATHS)
    } else {
        (&TOKEN_EPOCH, W_TOKEN_EPOCH)
    };
    let n = ctr.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let Some(w) = words::server_view() else {
        return;
    };
    if imp_delta != 0
        && let Some(a) = w.a32(W_TOKEN_IMP)
    {
        a.store(imp, Ordering::Release);
    }
    if let Some(a) = w.a64(off) {
        a.store(n, Ordering::Release);
    }
}

/// TOK1: this wineserver bumps the token epoch when a token's security descriptor changes (its
/// `token_set_sd` glue calls [`vmm_ht_token_changed`]); called from that glue's constructor,
/// before the mirror is formatted, so the mirror announces `FEAT_TOKEN_SD`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_token_sd_hooked() {
    TOKEN_SD_HOOK.store(1, Ordering::Relaxed);
}

#[cfg(test)]
pub fn token_sd_hooked_for_tests() -> u32 {
    TOKEN_SD_HOOK.load(Ordering::Relaxed)
}

/// K7c: a process is about to be given a debug object (`process->debug_obj`): sets the sticky
/// debug word, before the assignment, so no client answers `ProcessDebugPort` locally from then
/// on (crate::obj::procself).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_debug_seen() {
    DEBUG_SEEN.store(1, Ordering::Relaxed);
    if let Some(w) = words::server_view()
        && let Some(a) = w.a32(W_DEBUG_SEEN)
    {
        a.store(1, Ordering::Release);
    }
}

/// TOK1, the server's `get_handle`: 1 when handle `index` of `region` is a token
/// handle its process closed and keeps (a hidden slot names this allocation: the index and the
/// entry's generation now, entry live), so every request on it fails as on a closed handle.
/// `closing_ok` 1 (a close from the owning process or its queue): a slot marked
/// [`HIDDEN_CLOSING`] lets that close through, nothing else.
///
/// The slots are client memory, so the server decides on its own state first
/// (docs/designs/tok1-token-open.md section 9): nothing is hidden when this server's
/// configuration has the token fast path off, and only an entry its own record
/// ([`KEEPABLE_TOKEN`]) knows as a token handle with access inside `tokopen::KEEPABLE` can be
/// hidden. Every other handle costs one private load here and no shared read. What is read from
/// the slot is bounded: it must name this index, and its generation must be the entry's.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_hidden(region: i32, index: u32, closing_ok: i32) -> i32 {
    let (r, i) = (region as usize, index as usize);
    if region < 0 || !keepable_token(r, i) || !token_fast() {
        return 0;
    }
    let Some(v) = view() else { return 0 };
    for s in 0..HIDDEN_SLOTS {
        let Some(w) = v.a64(View::hidden(r, s)).map(|a| a.load(Ordering::Acquire)) else {
            return 0;
        };
        if w == 0 || (w & !HIDDEN_CLOSING) >> 32 != i as u64 + 1 {
            continue;
        }
        if !v
            .read_entry(r, i)
            .is_some_and(|e| e.live() && e.hgen == w as u32)
        {
            continue;
        }
        return (closing_ok == 0 || w & HIDDEN_CLOSING == 0) as i32;
    }
    0
}

/// 1 when the mirror is mapped.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_active() -> i32 {
    view().is_some() as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_proc_new(pid: u32) -> i32 {
    proc_new(pid).map_or(-1, |r| r as i32)
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_proc_gone(region: i32, pid: u32) {
    if region >= 0 {
        proc_gone(region as usize, pid);
    }
}

/// Publishes a handle-table entry; `new_handle` 1 when the index was just allocated.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_set(
    region: i32,
    index: u32,
    access: u32,
    obj: u64,
    ty: u32,
    flags: u32,
    new_handle: i32,
) {
    if region >= 0 {
        set(
            region as usize,
            index as usize,
            access,
            obj,
            ty as u8,
            flags as u8,
            new_handle != 0,
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_clear(region: i32, index: u32) {
    if region >= 0 {
        clear(region as usize, index as usize);
    }
}

/// K5.4b: reserves `index` of `region` (see [`reserve`]); the generation, 0 on failure.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_reserve(region: i32, index: u32) -> u32 {
    if region < 0 {
        return 0;
    }
    reserve(region as usize, index as usize).unwrap_or(0)
}

/// The generation entry `index` of `region` is reserved with (0: not reserved): a queued creation
/// must name exactly that one.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_reserved_gen(region: i32, index: u32) -> u32 {
    if region < 0 || index as usize >= REGION_ENTRIES {
        return 0;
    }
    match view().and_then(|v| v.read_entry(region as usize, index as usize)) {
        Some(e) if !e.live() && e.flags & F_RESERVED != 0 => e.hgen,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_drain_begin() -> i32 {
    drain_begin() as i32
}

/// # Safety
/// Both pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_ht_take(region: *mut i32, index: *mut u32) -> i32 {
    match take() {
        Some((r, i)) => {
            // SAFETY: caller contract.
            unsafe {
                *region = r as i32;
                *index = i as u32;
            }
            1
        }
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_note_bell() {
    note_bell();
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_ht_note_refresh(n: u32) {
    note_refresh(n as u64);
}
