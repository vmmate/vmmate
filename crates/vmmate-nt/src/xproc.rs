// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.7: another process's memory without a wineserver round trip (docs/designs/k5-sections.md §21).
//!
//! Wine reads and writes another process's memory in the wineserver (`read_process_memory`,
//! `write_process_memory`: `mach_vm_read_overwrite` / `mach_vm_write` on the task port each process
//! sent the server at its start). Firefox's and Chromium's sandbox brokers do this thousands of
//! times per start (reads of 8-64 bytes, patches of their children's code). Here the process asks
//! the server once per process handle for the target's task port (request `vmm_task_port`), keeps
//! it with the handle's identity (mirror index, generation, object), and then makes the same Mach
//! call the server would make, in the process. Only the task's control port is handed out, and
//! only for a handle with [`CONTROL_ACCESS`] (K5.8, below); reads through it also need
//! `PROCESS_VM_READ`. Every other handle reads and writes through the server
//! (`read_process_memory` / `write_process_memory`), as before K5.7. (K5.7 sent read-only handles
//! the task's read port, but a task's read port is an immovable right: the server's send of it
//! raised `EXC_GUARD` `ILLEGAL_MOVE` and killed the wineserver. No probe had a read-only handle.)
//!
//! Windows' rules are kept by checking, at every call, the handle's mirror entry (K2): live, a
//! process, the access the server's handler checks. A closed or reused handle has another
//! generation and misses the cache. Every Mach failure (an unmapped or protected page, a target
//! that exited: its port is a dead name) takes the request path, which redoes the whole call and
//! gives Wine's status and partial-copy rules; a local call is used only when it fully succeeded,
//! where the server's identical call would have succeeded the same way.
//!
//! The process also keeps, per handle, what `get_process_info` answers that cannot change while
//! the process lives (its PEB address, machine, ids): `ProcessWow64Information` of another process
//! and the PEB that patch arm64/0019's remote code-change notice writes to.
//!
//! Security (K5.8 review, docs/designs/k5-sections.md §21.8): a task port gives more than memory.
//! The control port also creates and steers threads (`thread_create`, `thread_set_state`), ends the
//! task, sets its exception ports and takes any right it holds (`mach_port_extract_right`), so it
//! is handed out only for a handle whose Windows rights already allow the same through the server
//! ([`CONTROL_ACCESS`]: writes, memory operations, thread creation, suspend/resume). No read port
//! is handed out (it is immovable, above; it would also reach the target's threads through
//! `task_threads` and `thread_get_state`, which Windows gates behind `THREAD_GET_CONTEXT`, and
//! macOS has no flavour that reads memory without that). A process can keep a port after closing its handle (this
//! process never uses it then). Trust model: Wine's, where programs of one environment are not
//! isolated from each other (they can make raw system calls, and any of them can ask the server
//! for a handle); the rights checks keep a well-behaved program's handles meaning what Windows
//! says they mean, they are not a sandbox.

use crate::obj::layout::ty;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

pub const PROCESS_CREATE_THREAD: u32 = 0x0002;
pub const PROCESS_VM_OPERATION: u32 = 0x0008;
pub const PROCESS_VM_READ: u32 = 0x0010;
pub const PROCESS_VM_WRITE: u32 = 0x0020;
pub const PROCESS_SUSPEND_RESUME: u32 = 0x0800;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

/// The rights a process handle needs for the target's control port (the server's check in
/// `DECL_HANDLER(vmm_task_port)`, K5.8): with them, Windows already lets the holder write the
/// target's memory, change its protections, start threads in it and suspend it, which is what the
/// control port allows. Writes through a handle without them take the request path.
pub const CONTROL_ACCESS: u32 =
    PROCESS_VM_WRITE | PROCESS_VM_OPERATION | PROCESS_CREATE_THREAD | PROCESS_SUSPEND_RESUME;

/// Whether a handle with `access` gets the control port.
pub const fn has_control(access: u32) -> bool {
    access & CONTROL_ACCESS == CONTROL_ACCESS
}

/// The pseudo handle of the current process (`GetCurrentProcess()`), as a 32-bit handle value.
pub const CURRENT_PROCESS: u32 = 0xffff_ffff;

// ---------------------------------------------------------------- Mach

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MsgHeader {
    bits: u32,
    size: u32,
    remote: u32,
    local: u32,
    voucher: u32,
    id: i32,
}

/// The server's message (`vmm_send_task_port` in server/mach.c): one port descriptor and the
/// handle, the kind and the target's Unix pid.
#[repr(C, packed(4))]
#[derive(Clone, Copy, Default)]
struct PortMsg {
    header: MsgHeader,
    count: u32,
    name: u32,
    pad1: u32,
    pad2: u16,
    disposition: u8,
    kind: u8,
    handle: u32,
    write: u32,
    unix_pid: i32,
    pad: u32,
}

/// What a receive needs room for: the message and the largest trailer.
#[repr(C, packed(4))]
#[derive(Clone, Copy)]
struct RecvBuf {
    msg: PortMsg,
    trailer: [u8; 96],
}

pub const MSG_ID: i32 = 0x6d76_6d54; // "vmmT"
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_TYPE_PORT_SEND: u8 = 17;
const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_RCV_TIMEOUT: i32 = 0x100;
const MACH_RCV_LARGE: i32 = 4;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_vm_read_overwrite(task: u32, addr: u64, size: u64, data: u64, out: *mut u64) -> i32;
    fn mach_vm_write(task: u32, addr: u64, data: usize, count: u32) -> i32;
    fn thread_create(task: u32, thread: *mut u32) -> i32;
    fn thread_terminate(thread: u32) -> i32;
    fn mach_port_allocate(task: u32, right: u32, name: *mut u32) -> i32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn mach_msg(
        msg: *mut MsgHeader,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
    fn mach_msg_destroy(msg: *mut MsgHeader);
    fn pid_for_task(task: u32, pid: *mut i32) -> i32;
}

#[cfg(target_os = "linux")]
use nomach::*;

