// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! C ABI of the user mirror (engine/server/vmmate_server.h, checked by scripts/check-ffi.py).
//! `vmm_userm_*`: the writer, called by the wineserver (patch 0049: `server/window.c`,
//! `server/hook.c`, `server/atom.c`, `server/user.c`, `server/thread.c`). `vmm_userfast_*`:
//! the reader, called by ntdll's `wine_server_call` (patch 0049, `dlls/ntdll/unix/server.c`).
//! Booleans are `i32`.

use crate::layout::View;
use crate::user::{
    C_PARENT, KIND_ATOMS, KIND_CARET, KIND_CHILDREN, KIND_HOOKS, KIND_PROPS, KIND_UPDATE, KIND_WIN,
    NB_HOOKS, P_HANDLE, RW_SIZE, TOTAL_SIZE, U_HANDLE, W_HANDLE, handle_index, key_of,
};
use crate::user_reader::overlay::{
    OP_PREDICT_CARET, OP_PREDICT_INFO, OP_PREDICT_INIT, OP_PREDICT_REDRAW, OP_PREDICT_SWP,
    OP_PREDICT_UPDATE, OVERLAY_SIZE,
};
use crate::user_reader::{
    OP_FIND_ATOM, OP_GET_PROP, OP_GET_PROPS, OP_HOOK_INFO, OP_HOOK_START, OP_VIS_REGION,
    OP_WIN_INFO, OP_WIN_LIST, OP_WIN_REGION, OP_WIN_TREE, Reader, UserCall,
};
use crate::user_writer::{AtomIn, HookIn, PropIn, WinIn, Writer};
use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

struct Cell<T>(UnsafeCell<Option<T>>);
// SAFETY: WRITER is used only by the wineserver's request thread; READER is written once
// (guarded by READER_STATE) before it is published and only read afterwards.
unsafe impl<T> Sync for Cell<T> {}

static WRITER: Cell<Writer> = Cell(UnsafeCell::new(None));

fn writer() -> Option<&'static mut Writer> {
    // SAFETY: single writer thread (see Cell).
    unsafe { (*WRITER.0.get()).as_mut() }
}

/// Create `path` (`len` bytes, zeroed) and map it shared read-write, or null.
unsafe fn create_map(path: *const libc::c_char, len: usize) -> *mut u8 {
    // SAFETY: plain file creation and mmap of a descriptor we own.
    unsafe {
        libc::unlink(path);
        let fd = libc::open(
            path,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        );
        if fd < 0 {
            return core::ptr::null_mut();
        }
        let mut p = libc::MAP_FAILED;
        if libc::ftruncate(fd, len as libc::off_t) == 0 {
            p = libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            );
        }
        libc::close(fd);
        if p == libc::MAP_FAILED {
            libc::unlink(path);
            return core::ptr::null_mut();
        }
        p.cast()
    }
}

/// Create the mirror at `path` and the threads' read-write slots at `rw_path` (replacing
/// stale ones) and start writing them. `casemap`: the server's lower-case table
/// (`casemap_len` u16 entries). 1 on success.
///
/// # Safety
/// `path` and `rw_path` are NUL-terminated paths; `casemap` points to `casemap_len` u16s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_create(
    path: *const libc::c_char,
    rw_path: *const libc::c_char,
    server_start: i64,
    casemap: *const c_void,
    casemap_len: u32,
) -> i32 {
    if path.is_null() || rw_path.is_null() || casemap.is_null() || writer().is_some() {
        return 0;
    }
    // CON4: the objects, else (they cannot be made) today's files before any client asks: a client
    // with the switch never opens the paths, so only switch-off clients can use them
    if crate::shmobj::family_on(crate::shmobj::Family::User)
        // SAFETY: per this function's contract.
        && unsafe { userm_create_shm(path, rw_path, server_start, casemap, casemap_len) } == 1
    {
        return 1;
    }
    // SAFETY: per this function's contract.
    unsafe {
        let base = create_map(path, TOTAL_SIZE);
        if base.is_null() {
            return 0;
        }
        let rw = create_map(rw_path, RW_SIZE);
        if rw.is_null() {
            libc::munmap(base.cast(), TOTAL_SIZE);
            libc::unlink(path);
            return 0;
        }
        let map16 = core::slice::from_raw_parts(casemap as *const u16, casemap_len as usize);
        match Writer::init(
            base,
            TOTAL_SIZE,
            rw,
            RW_SIZE,
            server_start,
            map16,
            libc::getpid() as u32,
        ) {
            Some(w) => {
                *WRITER.0.get() = Some(w);
                1
            }
            None => {
                libc::munmap(base.cast(), TOTAL_SIZE);
                libc::munmap(rw.cast(), RW_SIZE);
                libc::unlink(path);
                libc::unlink(rw_path);
                0
            }
        }
    }
}

