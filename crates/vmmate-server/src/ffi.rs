// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! C ABI of the registry mirror (engine/server/vmmate_server.h, checked by
//! scripts/check-ffi.py). `vmm_regm_*`: the writer, called by the wineserver (patch 0040,
//! `server/registry.c` and `server/handle.c`). `vmm_regfast_*`: the reader, called by ntdll's
//! `wine_server_call` (patch 0040, `dlls/ntdll/unix/server.c`). Booleans are `i32`.

use crate::layout::{TOTAL_SIZE, View};
use crate::reader::{
    OP_CLOSE, OP_CREATE_KEY, OP_ENUM_KEY, OP_ENUM_KEY_VALUE, OP_GET_KEY_VALUE, OP_OPEN_KEY, Reader,
    RegCall,
};
use crate::writer::{KeyIn, Writer};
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

/// Map `len` bytes of `fd` shared, or null.
unsafe fn map(fd: i32, len: usize, prot: i32) -> *mut u8 {
    // SAFETY: plain mmap of a file descriptor we own.
    let p = unsafe { libc::mmap(core::ptr::null_mut(), len, prot, libc::MAP_SHARED, fd, 0) };
    if p == libc::MAP_FAILED {
        core::ptr::null_mut()
    } else {
        p.cast()
    }
}

/// Create the mirror file at `path` (replacing a stale one) and start writing it.
/// `casemap`: the server's lower-case table (`casemap_len` u16 entries). 1 on success.
///
/// # Safety
/// `path` is a NUL-terminated path; `casemap` points to `casemap_len` u16s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regm_create(
    path: *const libc::c_char,
    server_start: i64,
    casemap: *const c_void,
    casemap_len: u32,
) -> i32 {
    if path.is_null() || casemap.is_null() || writer().is_some() {
        return 0;
    }
    // CON4: the object, else (it cannot be made) today's file before any client asks: a client
    // with the switch never opens the path, so only switch-off clients can use it
    if crate::shmobj::family_on(crate::shmobj::Family::Registry)
        // SAFETY: per this function's contract.
        && unsafe { regm_create_shm(path, server_start, casemap, casemap_len) } == 1
    {
        return 1;
    }
    // SAFETY: per this function's contract.
    unsafe {
        libc::unlink(path);
        let fd = libc::open(
            path,
            libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        );
        if fd < 0 {
            return 0;
        }
        if libc::ftruncate(fd, TOTAL_SIZE as libc::off_t) != 0 {
            libc::close(fd);
            libc::unlink(path);
            return 0;
        }
        let base = map(fd, TOTAL_SIZE, libc::PROT_READ | libc::PROT_WRITE);
        libc::close(fd);
        if base.is_null() {
            libc::unlink(path);
            return 0;
        }
        let map16 = core::slice::from_raw_parts(casemap as *const u16, casemap_len as usize);
        match Writer::init(base, TOTAL_SIZE, server_start, map16, libc::getpid() as u32) {
            Some(w) => {
                *WRITER.0.get() = Some(w);
                1
            }
            None => {
                libc::munmap(base.cast(), TOTAL_SIZE);
                libc::unlink(path);
                0
            }
        }
    }
}

/// CON4 (`VMMATE_SRV_SHM=1`): the mirror as an object read-only for clients (tag 6) instead of a
/// file; `path`, a previous server's file, is removed. 1 on success.
///
/// # Safety
/// As [`vmm_regm_create`].
unsafe fn regm_create_shm(
    path: *const libc::c_char,
    server_start: i64,
    casemap: *const c_void,
    casemap_len: u32,
) -> i32 {
    use crate::shmobj;
    let Some(o) = shmobj::create(shmobj::round_up(TOTAL_SIZE), true) else {
        return 0;
    };
    // SAFETY: per this function's contract; o.base is a fresh zeroed mapping of o.len bytes.
    unsafe {
        let map16 = core::slice::from_raw_parts(casemap as *const u16, casemap_len as usize);
        match Writer::init(
            o.base,
            TOTAL_SIZE,
            server_start,
            map16,
            libc::getpid() as u32,
        ) {
            Some(w) => {
                *WRITER.0.get() = Some(w);
                shmobj::publish(shmobj::tag::REGISTRY, o.fd);
                libc::unlink(path);
                1
            }
            None => {
                libc::munmap(o.base.cast(), o.len);
                libc::close(o.fd);
                0
            }
        }
    }
}