/// The Linux test host (crate::host) has no task ports: every Mach call fails
/// (`KERN_FAILURE`), so every read, write and port fetch takes the request path, the module's
/// fallback for any Mach failure. The names and signatures are libSystem's, so the callers are
/// the Darwin code unchanged.
#[cfg(target_os = "linux")]
#[allow(non_upper_case_globals, reason = "libSystem's names")]
mod nomach {
    use super::MsgHeader;
    const KERN_FAILURE: i32 = 5;
    /// `MACH_PORT_NULL`.
    pub static mach_task_self_: u32 = 0;
    // SAFETY (all below): no preconditions; each only fails.
    pub unsafe fn mach_vm_read_overwrite(_: u32, _: u64, _: u64, _: u64, _: *mut u64) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn mach_vm_write(_: u32, _: u64, _: usize, _: u32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn thread_create(_: u32, _: *mut u32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn thread_terminate(_: u32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn mach_port_allocate(_: u32, _: u32, _: *mut u32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn mach_port_deallocate(_: u32, _: u32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn mach_port_mod_refs(_: u32, _: u32, _: u32, _: i32) -> i32 {
        KERN_FAILURE
    }
    pub unsafe fn mach_msg(
        _: *mut MsgHeader,
        _: i32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
        _: u32,
    ) -> i32 {
        // MACH_RCV_TIMED_OUT: an empty queue
        0x1000_4003
    }
    pub unsafe fn mach_msg_destroy(_: *mut MsgHeader) {}
    pub unsafe fn pid_for_task(_: u32, _: *mut i32) -> i32 {
        KERN_FAILURE
    }
}

#[cfg(target_os = "macos")]
fn task_self() -> u32 {
    // SAFETY: libSystem's initialised global.
    unsafe { mach_task_self_ }
}

#[cfg(target_os = "linux")]
fn task_self() -> u32 {
    mach_task_self_
}

// ---------------------------------------------------------------- features and counters

pub fn features() -> u32 {
    crate::section::vmm_sec_features()
}

fn mem_on() -> bool {
    let f = features();
    f & crate::section::SEC_XP_MEM != 0
}

fn info_on() -> bool {
    features() & crate::section::SEC_XP_INFO != 0
}

fn verify() -> bool {
    features() & crate::section::SEC_VERIFY != 0
}

fn bump(which: usize) {
    crate::section::vmm_sec_count(which as u32, 1);
}

use crate::section::ctr;

// ---------------------------------------------------------------- the handle's identity

/// A process handle's mirror identity: index, generation, object, access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ident {
    pub index: u32,
    pub hgen: u32,
    pub obj: u64,
    pub access: u32,
}

impl Ident {
    /// Packed for C (`token`): the object and the generation's low 16 bits (0: none).
    pub fn token(self) -> u64 {
        (self.obj << 16) | (self.hgen as u64 & 0xffff)
    }
}

/// The identity of a live, placed process handle of this process (not a pseudo handle).
pub fn ident(handle: u32) -> Option<Ident> {
    if handle as i32 >= -6 && (handle as i32) < 0 {
        return None;
    }
    let e = crate::obj::live(handle)?;
    if e.ty != ty::PROCESS || e.obj == 0 {
        return None;
    }
    Some(Ident {
        index: (handle >> 2).wrapping_sub(1),
        hgen: e.hgen,
        obj: e.obj,
        access: e.access & !crate::obj::layout::ACCESS_RESERVED,
    })
}

// ---------------------------------------------------------------- the cache

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Ent {
    used: bool,
    index: u32,
    hgen: u32,
    obj: u64,
    /// The task port (0: none yet), and whether it is the control port.
    port: u32,
    write: bool,
    unix_pid: i32,
    /// `get_process_info`'s lasting answers (peb 0: none yet).
    peb: u64,
    machine: u16,
    pid: u32,
    ppid: u32,
    /// Fetches the server refused (the target not traced yet, a dead process): after
    /// `MAX_FAILS`, this handle takes the request path without asking again.
    fails: u8,
    /// Verify mode asked the server for this handle's control port without the rights (K5.8).
    deny_checked: bool,
    stamp: u64,
}

const MAX_FAILS: u8 = 3;

const N: usize = 32;

struct Cache {
    e: [Ent; N],
    tick: u64,
}

struct Locked {
    lock: crate::sync::lock::Lock,
    cache: UnsafeCell<Cache>,
}

// SAFETY: the cache is only reached through `with_cache`, under the lock.
unsafe impl Sync for Locked {}

const EMPTY: Ent = Ent {
    used: false,
    index: 0,
    hgen: 0,
    obj: 0,
    port: 0,
    write: false,
    unix_pid: 0,
    peb: 0,
    machine: 0,
    pid: 0,
    ppid: 0,
    fails: 0,
    deny_checked: false,
    stamp: 0,
};

static CACHE: Locked = Locked {
    lock: crate::sync::lock::Lock::new(),
    cache: UnsafeCell::new(Cache {
        e: [EMPTY; N],
        tick: 0,
    }),
};

impl Cache {
    fn find(&mut self, id: Ident) -> Option<usize> {
        let i = self
            .e
            .iter()
            .position(|e| e.used && e.index == id.index && e.hgen == id.hgen && e.obj == id.obj)?;
        self.tick += 1;
        self.e[i].stamp = self.tick;
        Some(i)
    }

    /// The entry of `id`, made when missing (the least recently used one goes; its port is
    /// given back: callers use ports only with the lock held).
    fn slot(&mut self, id: Ident) -> usize {
        if let Some(i) = self.find(id) {
            return i;
        }
        let i = self.e.iter().position(|e| !e.used).unwrap_or_else(|| {
            (0..N)
                .min_by_key(|&i| self.e[i].stamp)
                .expect("non-empty cache")
        });
        drop_port(&mut self.e[i]);
        self.tick += 1;
        self.e[i] = Ent {
            used: true,
            index: id.index,
            hgen: id.hgen,
            obj: id.obj,
            stamp: self.tick,
            ..Ent::default()
        };
        i
    }
}

fn drop_port(e: &mut Ent) {
    if e.port != 0 {
        // SAFETY: our own send right (one user reference per entry).
        unsafe { mach_port_deallocate(task_self(), e.port) };
        e.port = 0;
    }
}

/// Runs `f` on the cache with every signal blocked (a thread suspended while holding the lock
/// would stall the process's other threads' cross-process calls).
fn with_cache<R>(f: impl FnOnce(&mut Cache) -> R) -> R {
    let _b = crate::sig::Blocked::new();
    CACHE.lock.lock();
    // SAFETY: the lock is held; nothing inside calls back into the cache.
    let r = f(unsafe { &mut *CACHE.cache.get() });
    CACHE.lock.unlock();
    r
}

// ---------------------------------------------------------------- reads and writes

/// Outcomes for ntdll.
pub const XP_DONE: i32 = 0;
/// (K5.7: ask for the task's read port. No longer returned since K5.8: no read port is handed out.)
pub const XP_FETCH: i32 = 1;
/// Ask for the control port (the handle has [`CONTROL_ACCESS`]: one fetch serves both).
pub const XP_FETCH_WRITE: i32 = 2;
pub const XP_SERVER: i32 = -1;
/// Verify mode: ask the server for the control port of this handle, which lacks the thread
/// rights, to see it refused (`vmm_xp_deny_probe` in ntdll), then take the request path.
pub const XP_DENY_PROBE: i32 = 3;

/// The handle's identity when it has the access `need`.
fn eligible(handle: u64, need: u32) -> Option<Ident> {
    if !mem_on() {
        return None;
    }
    let id = ident(handle as u32)?;
    (id.access & need == need).then_some(id)
}

/// Copies up to this size are made with the cache locked and signals blocked (about 10 us at
/// most); larger ones take a reference to the port under the lock and copy without it (K5.8).
pub const LOCKED_MAX: u64 = 64 * 1024;

/// Runs `op` on the port for `id` (a control port when `write`) for a copy of `size` bytes, or
/// answers what to do instead. Small copies run under the cache lock; larger ones on a send
/// reference of their own, so a long copy neither holds the lock nor keeps signals blocked (the
/// entry may be dropped meanwhile: the reference keeps the name valid; a target that exited makes
/// it a dead name, whose copy fails and takes the request path).
fn with_port(id: Ident, write: bool, size: u64, op: impl FnOnce(u32) -> i32) -> i32 {
    if size <= LOCKED_MAX {
        return with_cache(|c| match port_for(c, id, write) {
            Ok(p) => op(p),
            Err(r) => r,
        });
    }
    let port = with_cache(|c| {
        let p = port_for(c, id, write)?;
        // SAFETY: one more user reference on a send right of ours.
        if unsafe { mach_port_mod_refs(task_self(), p, MACH_PORT_RIGHT_SEND, 1) } != 0 {
            return Err(XP_SERVER);
        }
        Ok(p)
    });
    let port = match port {
        Ok(p) => p,
        Err(r) => return r,
    };
    bump(ctr::XP_UNLOCKED);
    // A thread ended (NtTerminateThread of another thread, which Wine carries out with a signal
    // at any point) during this copy never drops the reference below: the port name keeps one
    // user reference too many, so it stays allocated in this process after the entry gives its
    // own up, until the process exits. That costs one name (a dead name once the target exits),
    // no wrong access: the cache never hands the name out again once the entry dropped it, and a
    // later fetch for the same target gets a new name or the same name with its own reference.
    // Not fixed: the window is one copy of more than `LOCKED_MAX` bytes, the leak is bounded by
    // the number of such kills, and blocking signals here is what K5.8 removed on purpose.
    let r = op(port);
    // SAFETY: the reference taken above.
    unsafe { mach_port_deallocate(task_self(), port) };
    r
}

const MACH_PORT_RIGHT_SEND: u32 = 0;

/// The port to use for `id` (a control port when `write`), or what to do instead. Only handles
/// with [`CONTROL_ACCESS`] get a port (the control port; one fetch serves reads and writes).
fn port_for(c: &mut Cache, id: Ident, write: bool) -> Result<u32, i32> {
    if !has_control(id.access) {
        return Err(XP_SERVER);
    }
    let fetch = XP_FETCH_WRITE;
    let Some(i) = c.find(id) else {
        bump(ctr::XP_FETCH);
        return Err(fetch);
    };
    let e = c.e[i];
    if e.port != 0 && (e.write || !write) {
        return Ok(e.port);
    }
    if e.fails >= MAX_FAILS {
        return Err(XP_SERVER);
    }
    bump(ctr::XP_FETCH);
    Err(fetch)
}

/// `NtReadVirtualMemory(handle, addr, buf, size)` of another process: `XP_DONE` (all `size`
/// bytes read), `XP_FETCH`/`XP_FETCH_WRITE` (ask the server for the port, then call again),
/// `XP_SERVER`, or (below -1) the NTSTATUS the server answers for a read the target's range fails
/// (nothing copied).
///
/// # Safety
/// `buf` is the caller's buffer of `size` bytes (a bad one only fails the Mach call).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_xp_read(handle: u64, addr: u64, buf: *mut u8, size: u64) -> i32 {
    if deny_probe_due(handle) {
        return XP_DENY_PROBE;
    }
    // SAFETY: caller contract.
    unsafe { read_port(handle, addr, buf, size) }
}

/// [`vmm_xp_read`] without verify mode's refusal check: for the read-back of
/// [`vmm_xp_write_check`], which has no way to make the check. (K5.8 called `vmm_xp_read` there:
/// after a server write the read-back was a handle's first read on the x64 and i386 sides, took
/// the once-per-handle check and dropped its `XP_DENY_PROBE`, so those sides never made one.)
///
/// # Safety
/// As [`vmm_xp_read`].
unsafe fn read_port(handle: u64, addr: u64, buf: *mut u8, size: u64) -> i32 {
    let Some(id) = eligible(handle, PROCESS_VM_READ | CONTROL_ACCESS) else {
        return XP_SERVER;
    };
    if size == 0 {
        return XP_SERVER;
    }
    with_port(id, false, size, |port| {
        let mut got = 0u64;
        // SAFETY: a Mach call into our own buffer (the kernel checks it; no fault here).
        let kr = unsafe { mach_vm_read_overwrite(port, addr, size, buf as u64, &mut got) };
        if kr == 0 && got == size {
            bump(ctr::XP_READ);
            return XP_DONE;
        }
        // Firefox's broker reads 32 bytes of unmapped child memory ~1.4 k times per start: the
        // server's own read fails the same way. When the same read into a buffer of ours fails
        // with the same error (so the target's range, not the caller's buffer, is the cause),
        // the answer is the server's status for it (`mach_set_error`; no byte is copied).
        if let Some(st) = source_error(kr)
            && size as usize <= SCRATCH
        {
            let mut scratch = [0u8; SCRATCH];
            let mut n = 0u64;
            // SAFETY: a Mach call into a local buffer of at least `size` bytes.
            let again = unsafe {
                mach_vm_read_overwrite(port, addr, size, scratch.as_mut_ptr() as u64, &mut n)
            };
            if again == kr {
                bump(ctr::XP_READ_FAIL);
                return st as i32;
            }
        }
        bump(ctr::XP_FAIL);
        XP_SERVER
    })
}

/// Reads failed in the target answered in the process up to this size.
const SCRATCH: usize = 4096;
const KERN_PROTECTION_FAILURE: i32 = 2;
const KERN_INVALID_ADDRESS: i32 = 1;
pub const STATUS_ACCESS_VIOLATION: u32 = 0xc000_0005;
pub const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;

/// The server's status for a failed read (server/mach.c `mach_set_error`) of the kinds that come
/// from the target's address range.
fn source_error(kr: i32) -> Option<u32> {
    match kr {
        KERN_INVALID_ADDRESS => Some(STATUS_ACCESS_VIOLATION),
        KERN_PROTECTION_FAILURE => Some(STATUS_ACCESS_DENIED),
        _ => None,
    }
}

/// `NtWriteVirtualMemory(handle, addr, buf, size)` of another process, as [`vmm_xp_read`]
/// (the control port: the handle needs [`CONTROL_ACCESS`]; with `PROCESS_VM_WRITE` alone the
/// server writes). A failed write may have written part of the range:
/// the request path writes it all again (the server's own call does the same on its retry).
/// Verify mode writes through the server only (and reads back, [`vmm_xp_write_check`]).
///
/// # Safety
/// `buf` is the caller's buffer of `size` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_xp_write(handle: u64, addr: u64, buf: *const u8, size: u64) -> i32 {
    let Some(id) = eligible(handle, CONTROL_ACCESS) else {
        return XP_SERVER;
    };
    if size == 0 || size > u32::MAX as u64 || verify() {
        return XP_SERVER;
    }
    with_port(id, true, size, |port| {
        // SAFETY: a Mach call reading our own buffer.
        let kr = unsafe { mach_vm_write(port, addr, buf as usize, size as u32) };
        if kr == 0 {
            bump(ctr::XP_WRITE);
            XP_DONE
        } else {
            bump(ctr::XP_FAIL);
            XP_SERVER
        }
    })
}

/// Verify mode: after the server wrote `size` bytes of `buf` at `addr`, reads them back through
/// the port and compares.
///
/// # Safety
/// `buf` holds `size` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_xp_write_check(handle: u64, addr: u64, buf: *const u8, size: u64) {
    if !verify() || size == 0 || size > 4096 {
        return;
    }
    let mut back = [0u8; 4096];
    // SAFETY: a local buffer of at least `size` bytes.
    if unsafe { read_port(handle, addr, back.as_mut_ptr(), size) } != XP_DONE {
        return;
    }
    // SAFETY: caller contract.
    let src = unsafe { core::slice::from_raw_parts(buf, size as usize) };
    note(&back[..size as usize] == src);
}

/// Verify mode's outcome of one comparison (a read made both ways, a write read back).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_note(same: i32) {
    bump(if same != 0 {
        ctr::XP_SAME
    } else {
        ctr::XP_DIFF
    });
    crate::section::vmm_sec_count(ctr::VERIFY as u32, same);
}