/// CON4 (`VMMATE_SRV_SHM=1`): the mirror as an object read-only for clients (tag 8) and the
/// slots as a read-write one (tag 9) instead of files; `path` and `rw_path`, a previous server's
/// files, are removed. 1 on success.
///
/// # Safety
/// As [`vmm_userm_create`].
unsafe fn userm_create_shm(
    path: *const libc::c_char,
    rw_path: *const libc::c_char,
    server_start: i64,
    casemap: *const c_void,
    casemap_len: u32,
) -> i32 {
    use crate::shmobj;
    let Some(m) = shmobj::create(shmobj::round_up(TOTAL_SIZE), true) else {
        return 0;
    };
    // SAFETY: per this function's contract; m and s are fresh zeroed mappings of their lengths.
    unsafe {
        let drop = |o: &shmobj::Obj| {
            libc::munmap(o.base.cast(), o.len);
            libc::close(o.fd);
        };
        let Some(s) = shmobj::create(shmobj::round_up(RW_SIZE), false) else {
            drop(&m);
            return 0;
        };
        let map16 = core::slice::from_raw_parts(casemap as *const u16, casemap_len as usize);
        match Writer::init(
            m.base,
            TOTAL_SIZE,
            s.base,
            RW_SIZE,
            server_start,
            map16,
            libc::getpid() as u32,
        ) {
            Some(w) => {
                *WRITER.0.get() = Some(w);
                shmobj::publish(shmobj::tag::USER, m.fd);
                shmobj::publish(shmobj::tag::USER_RW, s.fd);
                libc::unlink(path);
                libc::unlink(rw_path);
                1
            }
            None => {
                drop(&m);
                drop(&s);
                0
            }
        }
    }
}

/// Tests: forget the writer (its mappings stay).
#[cfg(test)]
pub(crate) fn reset_writer_for_tests() {
    // SAFETY: tests serialise on srvshm's lock; nothing else uses the writer then.
    unsafe { *WRITER.0.get() = None };
}

/// Is the writer active?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_active() -> i32 {
    writer().is_some() as i32
}

/// Announce what this server supports to its clients (FEAT_*, user.rs).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_set_features(features: u32) {
    if let Some(w) = writer() {
        w.view()
            .a32(crate::user::H_FEATURES)
            .store(features, Ordering::Release);
    }
}

/// Add `bits` to the announced features (FEAT_*), keeping the ones already set.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_add_features(bits: u32) {
    if let Some(w) = writer() {
        w.view()
            .a32(crate::user::H_FEATURES)
            .fetch_or(bits, Ordering::AcqRel);
    }
}

/// Publish window `handle`'s properties (`props`: `n` `PropIn`s, see vmmate_server.h).
///
/// # Safety
/// `props` points to `n` valid entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_props(handle: u32, props: *const c_void, n: u32) -> i32 {
    match writer() {
        Some(w) if n == 0 || !props.is_null() => {
            let s: &[PropIn] = if n == 0 {
                &[]
            } else {
                // SAFETY: per this function's contract.
                unsafe { core::slice::from_raw_parts(props as *const PropIn, n as usize) }
            };
            w.publish_props(handle, s) as i32
        }
        _ => 0,
    }
}

/// Is window `handle`'s properties record present?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_has_props(handle: u32) -> i32 {
    match (writer(), handle_index(handle)) {
        (Some(w), Some(i)) => w.has_with(key_of(KIND_PROPS, i), P_HANDLE, handle) as i32,
        _ => 0,
    }
}

/// The object at user handle `handle`'s table index is gone or its properties changed:
/// every record of that index (properties, window, children) is dropped.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_handle_changed(handle: u32) {
    if let Some(w) = writer() {
        w.handle_changed(handle);
    }
}

/// Publish a window's record (`win` points to a `WinIn`).
///
/// # Safety
/// `win` and its `extra` and `rects` pointers are valid for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_win(win: *const c_void) -> i32 {
    match writer() {
        // SAFETY: per this function's contract.
        Some(w) if !win.is_null() => unsafe { w.publish_win(&*(win as *const WinIn)) as i32 },
        _ => 0,
    }
}

/// Publish `parent`'s linked children in Z-order (`children`: `n` pairs of u32: full handle,
/// thread id).
///
/// # Safety
/// `children` points to `2 * n` u32s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_children(
    parent: u32,
    children: *const c_void,
    n: u32,
) -> i32 {
    match writer() {
        Some(w) if n == 0 || !children.is_null() => {
            let s: &[[u32; 2]] = if n == 0 {
                &[]
            } else {
                // SAFETY: per this function's contract.
                unsafe { core::slice::from_raw_parts(children as *const [u32; 2], n as usize) }
            };
            w.publish_children(parent, s) as i32
        }
        _ => 0,
    }
}