/// Tests: forget the writer (its mapping stays).
#[cfg(test)]
pub(crate) fn reset_writer_for_tests() {
    // SAFETY: tests serialise on srvshm's lock; nothing else uses the writer then.
    unsafe { *WRITER.0.get() = None };
}

/// Publish a key (`key` points to a `KeyIn`, see vmmate_server.h). 1 if published.
///
/// # Safety
/// `key` and every pointer in it are valid for their lengths.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regm_publish(key: *const c_void) -> i32 {
    match writer() {
        // SAFETY: per this function's contract.
        Some(w) if !key.is_null() => unsafe { w.publish(&*(key as *const KeyIn)) as i32 },
        _ => 0,
    }
}

/// Is a record of `serial` present (with its content when `content`)?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_has(serial: u64, content: i32) -> i32 {
    writer().is_some_and(|w| w.has(serial, content != 0)) as i32
}

/// The key `serial` changed or is gone.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_invalidate(serial: u64) {
    if let Some(w) = writer() {
        w.invalidate(serial);
    }
}

/// Invalidate every record (a hive was loaded).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_reset() {
    if let Some(w) = writer() {
        w.reset();
    }
}

/// Handle index `index` of process `pid` now refers to key `serial` with `access` (serial 0:
/// no longer a key).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_shadow(pid: u32, index: u32, serial: u64, access: u32) {
    if let Some(w) = writer() {
        w.shadow(pid, index, serial, access);
    }
}

/// Process `pid`'s handle table is gone.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_proc_gone(pid: u32) {
    if let Some(w) = writer() {
        w.proc_gone(pid);
    }
}

/// Is the writer active?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regm_active() -> i32 {
    writer().is_some() as i32
}

// ---- reader ----

static READER: Cell<Reader> = Cell(UnsafeCell::new(None));
/// 0 not opened, 1 opening, 2 ready, 3 unavailable
static READER_STATE: AtomicU32 = AtomicU32::new(0);
/// served / missed per op (get_key_value, enum_key, enum_key_value, open_key, close_handle)
static HITS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static MISSES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// local handles adopted by the server (requests the mirror could not serve on them)
static ADOPTS: AtomicU64 = AtomicU64::new(0);

/// Map the mirror at `path` read-only if it belongs to the server started at `server_start`.
/// 1 when the fast path is available (now or already).
///
/// # Safety
/// `path` is a NUL-terminated path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regfast_open(path: *const libc::c_char, server_start: i64) -> i32 {
    if READER_STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        // Another thread is opening it (an open + mmap): wait for its answer.
        while READER_STATE.load(Ordering::Acquire) == 1 {
            core::hint::spin_loop();
        }
        return (READER_STATE.load(Ordering::Acquire) == 2) as i32;
    }
    let mut ok = false;
    // SAFETY: per this function's contract; the mapping is never unmapped once published.
    unsafe {
        let base = regfast_base(crate::srvshm::source(crate::shmobj::Family::Registry), path);
        if !base.is_null() {
            match Reader::new(
                View {
                    base,
                    size: TOTAL_SIZE,
                },
                server_start,
            ) {
                Some(r) => {
                    *READER.0.get() = Some(r);
                    ok = true;
                }
                None => {
                    libc::munmap(base.cast(), TOTAL_SIZE);
                }
            }
        }
    }
    READER_STATE.store(if ok { 2 } else { 3 }, Ordering::Release);
    ok as i32
}