fn note(same: bool) {
    vmm_xp_note(same as i32);
}

/// Whether verify mode is on (ntdll makes both reads then).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_verify() -> i32 {
    (mem_on() && verify()) as i32
}

// ---------------------------------------------------------------- the port from the server

static RECV: AtomicU32 = AtomicU32::new(0);

/// This process's receive right for the server's port messages (0: none; made on first use).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_port() -> u32 {
    let p = RECV.load(Ordering::Acquire);
    if p != 0 {
        return p;
    }
    let mut name = 0u32;
    // SAFETY: a new receive right in our own space.
    if unsafe { mach_port_allocate(task_self(), MACH_PORT_RIGHT_RECEIVE, &mut name) } != 0 {
        return 0;
    }
    match RECV.compare_exchange(0, name, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => name,
        Err(other) => {
            // another thread made one first
            // SAFETY: the right just made, unused.
            unsafe {
                libc_mod_refs_receive(name);
            }
            other
        }
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_port_mod_refs(task: u32, name: u32, right: u32, delta: i32) -> i32;
}

/// Destroys a receive right of ours.
unsafe fn libc_mod_refs_receive(name: u32) {
    // SAFETY: caller contract (our own unused receive right).
    unsafe { mach_port_mod_refs(task_self(), name, MACH_PORT_RIGHT_RECEIVE, -1) };
}