/// Is a window record (`what` 0) or a children record (`what` 1) of `handle` present?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_has_win(handle: u32, what: i32) -> i32 {
    let (kind, at) = if what == 0 {
        (KIND_WIN, W_HANDLE)
    } else {
        (KIND_CHILDREN, C_PARENT)
    };
    match (writer(), handle_index(handle)) {
        // patch 0061: this window's, not an earlier window's of the same table index
        (Some(w), Some(i)) => w.has_with(key_of(kind, i), at, handle) as i32,
        _ => 0,
    }
}

/// Window `handle` changed (`what` 0: its own fields; 1: its list of linked children, or a
/// child's handle or thread; 2, patch 0061: its properties).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_win_changed(handle: u32, what: i32) {
    let kind = match what {
        0 => KIND_WIN,
        1 => KIND_CHILDREN,
        _ => KIND_PROPS,
    };
    if let (Some(w), Some(i)) = (writer(), handle_index(handle)) {
        w.invalidate(key_of(kind, i));
    }
}

/// Publish thread `tid`'s caret (patch 0060; `rect`: 4 x i32).
///
/// # Safety
/// `rect` points to 4 i32s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_caret(
    tid: u32,
    caret: u32,
    rect: *const i32,
    hide: i32,
    state: i32,
) -> i32 {
    match writer() {
        Some(w) if !rect.is_null() && tid != 0 => {
            // SAFETY: per contract.
            let r = unsafe { [*rect, *rect.add(1), *rect.add(2), *rect.add(3)] };
            w.publish_caret(tid, caret, r, hide, state) as i32
        }
        _ => 0,
    }
}

/// Publish window `handle`'s update state (patch 0061; `rects`: `n` x 4 i32, window
/// coordinates; `flags` 1: it has an update region).
///
/// # Safety
/// `rects` points to `4 * n` i32s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_update(
    handle: u32,
    paint: u32,
    dpi: u32,
    mdpi: u32,
    flags: u32,
    rects: *const i32,
    n: u32,
) -> i32 {
    match writer() {
        Some(w) if n == 0 || !rects.is_null() => {
            let s: &[[i32; 4]] = if n == 0 {
                &[]
            } else {
                // SAFETY: per contract.
                unsafe { core::slice::from_raw_parts(rects as *const [i32; 4], n as usize) }
            };
            w.publish_update(handle, paint, dpi, mdpi, flags, s) as i32
        }
        _ => 0,
    }
}

/// Window `handle`'s update state changed (patch 0061): its record goes. 1: it was published.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_update_changed(handle: u32) -> i32 {
    match (writer(), handle_index(handle)) {
        (Some(w), Some(i)) => {
            let key = key_of(KIND_UPDATE, i);
            let had = w.has(key);
            if had {
                w.invalidate(key);
            }
            had as i32
        }
        _ => 0,
    }
}

/// The server runs thread `tid`'s request now; 0 when it is done (patch 0061).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_set_thread(tid: u32) {
    if let Some(w) = writer() {
        w.set_thread(tid);
    }
}

/// The writer's `vmm_userfast_drops` (patch 0061: the server's check of a kept
/// get_update_region).
///
/// # Safety
/// `own` is null or points to a u64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_drops(tid: u32, own: *mut u64) -> u64 {
    let Some(w) = writer() else { return 0 };
    let (all, mine) = w.drops(tid);
    if !own.is_null() {
        // SAFETY: per contract.
        unsafe { *own = mine };
    }
    all
}

/// Records the server dropped so far, and in `own` how many while it ran thread `tid`'s
/// requests (patch 0061, verify mode).
///
/// # Safety
/// `own` is null or points to a u64.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_drops(tid: u32, own: *mut u64) -> u64 {
    let Some(r) = reader() else { return 0 };
    let (all, mine) = r.drops(tid);
    if !own.is_null() {
        // SAFETY: per contract.
        unsafe { *own = mine };
    }
    all
}

/// Is window `handle`'s update record present (patch 0061)?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_has_update(handle: u32) -> i32 {
    match (writer(), handle_index(handle)) {
        (Some(w), Some(i)) => w.has_with(key_of(KIND_UPDATE, i), U_HANDLE, handle) as i32,
        _ => 0,
    }
}

/// FNV-1a over `len` bytes, continuing from `seed` (0: a new hash) (patch 0061: the server's
/// check of a kept get_update_region against the client's prediction).
///
/// # Safety
/// `data` points to `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_user_hash(data: *const c_void, len: u32, seed: u64) -> u64 {
    if data.is_null() {
        return seed;
    }
    // SAFETY: per contract.
    let s = unsafe { core::slice::from_raw_parts(data as *const u8, len as usize) };
    crate::user_reader::update::upd_hash(s, seed)
}