/// The mirror's mapping (read-only, TOTAL_SIZE bytes) for a reader, or null. CON4: from
/// `src` (crate::srvshm::source): the object this process adopted, never `path` whatever is
/// there; or the file at `path` (today's).
///
/// # Safety
/// `path` is null or a NUL-terminated path.
pub(crate) unsafe fn regfast_base(
    src: crate::srvshm::Source,
    path: *const libc::c_char,
) -> *mut u8 {
    use crate::srvshm::Source;
    if src == Source::Objects {
        return crate::srvshm::adopted(crate::shmobj::tag::REGISTRY);
    }
    if path.is_null() {
        return core::ptr::null_mut();
    }
    let mut base = core::ptr::null_mut();
    // SAFETY: per this function's contract.
    unsafe {
        let fd = libc::open(path, libc::O_RDONLY | libc::O_CLOEXEC);
        if fd >= 0 {
            let mut st: libc::stat = core::mem::zeroed();
            if libc::fstat(fd, &mut st) == 0 && st.st_size as usize >= TOTAL_SIZE {
                base = map(fd, TOTAL_SIZE, libc::PROT_READ);
            }
            libc::close(fd);
        }
    }
    base
}

/// Serve a registry read request (`call` points to a `RegCall`). 1: served, the reply is in
/// `call`; 0: send the request to the server.
///
/// # Safety
/// `call` points to a valid `RegCall` whose `name` and `reply` buffers have the stated sizes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regfast_call(call: *mut c_void) -> i32 {
    if READER_STATE.load(Ordering::Acquire) != 2 || call.is_null() {
        return 0;
    }
    // SAFETY: published before state 2, never changed afterwards; `call` per contract.
    let (r, c) = unsafe { ((*READER.0.get()).as_ref(), &mut *(call as *mut RegCall)) };
    let Some(r) = r else { return 0 };
    let k = match c.op {
        OP_GET_KEY_VALUE => 0,
        OP_ENUM_KEY => 1,
        OP_ENUM_KEY_VALUE => 2,
        OP_OPEN_KEY | OP_CREATE_KEY => 3,
        OP_CLOSE => 4,
        _ => return 0,
    };
    // D (dclose.rs): a handle whose close is waiting in this process's slot is closed as far
    // as the program knows, but its shadow in the mirror is live until the server takes the
    // close. A miss sends the request, and the server answers behind the close.
    if !crate::client::dq_queued(c.hkey) && r.serve(c) {
        HITS[k].fetch_add(1, Ordering::Relaxed);
        1
    } else {
        MISSES[k].fetch_add(1, Ordering::Relaxed);
        0
    }
}

/// This process's counters: out[0..3] served, out[3..6] missed (get_key_value, enum_key,
/// enum_key_value); out[6..8] served, out[8..10] missed (open_key, close_handle); out[10]
/// adoptions. Returns how many were written (at most `n`).
///
/// # Safety
/// `out` points to `n` u64s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regfast_stats(out: *mut u64, n: u32) -> u32 {
    let all = [
        &HITS[0], &HITS[1], &HITS[2], &MISSES[0], &MISSES[1], &MISSES[2], &HITS[3], &HITS[4],
        &MISSES[3], &MISSES[4], &ADOPTS,
    ];
    let n = (n as usize).min(all.len());
    for (i, a) in all.iter().take(n).enumerate() {
        // SAFETY: per contract.
        unsafe { *out.add(i) = a.load(Ordering::Relaxed) };
    }
    n as u32
}

/// A local key handle's adoption (local.rs; the bridge, docs/designs/registry.md).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct LocalKey {
    pub serial: u64,
    pub keyid: u32,
    pub access: u32,
    pub attr: u32,
    pub pad: u32,
}
// engine/server/vmmate_server.h struct vmm_local_key
const _: () =
    assert!(core::mem::size_of::<LocalKey>() == 24 && core::mem::offset_of!(LocalKey, attr) == 16);