/// One queued message (None: the queue is empty).
fn receive() -> Option<PortMsg> {
    let port = RECV.load(Ordering::Acquire);
    if port == 0 {
        return None;
    }
    let mut buf = RecvBuf {
        msg: PortMsg::default(),
        trailer: [0; 96],
    };
    // SAFETY: a receive into a local buffer of the given size, no wait.
    let kr = unsafe {
        mach_msg(
            &mut buf.msg.header,
            MACH_RCV_MSG | MACH_RCV_TIMEOUT,
            0,
            core::mem::size_of::<RecvBuf>() as u32,
            port,
            0,
            0,
        )
    };
    if kr != 0 {
        // MACH_RCV_TOO_LARGE leaves the message queued without MACH_RCV_LARGE: take it to drop it
        if kr == 0x1000_4004 {
            let mut big = [0u64; 512];
            // SAFETY: a receive into a local buffer of the given size.
            let kr = unsafe {
                mach_msg(
                    big.as_mut_ptr().cast(),
                    MACH_RCV_MSG | MACH_RCV_TIMEOUT | MACH_RCV_LARGE,
                    0,
                    (big.len() * 8) as u32,
                    port,
                    0,
                    0,
                )
            };
            if kr == 0 {
                // SAFETY: a message just received into `big`.
                unsafe { mach_msg_destroy(big.as_mut_ptr().cast()) };
            }
            return Some(PortMsg::default());
        }
        return None;
    }
    let m = buf.msg;
    let ok = m.header.id == MSG_ID
        && m.header.bits & MACH_MSGH_BITS_COMPLEX != 0
        && { m.count } == 1
        && m.kind == MACH_MSG_PORT_DESCRIPTOR
        && m.disposition == MACH_MSG_TYPE_PORT_SEND
        && m.header.size as usize >= core::mem::size_of::<PortMsg>();
    if !ok {
        // SAFETY: the message just received.
        unsafe { mach_msg_destroy(&mut buf.msg.header) };
        return Some(PortMsg::default());
    }
    Some(m)
}