/// Thread `tid`'s caret changed or its thread input is shared now (patch 0060).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_caret_changed(tid: u32) {
    if let Some(w) = writer() {
        w.invalidate(key_of(KIND_CARET, tid));
    }
}

/// Publish the global atom table (`atoms`: `n` `AtomIn`s).
///
/// # Safety
/// `atoms` points to `n` valid entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_atoms(atoms: *const c_void, n: u32) -> i32 {
    match writer() {
        Some(w) if n == 0 || !atoms.is_null() => {
            let s: &[AtomIn] = if n == 0 {
                &[]
            } else {
                // SAFETY: per this function's contract.
                unsafe { core::slice::from_raw_parts(atoms as *const AtomIn, n as usize) }
            };
            // SAFETY: per this function's contract.
            unsafe { w.publish_atoms(s) as i32 }
        }
        _ => 0,
    }
}

/// Is the atom table record present?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_has_atoms() -> i32 {
    writer().is_some_and(|w| w.has(key_of(KIND_ATOMS, 0))) as i32
}

/// An atom was added to or deleted from the global atom table.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_atoms_changed() {
    if let Some(w) = writer() {
        w.invalidate(key_of(KIND_ATOMS, 0));
    }
}

/// Publish thread `tid`'s hook chains (`hooks`: `n` `HookIn`s in chain order; `flags` 1: the
/// thread has a queue hook table, 2: its desktop has a global hook table).
///
/// # Safety
/// `hooks` points to `n` valid entries.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userm_publish_hooks(
    tid: u32,
    hooks: *const c_void,
    n: u32,
    flags: u32,
) -> i32 {
    match writer() {
        Some(w) if n == 0 || !hooks.is_null() => {
            let s: &[HookIn] = if n == 0 {
                &[]
            } else {
                // SAFETY: per this function's contract.
                unsafe { core::slice::from_raw_parts(hooks as *const HookIn, n as usize) }
            };
            // SAFETY: per this function's contract.
            unsafe { w.publish_hooks(tid, s, flags) as i32 }
        }
        _ => 0,
    }
}

/// Is thread `tid`'s hook record present?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_has_hooks(tid: u32) -> i32 {
    writer().is_some_and(|w| w.has_current_hooks(tid)) as i32
}

/// Thread `tid`'s queue hook table changed (tid 0: a global hook table or a thread's
/// desktop changed: every hook record is stale).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_hooks_changed(tid: u32) {
    if let Some(w) = writer() {
        if tid == 0 {
            w.hooks_all_changed();
        } else {
            w.invalidate(key_of(KIND_HOOKS, tid));
        }
    }
}

/// How many chains of hook index `index` (id - WH_MINHOOK) thread `tid` is calling that it
/// started in process.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_local_chains(tid: u32, index: i32) -> u32 {
    match writer() {
        Some(w) if index >= 0 => w.local_chains(tid, index as usize),
        _ => 0,
    }
}

/// Thread `tid` was created or is gone.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_thread_reset(tid: u32) {
    if let Some(w) = writer() {
        w.thread_reset(tid);
    }
}

/// Thread `tid` runs (`on` 1: created) or is gone (0) (idle tick, docs/designs/server-idle-tick.md).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_thread_running(tid: u32, on: i32) {
    if let Some(w) = writer() {
        w.set_running(tid, on != 0);
    }
}

/// 1 when thread `tid` runs (or has no slot; or there is no mirror): the tick must not park.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_thread_is_running(tid: u32) -> i32 {
    writer().is_none_or(|w| w.running(tid)) as i32
}

/// Publish the tick's parked state (1 parked, 0 ticking).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_set_parked(parked: i32) {
    if let Some(w) = writer() {
        w.set_parked(parked != 0);
    }
}

/// C1 (docs/designs/c1-idle-unpark.md), park: open the KUSER writer token (before the parked flag).
/// 0: a ticking client is writing, park at a later scan.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_kuser_open() -> i32 {
    writer().is_none_or(|w| crate::kusertick::server_open(w.kuser_token())) as i32
}

/// C1: take the token (open while `parked`, closed while ticking) before reading the clock and
/// writing KUSER. 1: taken (or no mirror, so no client writes), give it back with
/// [`vmm_userm_kuser_end`]; 0: a client writes a later time, skip.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_kuser_begin(parked: i32) -> i32 {
    writer().is_none_or(|w| crate::kusertick::server_take(w.kuser_token(), parked != 0)) as i32
}