/// Before a request naming `handle` goes to the server: 0 nothing to do (not a local handle,
/// or already the server's); 1 adopt it now (`out` filled; the handle is busy until
/// [`vmm_regfast_adopted`]).
///
/// # Safety
/// `out` points to a `LocalKey`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_regfast_adopt_begin(handle: u32, out: *mut LocalKey) -> i32 {
    use crate::local;
    if local::index_of(handle).is_none() || out.is_null() {
        return 0;
    }
    if !local::adopt_begin(handle) {
        return 0;
    }
    // the slot is ours (busy): read it without waiting
    let i = local::peek(handle);
    // SAFETY: per contract.
    unsafe {
        *out = LocalKey {
            serial: i.serial,
            keyid: i.keyid,
            access: i.access,
            attr: i.attr,
            pad: 0,
        }
    };
    ADOPTS.fetch_add(1, Ordering::Relaxed);
    1
}

/// The adoption's result: `status` the server's answer (0 adopted; anything else: the handle
/// stays local, and the bridge answers the request with `status` instead of sending it).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regfast_adopted(handle: u32, status: u32) {
    crate::local::adopt_end(handle, status == 0);
}

/// A close of `handle` went to the server and it answered `status` (or the handle was dead):
/// its local slot is free unless the server refused to close it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regfast_closed(handle: u32, status: u32) {
    const STATUS_HANDLE_NOT_CLOSABLE: u32 = 0xc000_0235;
    if status != STATUS_HANDLE_NOT_CLOSABLE {
        crate::local::closed(handle);
    }
}

/// After a request that may have replaced the server's handle in place (a duplicate with
/// DUPLICATE_CLOSE_SOURCE): from now on everything about it goes to the server.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_regfast_to_server(handle: u32) {
    crate::local::to_server(handle);
}

// ---- the ring client (vmmate-server phase 2; ntdll.so's bridge, patch 0046) ----

/// Map the server's ring at `path` if it belongs to the wineserver started at `server_start`.
/// `win_pid` and `flags` (proto.rs CF_*) identify this process. 1 when the server is there.
///
/// # Safety
/// `path` is a NUL-terminated path.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srv_open(
    path: *const libc::c_char,
    server_start: i64,
    win_pid: u32,
    flags: u32,
) -> i32 {
    if path.is_null() {
        return 0;
    }
    // SAFETY: per this function's contract.
    unsafe { crate::client::open(path, server_start, win_pid, flags) as i32 }
}

/// Change this process's flags (proto.rs CF_*) for its later requests (patch 0091: a process
/// started without a parent is WoW64 only once its main image is known).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srv_set_flags(flags: u32) {
    crate::client::set_flags(flags)
}

/// Is the ring mapped?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srv_ready() -> i32 {
    crate::client::ready() as i32
}

/// Send the request gathered from `iov` (`n` `struct vmm_srv_iov`) and copy the reply into
/// `out` (`cap` bytes). Returns the reply's length (call `vmm_srv_rest` when it exceeds
/// `cap`), or a negative value when the server could not be reached.
///
/// # Safety
/// `iov` points to `n` entries with valid buffers; `out` is valid for `cap` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srv_call(iov: *const c_void, n: u32, out: *mut u8, cap: u32) -> i64 {
    if iov.is_null() || out.is_null() {
        return -1;
    }
    // SAFETY: per this function's contract.
    unsafe {
        crate::client::call(
            iov as *const crate::client::Iov,
            n as usize,
            out,
            cap as usize,
        )
    }
}

/// The whole reply of this thread's last `vmm_srv_call` (`total` bytes) into `out`.
///
/// # Safety
/// `out` is valid for `total` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srv_rest(out: *mut u8, total: u32) -> i64 {
    if out.is_null() {
        return -1;
    }
    // SAFETY: per this function's contract.
    unsafe { crate::client::rest(out, total as usize) }
}

/// This process's ring counters: calls, parts, spin hits, sleeps, channels claimed.
///
/// # Safety
/// `out` points to `n` u64s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srv_counts(out: *mut u64, n: u32) -> u32 {
    let n = (n as usize).min(crate::client::COUNTS.len());
    for i in 0..n {
        // SAFETY: per contract.
        unsafe { *out.add(i) = crate::client::COUNTS[i].load(Ordering::Relaxed) };
    }
    n as u32
}