/// Before a request: drops messages left by a fetch that was cut short.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_drain() {
    while let Some(m) = receive() {
        if m.header.id == MSG_ID && { m.name } != 0 {
            // SAFETY: a send right we received.
            unsafe { mach_port_deallocate(task_self(), m.name) };
        }
    }
}

/// The handle's identity before a request about it (0: not a mirrored process handle).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_token(handle: u64) -> u64 {
    ident(handle as u32).map_or(0, |id| id.token())
}

/// The identity read now, when it is the one read before the request (`token`): the handle
/// named the same object throughout.
fn same_ident(handle: u64, token: u64) -> Option<Ident> {
    let id = ident(handle as u32)?;
    (token != 0 && id.token() == token).then_some(id)
}

/// A fetch for `id` that brought no port.
fn failed(id: Ident) {
    bump(ctr::XP_FETCH_FAIL);
    with_cache(|c| {
        let i = c.slot(id);
        c.e[i].fails = c.e[i].fails.saturating_add(1);
    });
}

/// After the server answered `vmm_task_port` for `handle` (status `status`, the target's Unix pid
/// `unix_pid`): takes the port from the queue and keeps it with the handle. 1 when kept.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_take(
    handle: u64,
    write: i32,
    token: u64,
    status: u32,
    unix_pid: i32,
) -> i32 {
    let Some(m) = receive() else {
        if let Some(id) = same_ident(handle, token) {
            failed(id);
        }
        return 0;
    };
    let name = m.name;
    let give_back = |name: u32| {
        if name != 0 {
            // SAFETY: a send right we received.
            unsafe { mach_port_deallocate(task_self(), name) };
        }
    };
    let mut pid = 0;
    // SAFETY: plain Mach call on a right we hold.
    let pid_ok = name != 0 && unsafe { pid_for_task(name, &mut pid) } == 0 && pid == unix_pid;
    let Some(id) = same_ident(handle, token) else {
        give_back(name);
        return 0;
    };
    if status != 0 || !pid_ok || write == 0 || { m.handle } != handle as u32 || { m.write } == 0 {
        give_back(name);
        failed(id);
        return 0;
    }
    if verify() {
        rights_check(name, true);
    }
    with_cache(|c| {
        let i = c.slot(id);
        let e = &mut c.e[i];
        // a control port also reads: never replaced by a read port
        if e.port != 0 && e.write && write == 0 {
            give_back(name);
            return 1;
        }
        drop_port(e);
        e.port = name;
        e.write = write != 0;
        e.unix_pid = unix_pid;
        bump(ctr::XP_PORTS);
        1
    })
}

// ---------------------------------------------------------------- verify mode's rights checks (K5.8)

/// Whether `port` can start a thread in its task: a control port can, a read port must not. The
/// thread made (suspended, without state) is ended at once; a thread that cannot be ended counts
/// as wrong too. Counts `xp-rights-ok`/`-bad`.
fn rights_check(port: u32, control: bool) {
    let mut t = 0u32;
    // SAFETY: plain Mach calls on a right we hold; the new thread never ran.
    let made = unsafe { thread_create(port, &mut t) } == 0;
    // a thread made but not ended would stay in the target (suspended): that is wrong too (K5.9)
    let mut ended = true;
    if made {
        // SAFETY: the thread just made, and our send right to it.
        unsafe {
            ended = thread_terminate(t) == 0;
            mach_port_deallocate(task_self(), t);
        }
    }
    bump(if made == control && ended {
        ctr::XP_RIGHTS_OK
    } else {
        ctr::XP_RIGHTS_BAD
    });
}

/// Whether a handle with `access` is one verify mode asks the control port for to see the server
/// refuse it: it may write (`PROCESS_VM_WRITE`) but lacks the other control rights.
pub const fn deny_case(access: u32) -> bool {
    access & PROCESS_VM_WRITE != 0 && !has_control(access)
}

/// Verify mode: whether a read through `handle` should first ask the server for the control port
/// (`vmm_task_port` with write 1) and report the answer through [`vmm_xp_deny_note`]: once per
/// handle that may write without the control rights.
fn deny_probe_due(handle: u64) -> bool {
    if !mem_on() || !verify() {
        return false;
    }
    let Some(id) = ident(handle as u32) else {
        return false;
    };
    if !deny_case(id.access) {
        return false;
    }
    with_cache(|c| {
        let i = c.slot(id);
        let e = &mut c.e[i];
        !core::mem::replace(&mut e.deny_checked, true)
    })
}