/// C1: give the token back, open (`open` 1, still parked) or closed (0, ticking).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_kuser_end(open: i32) {
    if let Some(w) = writer() {
        crate::kusertick::server_give(w.kuser_token(), open != 0);
    }
}

/// C1, parked: the client thread that holds the token, 0 for none.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_kuser_holder() -> u32 {
    writer()
        .and_then(|w| crate::kusertick::holder(w.kuser_token().load(Ordering::Acquire)))
        .unwrap_or(0)
}

/// C1, each parked iteration: age the token's current take (`now` the server's monotonic time, `dead`
/// when the holder's thread object is gone or TERMINATED) and take it back from a holder dead for 100 ms
/// or holding one take for 1 s. 0: kept; 1: reaped a dead holder; 2: reaped after 1 s (log it). On 1 or
/// 2 rewrite the time.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userm_kuser_reap_aged(dead: i32, now: i64, parked: i32) -> i32 {
    static VALUE: AtomicU32 = AtomicU32::new(0);
    static GEN: AtomicU32 = AtomicU32::new(0);
    static SINCE: AtomicU64 = AtomicU64::new(0);
    let Some(w) = writer() else { return 0 };
    let mut r = crate::kusertick::Reaper {
        value: VALUE.load(Ordering::Relaxed),
        gen_: GEN.load(Ordering::Relaxed),
        since: SINCE.load(Ordering::Relaxed) as i64,
    };
    let ret = r.check(w.kuser_token(), w.kuser_gen(), now, dead != 0, parked != 0);
    VALUE.store(r.value, Ordering::Relaxed);
    GEN.store(r.gen_, Ordering::Relaxed);
    SINCE.store(r.since as u64, Ordering::Relaxed);
    ret
}

// ---- reader ----

static READER: Cell<Reader> = Cell(UnsafeCell::new(None));
/// 0 not opened, 1 opening, 2 ready, 3 unavailable
static READER_STATE: AtomicU32 = AtomicU32::new(0);
const NOPS: usize = 17;
/// served / missed per op (property, properties, hook info, hook chain start, hook chain end,
/// window info, window tree, window list, window region, surface region, visible region;
/// predicted set_window_pos, set_window_info, init_window_info, set_caret_info, get_update_region,
/// redraw_window)
static HITS: [AtomicU64; NOPS] = [const { AtomicU64::new(0) }; NOPS];
static MISSES: [AtomicU64; NOPS] = [const { AtomicU64::new(0) }; NOPS];

/// Map `path` read-only and `rw_path` read-write if they belong to the server started at
/// `server_start`. 1 when the fast path is available (now or already).
///
/// # Safety
/// `path` and `rw_path` are NUL-terminated paths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_open(
    path: *const libc::c_char,
    rw_path: *const libc::c_char,
    server_start: i64,
) -> i32 {
    if READER_STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        while READER_STATE.load(Ordering::Acquire) == 1 {
            core::hint::spin_loop();
        }
        return (READER_STATE.load(Ordering::Acquire) == 2) as i32;
    }
    let mut ok = false;
    // SAFETY: per this function's contract; the mappings are never unmapped once published.
    unsafe {
        let (base, rw) = userfast_bases(
            crate::srvshm::source(crate::shmobj::Family::User),
            path,
            rw_path,
        );
        if !rw.is_null() {
            match Reader::new(
                View {
                    base,
                    size: TOTAL_SIZE,
                },
                View {
                    base: rw,
                    size: RW_SIZE,
                },
                server_start,
            ) {
                Some(r) => {
                    *READER.0.get() = Some(r);
                    ok = true;
                }
                None => {
                    libc::munmap(base.cast(), TOTAL_SIZE);
                    libc::munmap(rw.cast(), RW_SIZE);
                }
            }
        } else if !base.is_null() {
            libc::munmap(base.cast(), TOTAL_SIZE);
        }
    }
    READER_STATE.store(if ok { 2 } else { 3 }, Ordering::Release);
    ok as i32
}

/// The mirror's (read-only) and the slots' (read-write) mappings for a reader, or nulls (the slots
/// are mapped only when the mirror is). CON4: from `src` (crate::srvshm::source): the objects this
/// process adopted (tags 8, 9), never a path whatever is there; or the files (today's).
///
/// # Safety
/// `path` and `rw_path` are null or NUL-terminated paths.
pub(crate) unsafe fn userfast_bases(
    src: crate::srvshm::Source,
    path: *const libc::c_char,
    rw_path: *const libc::c_char,
) -> (*mut u8, *mut u8) {
    if src == crate::srvshm::Source::Objects {
        let base = crate::srvshm::adopted(crate::shmobj::tag::USER);
        let rw = crate::srvshm::adopted(crate::shmobj::tag::USER_RW);
        if base.is_null() || rw.is_null() {
            // SAFETY: mappings adopt() made, of these lengths, owned by nobody else now.
            unsafe {
                if !base.is_null() {
                    libc::munmap(base.cast(), TOTAL_SIZE);
                }
                if !rw.is_null() {
                    libc::munmap(rw.cast(), RW_SIZE);
                }
            }
            return (core::ptr::null_mut(), core::ptr::null_mut());
        }
        return (base, rw);
    }
    if path.is_null() || rw_path.is_null() {
        return (core::ptr::null_mut(), core::ptr::null_mut());
    }
    let map = |p: *const libc::c_char, len: usize, write: bool| -> *mut u8 {
        // SAFETY: per this function's contract.
        unsafe {
            let fd = libc::open(
                p,
                if write { libc::O_RDWR } else { libc::O_RDONLY } | libc::O_CLOEXEC,
            );
            if fd < 0 {
                return core::ptr::null_mut();
            }
            let mut st: libc::stat = core::mem::zeroed();
            let mut base = libc::MAP_FAILED;
            if libc::fstat(fd, &mut st) == 0 && st.st_size as usize >= len {
                let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
                base = libc::mmap(core::ptr::null_mut(), len, prot, libc::MAP_SHARED, fd, 0);
            }
            libc::close(fd);
            if base == libc::MAP_FAILED {
                core::ptr::null_mut()
            } else {
                base.cast()
            }
        }
    };
    let base = map(path, TOTAL_SIZE, false);
    let rw = if base.is_null() {
        core::ptr::null_mut()
    } else {
        map(rw_path, RW_SIZE, true)
    };
    if rw.is_null() && !base.is_null() {
        // SAFETY: the mapping made just above.
        unsafe { libc::munmap(base.cast(), TOTAL_SIZE) };
        return (core::ptr::null_mut(), core::ptr::null_mut());
    }
    (base, rw)
}

fn reader() -> Option<&'static Reader> {
    if READER_STATE.load(Ordering::Acquire) != 2 {
        return None;
    }
    // SAFETY: published before state 2, never changed afterwards.
    unsafe { (*READER.0.get()).as_ref() }
}

/// The calling thread `tid` is about to block in a wait: clear its running word (idle tick).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_wait_enter(tid: u32) {
    if let Some(r) = reader()
        && let Some(s) = crate::user::rw_slot(tid)
    {
        r.rw.a32(s + crate::user::RW_RUNNING)
            .store(0, Ordering::Release);
    }
}

/// The calling thread `tid` returned from a wait: set its running word, then (full fence)
/// read whether the server's clock tick is parked. 1: parked, the caller sends a request so
/// the server writes the time and ticks again before the thread reads it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_wait_leave(tid: u32) -> i32 {
    let Some(r) = reader() else {
        return 0;
    };
    if let Some(s) = crate::user::rw_slot(tid) {
        r.rw.a32(s + crate::user::RW_RUNNING)
            .store(1, Ordering::Relaxed);
    }
    core::sync::atomic::fence(Ordering::SeqCst);
    (r.v.a32(crate::user::H_TICK_PARKED).load(Ordering::Acquire) != 0) as i32
}

/// C1: this process's writable view of KUSER_SHARED_DATA (ntdll's virtual.c, once at start).
static KUSER_RW: core::sync::atomic::AtomicPtr<u8> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// C1 rule 8: the signal section's entry, returning what its leave gets (engine/server/vmmate_server.h).
pub type KuserEnter = unsafe extern "C" fn() -> u32;
/// C1 rule 8: the signal section's leave.
pub type KuserLeave = unsafe extern "C" fn(u32);

/// C1 rule 8: the signal section [`vmm_userfast_set_kuser`] registered (null: none, J1 off).
static KUSER_ENTER: core::sync::atomic::AtomicPtr<c_void> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());
static KUSER_LEAVE: core::sync::atomic::AtomicPtr<c_void> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