/// Verify mode: the server answered `status` to a control-port request without the rights. Right
/// when it refused (`STATUS_ACCESS_DENIED`) and sent no port (any port that came is given back).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_deny_note(status: u32) {
    let mut got = false;
    while let Some(m) = receive() {
        if m.header.id == MSG_ID && { m.name } != 0 {
            got = true;
            // SAFETY: a send right we received.
            unsafe { mach_port_deallocate(task_self(), m.name) };
        }
    }
    bump(if !got && status == STATUS_ACCESS_DENIED {
        ctr::XP_DENY_OK
    } else {
        ctr::XP_DENY_BAD
    });
}

// ---------------------------------------------------------------- the code check's PEB word (K5.9)

/// The target's "untracked code" word: the 64-bit PEB's `SpareUlongs[2]` (next to engine patch
/// arm64/0019's nonce at 0x348). Kept by the target's x86 emulator (`vmmate_x86::jit::codeword`)
/// or, in a process that runs no x86 code, by its ntdll at start.
pub const CODE_WORD_OFFSET: u64 = 0x34c;
/// The word's value that lets a writer skip the code check (`vmmate_x86::jit::codeword::CLEAN`).
pub const CODE_CLEAN: u32 = 0x4b59_0000;

fn code_on() -> bool {
    features() & crate::section::SEC_XP_CODE != 0
}

/// After a write into another process that fully succeeded on its first try: whether arm64/0019's
/// code check (`vmm_is_code`, an APC into the target, then the notice) can be skipped, from the
/// target's PEB word at `peb + 0x34c` read through the control port this process holds for
/// `handle`. 1: skip; 2: verify mode, the word is clean, check anyway and report the result
/// through [`vmm_xp_code_note`]; 0: check (the word not clean, no port, unreadable, the switch
/// off). The read follows the write: a target that published the word clean had every page with
/// live translations write-protected when the write was made (it would have failed there).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_code_word(handle: u64, peb: u64) -> i32 {
    if !code_on() || peb == 0 {
        return 0;
    }
    let Some(id) = ident(handle as u32).filter(|id| has_control(id.access)) else {
        bump(ctr::XP_CODE_CHECK);
        return 0;
    };
    let mut word = 0u32;
    let r = with_cache(|c| {
        // only a port this process already holds (the write just used it): no fetch here
        let i = c.find(id)?;
        let e = c.e[i];
        if e.port == 0 || !e.write {
            return None;
        }
        let mut got = 0u64;
        // SAFETY: a Mach read into a local word.
        let kr = unsafe {
            mach_vm_read_overwrite(
                e.port,
                peb + CODE_WORD_OFFSET,
                4,
                &mut word as *mut u32 as u64,
                &mut got,
            )
        };
        Some(kr == 0 && got == 4)
    });
    if r != Some(true) || word != CODE_CLEAN {
        bump(ctr::XP_CODE_CHECK);
        return 0;
    }
    if verify() {
        return 2;
    }
    bump(ctr::XP_CODE_SKIP);
    1
}

/// Verify mode: the code check ran after the word said clean (`vmm_xp_code_word` 2) and found
/// code in the written range (`is_code` 1). Not an error (the target's pages there were
/// write-protected or never translated): it counts the cleared writes into executable memory.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_code_note(is_code: i32) {
    bump(if is_code != 0 {
        ctr::XP_CODE_CLEAN_EXEC
    } else {
        ctr::XP_CODE_SKIP
    });
}

// ---------------------------------------------------------------- this process's own object

/// This process's object address in the server (0: not learned yet), and objects known not to
/// be it. While the process runs, the server keeps its object: no other object can have its
/// address, so both facts stay true for the process's life.
static SELF_OBJ: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
const OTHERS: usize = 16;
static NOT_SELF: [core::sync::atomic::AtomicU64; OTHERS] =
    [const { core::sync::atomic::AtomicU64::new(0) }; OTHERS];
static NOT_SELF_NEXT: AtomicU32 = AtomicU32::new(0);

/// Whether `obj` (a process object) is this process: None when not known yet.
pub fn obj_is_self(obj: u64) -> Option<bool> {
    let s = SELF_OBJ.load(Ordering::Acquire);
    if s != 0 {
        return Some(s == obj);
    }
    NOT_SELF
        .iter()
        .any(|o| o.load(Ordering::Relaxed) == obj)
        .then_some(false)
}

/// Whether `handle` names this process (None: unknown, the server compares). Pseudo handles
/// other than the current process's are left to Wine.
pub fn handle_is_self(handle: u32) -> Option<bool> {
    if !info_on() {
        return None;
    }
    if handle == CURRENT_PROCESS {
        return Some(true);
    }
    if handle as i32 >= -6 && (handle as i32) < 0 {
        return None;
    }
    let e = crate::obj::live(handle)?;
    if e.obj == 0 {
        return None;
    }
    if e.ty != ty::PROCESS {
        // the current process is a process object
        return (e.ty != ty::OTHER).then_some(false);
    }
    obj_is_self(e.obj)
}

/// ntdll's `vmm_is_self` (patch arm64/0019): 1 this process, 0 another object, -1 unknown.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_obj_self(handle: u64) -> i32 {
    match handle_is_self(handle as u32) {
        Some(s) => {
            bump(ctr::XP_SELF);
            s as i32
        }
        None => -1,
    }
}

/// After the server compared the current process with `handle` (identity `token` read before;
/// `same`: STATUS_SUCCESS, else STATUS_NOT_SAME_OBJECT), learns the answer.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_obj_self_note(handle: u64, token: u64, same: i32) {
    let Some(id) = same_ident(handle, token) else {
        return;
    };
    if same != 0 {
        SELF_OBJ.store(id.obj, Ordering::Release);
    } else if obj_is_self(id.obj).is_none() {
        let i = NOT_SELF_NEXT.fetch_add(1, Ordering::Relaxed) as usize % OTHERS;
        NOT_SELF[i].store(id.obj, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------- lasting process facts

/// After the server's `get_process_info` for `handle` (identity `token` read before it): keeps
/// what cannot change while the process lives. `peb` 0 (a child not started yet) keeps nothing.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_info_put(
    handle: u64,
    token: u64,
    peb: u64,
    machine: u16,
    pid: u32,
    ppid: u32,
) {
    if !info_on() || peb == 0 {
        return;
    }
    let Some(id) = same_ident(handle, token) else {
        return;
    };
    with_cache(|c| {
        let i = c.slot(id);
        let e = &mut c.e[i];
        e.peb = peb;
        e.machine = machine;
        e.pid = pid;
        e.ppid = ppid;
    });
}

/// The kept PEB address and machine of the process `handle` names when the handle has
/// `PROCESS_QUERY_LIMITED_INFORMATION` (the server's check). 1: found.
///
/// # Safety
/// The out pointers are writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_xp_info_get(handle: u64, peb: *mut u64, machine: *mut u16) -> i32 {
    if !info_on() || verify() {
        return 0;
    }
    let Some(id) = ident(handle as u32) else {
        return 0;
    };
    if id.access & PROCESS_QUERY_LIMITED_INFORMATION == 0 {
        return 0;
    }
    with_cache(|c| {
        let Some(i) = c.find(id) else { return 0 };
        let e = c.e[i];
        if e.peb == 0 {
            return 0;
        }
        bump(ctr::XP_INFO);
        // SAFETY: caller contract.
        unsafe {
            *peb = e.peb;
            *machine = e.machine;
        }
        1
    })
}

/// Verify mode: the server answered `peb`/`machine` for `handle`; compares the kept facts.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_xp_info_check(handle: u64, peb: u64, machine: u16) {
    if !info_on() || !verify() {
        return;
    }
    let Some(id) = ident(handle as u32) else {
        return;
    };
    let kept = with_cache(|c| c.find(id).map(|i| (c.e[i].peb, c.e[i].machine)));
    if let Some((p, m)) = kept
        && p != 0
    {
        note(p == peb && m == machine);
    }
}