/// C1 rule 8: thread `tid` woke on a ticking clock ([`vmm_userfast_wait_leave`] returned 0): write
/// KUSER's clocks when the page lags the wake by more than 1 ms, inside the registered signal section. 1:
/// done (or not applicable); 0: take the masked path ([`vmm_userfast_kuser_unpark`]): the clock parked
/// meanwhile, or the page lags and no section is registered. No system call.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_kuser_fresh(tid: u32) -> i32 {
    let kuser = KUSER_RW.load(Ordering::Acquire);
    let Some(r) = reader() else { return 1 };
    if kuser.is_null()
        || r.v.a32(crate::user::H_FEATURES).load(Ordering::Acquire) & crate::user::FEAT_KUSER_UNPARK
            == 0
    {
        return 1;
    }
    let enter = KUSER_ENTER.load(Ordering::Acquire);
    // SAFETY: stored by vmm_userfast_set_kuser from these fn types, leave before enter (Release).
    let fns = (!enter.is_null()).then(|| unsafe {
        (
            core::mem::transmute::<*mut c_void, KuserEnter>(enter),
            core::mem::transmute::<*mut c_void, KuserLeave>(KUSER_LEAVE.load(Ordering::Acquire)),
        )
    });
    // SAFETY: the registered async-signal-safe section (set_kuser's contract).
    let enter = || fns.map_or(0, |f| unsafe { (f.0)() });
    let leave = |held| {
        if let Some(f) = fns {
            // SAFETY: as above.
            unsafe { (f.1)(held) }
        }
    };
    let sec = crate::kusertick::Section {
        enter: &enter,
        leave: &leave,
    };
    // SAFETY: `kuser` is the registered writable page (KU_SIZE fits in one page).
    let f = unsafe {
        crate::kusertick::client_fresh(
            r.rw.a32(crate::user::RW_KUSER_TOKEN),
            r.rw.a32(crate::user::RW_KUSER_GEN),
            tid,
            kuser,
            &crate::kusertick::host_times,
            &crate::kusertick::monotonic_100ns,
            fns.map(|_| &sec),
        )
    };
    !matches!(
        f,
        crate::kusertick::Fresh::Parked | crate::kusertick::Fresh::Masked
    ) as i32
}

/// C1: register the writable view of KUSER_SHARED_DATA (at least one page) and the signal section
/// around a ticking refresh's token hold (rule 8): `enter` before the take returns what `leave` gets
/// after the release. Without both, a wake whose page lags takes the masked path.
///
/// # Safety
/// Once at start, before any thread wakes; `enter` and `leave` are async-signal-safe and make no
/// system call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_set_kuser(
    rw: *mut c_void,
    enter: Option<KuserEnter>,
    leave: Option<KuserLeave>,
) {
    let (enter, leave) = match (enter, leave) {
        (Some(e), Some(l)) => (e as *mut c_void, l as *mut c_void),
        _ => (core::ptr::null_mut(), core::ptr::null_mut()),
    };
    KUSER_LEAVE.store(leave, Ordering::Release);
    KUSER_ENTER.store(enter, Ordering::Release);
    KUSER_RW.store(rw.cast(), Ordering::Release);
}

/// C1 (docs/designs/c1-idle-unpark.md): thread `tid` woke while the clock tick is parked
/// ([`vmm_userfast_wait_leave`] returned 1). Writes KUSER's clocks from the host clock under the writer
/// token and calls `post` (a reply-less request that unparks), with server signals and SIGQUIT blocked
/// by the caller; `pause(ctx)` yields with the caller's own signal mask while another writer holds the
/// token. 1: done, KUSER holds a time no older than this call; 0: send the synchronous request.
///
/// # Safety
/// `post` posts one request without waiting; the caller blocks the server signals and SIGQUIT;
/// `pause` accepts `ctx`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_kuser_unpark(
    tid: u32,
    post: Option<unsafe extern "C" fn()>,
    pause: Option<unsafe extern "C" fn(*mut c_void)>,
    ctx: *mut c_void,
) -> i32 {
    let kuser = KUSER_RW.load(Ordering::Acquire);
    let Some(r) = reader() else { return 0 };
    let (Some(post), Some(pause)) = (post, pause) else {
        return 0;
    };
    if kuser.is_null()
        || r.v.a32(crate::user::H_FEATURES).load(Ordering::Acquire) & crate::user::FEAT_KUSER_UNPARK
            == 0
    {
        return 0;
    }
    // SAFETY: a post from the caller's thread, signals blocked (contract).
    let mut post = || unsafe { post() };
    // SAFETY: the caller's pause and its context (contract).
    let pause = || unsafe { pause(ctx) };
    // SAFETY: `kuser` is the registered writable page (KU_SIZE fits in one page).
    unsafe {
        crate::kusertick::client_unpark(
            r.rw.a32(crate::user::RW_KUSER_TOKEN),
            r.rw.a32(crate::user::RW_KUSER_GEN),
            tid,
            kuser,
            &crate::kusertick::host_times,
            &mut post,
            &pause,
        ) as i32
    }
}

/// What the connected server supports (FEAT_*), 0 without a mirror.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_features() -> u32 {
    reader().map_or(0, |r| {
        r.v.a32(crate::user::H_FEATURES).load(Ordering::Acquire)
    })
}

/// Serve a request (`call` points to a `UserCall`). 1: served, the reply is in `call`; 0:
/// send the request to the server.
///
/// # Safety
/// `call` points to a valid `UserCall` whose `name` and `reply` buffers have the stated sizes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_call(call: *mut c_void) -> i32 {
    let Some(r) = reader() else { return 0 };
    if call.is_null() {
        return 0;
    }
    // SAFETY: per contract.
    let c = unsafe { &mut *(call as *mut UserCall) };
    let k = match c.op {
        OP_GET_PROP => 0,
        OP_GET_PROPS => 1,
        OP_HOOK_INFO => 2,
        OP_HOOK_START => 3,
        OP_WIN_INFO => 5,
        OP_WIN_TREE => 6,
        OP_WIN_LIST => 7,
        OP_WIN_REGION if c.flags != 0 => 9,
        OP_WIN_REGION => 8,
        OP_VIS_REGION => 10,
        // K9b: not in the per-op counters (their C reader, VMMATE_REGFAST_STATS, keeps its 17 slots)
        OP_FIND_ATOM => return r.serve(c) as i32,
        _ => return 0,
    };
    if r.serve(c) {
        HITS[k].fetch_add(1, Ordering::Relaxed);
        1
    } else {
        MISSES[k].fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Predict a kept window write's reply and record its effect in the calling thread's overlay
/// (patch 0054, `user_overlay.rs`): `call` is a `UserCall` with op OP_PREDICT_SWP / _INFO /
/// _INIT. 1: predicted (the reply is in `call`, the overlay updated); 0: send it to the server.
///
/// # Safety
/// `call` points to a valid `UserCall` whose `overlay` is the thread's overlay
/// (`VMM_OVERLAY_SIZE` bytes, 8-aligned).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_predict(call: *mut c_void) -> i32 {
    let Some(r) = reader() else { return 0 };
    if call.is_null() {
        return 0;
    }
    // SAFETY: per contract.
    let c = unsafe { &mut *(call as *mut UserCall) };
    let k = match c.op {
        OP_PREDICT_SWP => 11,
        OP_PREDICT_INFO => 12,
        OP_PREDICT_INIT => 13,
        OP_PREDICT_CARET => 14,
        OP_PREDICT_UPDATE => 15,
        OP_PREDICT_REDRAW => 16,
        _ => return 0,
    };
    if r.predict(c) {
        HITS[k].fetch_add(1, Ordering::Relaxed);
        1
    } else {
        MISSES[k].fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// Bytes of a thread's overlay (`VMM_OVERLAY_SIZE`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_overlay_size() -> u32 {
    OVERLAY_SIZE as u32
}

/// A hook chain thread `tid` started in process (`local` reply of `vmm_userfast_call`) ends
/// (`index` = id - WH_MINHOOK). 1: the server must still get the `finish_hook_chain`
/// (with patch 0049's local flag) to free hooks removed while it ran; 0: done.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_userfast_hook_finish(tid: u32, index: i32) -> i32 {
    let Some(r) = reader() else { return 1 };
    if index < 0 {
        return 1;
    }
    let tell = r.hook_finish(tid, index as usize);
    if tell {
        MISSES[4].fetch_add(1, Ordering::Relaxed);
    } else {
        HITS[4].fetch_add(1, Ordering::Relaxed);
    }
    tell as i32
}

/// K9d diagnostics for the request log: thread `tid`'s hook record for hook index `index`
/// (id - WH_MINHOOK), or with `index` -1 the entries of hook `handle` (a `get_hook_info`, whose
/// index is not known there), as text in `out` (not NUL-terminated). Returns the length.
///
/// # Safety
/// `out` points to `cap` writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_hook_describe(
    tid: u32,
    index: i32,
    handle: u32,
    out: *mut u8,
    cap: u32,
) -> u32 {
    let Some(r) = reader() else { return 0 };
    if index < -1 || index >= NB_HOOKS as i32 || out.is_null() {
        return 0;
    }
    let index = (index >= 0).then_some(index as usize);
    // SAFETY: the caller's buffer of `cap` bytes.
    let buf = unsafe { core::slice::from_raw_parts_mut(out, cap as usize) };
    r.hook_describe(tid, index, handle, buf) as u32
}

/// This process's counters: out[0..9] served, out[9..18] missed (property, properties, hook
/// info, hook chain start, hook chain end, window info, tree, list, region). Returns how many
/// were written (at most `n`).
///
/// # Safety
/// `out` points to `n` u64s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_userfast_stats(out: *mut u64, n: u32) -> u32 {
    let n = (n as usize).min(2 * NOPS);
    for i in 0..n {
        let v = if i < NOPS {
            &HITS[i]
        } else {
            &MISSES[i - NOPS]
        };
        // SAFETY: per contract.
        unsafe { *out.add(i) = v.load(Ordering::Relaxed) };
    }
    n as u32
}