/// The cache's state, for tests.
#[cfg(test)]
fn entries() -> usize {
    with_cache(|c| c.e.iter().filter(|e| e.used).count())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_message_has_the_servers_layout() {
        // header 24, body 4, port descriptor 12, then handle, kind, Unix pid, pad
        assert_eq!(core::mem::size_of::<MsgHeader>(), 24);
        assert_eq!(core::mem::size_of::<PortMsg>(), 56);
        assert_eq!(core::mem::offset_of!(PortMsg, name), 28);
        assert_eq!(core::mem::offset_of!(PortMsg, disposition), 38);
        assert_eq!(core::mem::offset_of!(PortMsg, handle), 40);
        assert_eq!(core::mem::offset_of!(PortMsg, unix_pid), 48);
    }

    #[test]
    fn the_cache_keys_by_handle_identity() {
        let a = Ident {
            index: 3,
            hgen: 7,
            obj: 0x1000,
            access: PROCESS_VM_READ,
        };
        let mut c = Cache {
            e: [Ent::default(); N],
            tick: 0,
        };
        let i = c.slot(a);
        c.e[i].peb = 0x7ff0_0000;
        assert_eq!(c.find(a), Some(i));
        // the index reused for another handle: another generation, a miss
        assert_eq!(c.find(Ident { hgen: 8, ..a }), None);
        assert_eq!(c.find(Ident { obj: 0x2000, ..a }), None);
        // full: the least recently used entry goes
        for k in 0..N as u32 {
            c.slot(Ident {
                index: 100 + k,
                ..a
            });
        }
        assert_eq!(c.find(a), None);
        assert_eq!(c.e.iter().filter(|e| e.used).count(), N);
    }

    #[test]
    fn tokens_change_with_the_handle() {
        let a = Ident {
            index: 3,
            hgen: 7,
            obj: 0x1000,
            access: 0,
        };
        assert_ne!(a.token(), Ident { hgen: 8, ..a }.token());
        assert_ne!(a.token(), Ident { obj: 0x1010, ..a }.token());
        assert_ne!(a.token(), 0);
        let _ = entries();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_port_message_round_trips_through_our_own_port() {
        // the server's message, sent here to ourselves: a send right to our own task
        let port = vmm_xp_port();
        assert_ne!(port, 0);
        assert_eq!(vmm_xp_port(), port, "one receive right per process");
        vmm_xp_drain();
        let mut m = PortMsg {
            header: MsgHeader {
                bits: MACH_MSGH_BITS_COMPLEX | 20, // remote: MACH_MSG_TYPE_MAKE_SEND
                size: core::mem::size_of::<PortMsg>() as u32,
                remote: port,
                local: 0,
                voucher: 0,
                id: MSG_ID,
            },
            count: 1,
            name: task_self(),
            pad1: 0,
            pad2: 0,
            disposition: 19, // MACH_MSG_TYPE_COPY_SEND
            kind: MACH_MSG_PORT_DESCRIPTOR,
            handle: 0x40,
            write: 1,
            unix_pid: 0,
            pad: 0,
        };
        // SAFETY: a send of a local message to our own port.
        let kr = unsafe {
            mach_msg(
                &mut m.header,
                1, // MACH_SEND_MSG
                m.header.size,
                0,
                0,
                0,
                0,
            )
        };
        assert_eq!(kr, 0);
        let got = receive().expect("queued");
        assert_eq!({ got.handle }, 0x40);
        assert_eq!({ got.write }, 1);
        let mut pid = 0;
        // SAFETY: a right we hold.
        assert_eq!(unsafe { pid_for_task(got.name, &mut pid) }, 0);
        // SAFETY: plain libc call.
        assert_eq!(pid, unsafe { libc::getpid() });
        // a read through it, as through a target's port
        let src = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let mut dst = [0u8; 8];
        let mut n = 0u64;
        // SAFETY: local buffers.
        let kr = unsafe {
            mach_vm_read_overwrite(
                got.name,
                src.as_ptr() as u64,
                8,
                dst.as_mut_ptr() as u64,
                &mut n,
            )
        };
        assert_eq!((kr, n, dst), (0, 8, src));
        // SAFETY: the right we received.
        unsafe { mach_port_deallocate(task_self(), got.name) };
        assert!(receive().is_none());
    }

    #[test]
    fn the_control_port_needs_every_control_right() {
        let all = 0x001f_ffff;
        assert!(has_control(all));
        assert!(has_control(CONTROL_ACCESS));
        // a write-only handle, and a debugger-less writer (read + write + operation)
        for a in [
            PROCESS_VM_WRITE,
            PROCESS_VM_READ | PROCESS_VM_WRITE,
            PROCESS_VM_READ | PROCESS_VM_WRITE | PROCESS_VM_OPERATION,
            CONTROL_ACCESS & !PROCESS_CREATE_THREAD,
            CONTROL_ACCESS & !PROCESS_SUSPEND_RESUME,
            CONTROL_ACCESS & !PROCESS_VM_OPERATION,
            CONTROL_ACCESS & !PROCESS_VM_WRITE,
        ] {
            assert!(!has_control(a), "{a:#x}");
        }
        assert!(deny_case(PROCESS_VM_READ | PROCESS_VM_WRITE));
        assert!(!deny_case(PROCESS_VM_READ));
        assert!(!deny_case(all));
    }

    #[test]
    fn a_write_only_handle_neither_fetches_nor_writes_the_control_port() {
        let id = Ident {
            index: 5,
            hgen: 1,
            obj: 0x5000,
            access: PROCESS_VM_READ | PROCESS_VM_WRITE,
        };
        let mut c = Cache {
            e: [Ent::default(); N],
            tick: 0,
        };
        // no port at all for a handle without the thread rights: the server reads and writes
        assert_eq!(port_for(&mut c, id, false), Err(XP_SERVER));
        assert_eq!(port_for(&mut c, id, true), Err(XP_SERVER));
        let full = Ident {
            access: CONTROL_ACCESS | PROCESS_VM_READ,
            ..id
        };
        assert_eq!(port_for(&mut c, full, false), Err(XP_FETCH_WRITE));
        // even an entry with a port (never made for such a handle) is not used
        let i = c.slot(id);
        c.e[i].port = 0x1234;
        assert_eq!(port_for(&mut c, id, false), Err(XP_SERVER));
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn task_get_special_port(task: u32, which: i32, port: *mut u32) -> i32;
        fn mach_port_get_refs(task: u32, name: u32, right: u32, refs: *mut u32) -> i32;
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn a_read_port_cannot_start_a_thread_and_a_control_port_can() {
        let ok = crate::section::counter(ctr::XP_RIGHTS_OK);
        let bad = crate::section::counter(ctr::XP_RIGHTS_BAD);
        let mut read = 0u32;
        // SAFETY: our own task's read port (TASK_READ_PORT = 6).
        let kr = unsafe { task_get_special_port(task_self(), 6, &mut read) };
        assert_eq!(kr, 0);
        rights_check(read, false);
        // the control port: a thread is made (suspended) and ended at once
        rights_check(task_self(), true);
        assert!(crate::section::counter(ctr::XP_RIGHTS_OK) >= ok + 2);
        assert_eq!(crate::section::counter(ctr::XP_RIGHTS_BAD), bad);
        // and the read port still reads
        let src = [9u8; 16];
        let mut dst = [0u8; 16];
        let mut n = 0;
        // SAFETY: local buffers.
        let kr = unsafe {
            mach_vm_read_overwrite(
                read,
                src.as_ptr() as u64,
                16,
                dst.as_mut_ptr() as u64,
                &mut n,
            )
        };
        assert_eq!((kr, dst), (0, src));
        // SAFETY: the right task_get_special_port gave.
        unsafe { mach_port_deallocate(task_self(), read) };
        // (one test: the read port's name and its references are shared within the process)
        large_copies_run_unlocked_on_a_reference_of_their_own();
    }

    #[cfg(target_os = "macos")]
    fn large_copies_run_unlocked_on_a_reference_of_their_own() {
        let id = Ident {
            index: 900,
            hgen: 3,
            obj: 0x9000,
            access: PROCESS_VM_READ | CONTROL_ACCESS,
        };
        let mut read = 0u32;
        // SAFETY: our own task's read port.
        let kr = unsafe { task_get_special_port(task_self(), 6, &mut read) };
        assert_eq!(kr, 0);
        with_cache(|c| {
            let i = c.slot(id);
            c.e[i].port = read;
        });
        let refs = || {
            let mut r = 0u32;
            // SAFETY: a right we hold.
            unsafe { mach_port_get_refs(task_self(), read, MACH_PORT_RIGHT_SEND, &mut r) };
            r
        };
        let before = refs();
        let src = vec![7u8; (LOCKED_MAX as usize) * 2];
        let mut dst = vec![0u8; src.len()];
        let mut during = 0;
        let r = with_port(id, false, src.len() as u64, |p| {
            during = refs();
            let mut n = 0;
            // SAFETY: local buffers.
            unsafe {
                mach_vm_read_overwrite(
                    p,
                    src.as_ptr() as u64,
                    src.len() as u64,
                    dst.as_mut_ptr() as u64,
                    &mut n,
                )
            }
        });
        assert_eq!(r, 0);
        assert_eq!(dst, src);
        assert_eq!(during, before + 1);
        assert_eq!(refs(), before);
        // a small copy runs under the lock
        let r = with_port(id, false, 64, |_| {
            assert!(CACHE.lock.is_held());
            0
        });
        assert_eq!(r, 0);
        with_cache(|c| {
            let i = c.find(id).expect("kept");
            drop_port(&mut c.e[i]);
            c.e[i].used = false;
        });
    }
}
