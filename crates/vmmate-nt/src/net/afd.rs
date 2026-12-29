// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! AFD fast recv (docs/designs/inproc-msgqueue-afd.md §4, block A).
//!
//! A non-blocking `recvfrom` on an empty socket cost two wineserver round trips (`recv_socket`,
//! then `set_async_direct_result`), ~6 us, where Windows' afd.sys takes one kernel call. DDNet's
//! menu spends 41 % of its busy time there (perf-cliff). The wineserver stays the control plane
//! (it decides whether a receive may complete in the process) and the process becomes the data
//! plane (it reads the socket itself).
//!
//! **The table.** Per process, the server creates one POSIX shm object of [`SIZE`] (two 16 KiB
//! pages), sizes it once and unlinks it at once (cring's rules, K9e), maps it and sends the
//! descriptor (request `vmm_sock_fast`, op 0). Page 0 is written by the server only: a 128-byte
//! header line ([`MAGIC`], [`CAP`]) and then one `u32` word per slot, `gen:24 | flags:8`. Page 1
//! is written by the process only: one `u32` counter per slot (`fast_reads`). Server-written and
//! process-written words never share a 128-byte line.
//!
//! **Slots.** One per (process, socket object), allocated lazily by `vmm_sock_fast` op 1 the first
//! time the process does a slow recv on a non-blocking socket handle. The reply carries the slot
//! and its generation; the process keeps them in a side table indexed like the descriptor cache by
//! handle index ([`side`]), cleared wherever the descriptor cache is (ntdll's
//! `remove_fd_from_cache`) and, with K2's handle mirror, checked against the handle's mirror
//! generation on every use. The server frees a slot when the socket dies and bumps its
//! generation, so a stale cached generation never matches.
//!
//! **The word.** The server recomputes it from scratch ([`fast_flags`] over the socket's state)
//! at every state change site and stores it with release order. `FAST` means: non-blocking, no
//! WSAEventSelect/WSAAsyncSelect mask, no queued read, no pending poll naming the socket, not shut
//! down or reset, not a never-connected stream, no urgent byte held, no completion port, a
//! datagram or stream socket, and the server switch on. Bits 2-7 hold the first reason it is not
//! fast ([`reason`]), so the process can count why it went slow. If in doubt the word is 0: the
//! server path, which is always correct.
//!
//! **The fast path** (ntdll `sock_ioctl_recv`): ws2_32's own sync event only (`vmm_sync_event`),
//! no APC, no `force_async`, no MSG_OOB, at most 64 buffers, a slot whose word says `FAST` with
//! the cached generation. Then `fast_reads[slot]` is bumped (before the read), Wine's `try_recv`
//! runs unchanged (the namespace fixup and its tag check stay), and a result that is not an error
//! writes the IOSB through `set_sync_iosb` (the WoW64 32-bit IOSB too). An error (WSAEWOULDBLOCK
//! included) never pended, so it writes nothing and signals nothing, exactly as the server path.
//!
//! **Event-select reconciliation.** The slow `recv_socket` clears `AFD_POLL_READ` from
//! `pending_events` and `reported_events`. A fast read skips that request, so the server compares
//! `fast_reads[slot]` with the value it saw last on every request that reads or changes the
//! socket's event state (`set_socket_event`, `socket_get_events`, `recv_socket`, `send_socket`,
//! `poll_socket`) and, when it moved, clears READ as the skipped requests would have
//! ([`AfdSrv::reads_moved`]). The counter is only a changed/unchanged hint: a process can make its own
//! socket's FD_READ re-arm early or late, which it could do by calling recv anyway.
//!
//! **Trust.** The server reads nothing from the shared object but `fast_reads`, indexed by its own
//! slot numbers, as a hint. Its own state (slot bitmap, generations, last seen counters) lives in
//! a private anonymous mapping ([`AfdSrv`]). A process that writes the words can claim `FAST` for its
//! own sockets, which gains nothing it could not do with `recvmsg` on its own descriptor.
//!
//! **Switches.** On by default (DF3, [`crate::config::DEFAULT_ON`]); `VMMATE_NT_OFF=afdfast` in the
//! wineserver's environment turns the server side off (`vmm_sock_fast` fails and nothing changes);
//! `VMMATE_NT_OFF=afdfast` in the process; `VMMATE_NT_VERIFY=afdfast`:
//! the process takes the slow path but decides first, and a fast decision must meet a server answer
//! of ALERTED on a non-blocking socket ([`vmm_nt_afd_verify`]). Counters: the `afd.*` pseudo
//! columns of `.vmmate-ntstats` and, with `VMMATE_NT_AFD_STATS=1`, a line at exit.
//!
//! Both sides are in this module (the wineserver links vmmate-nt through vmmate-ntmem's
//! staticlib), so one module's tests cover the protocol.

use crate::stats::pseudo;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

/// "MAFD", the header's first word.
pub const MAGIC: u32 = 0x4446_414d;
pub const PAGE: usize = 16384;
/// Bytes of the shm object.
pub const SIZE: usize = 2 * PAGE;
/// The server-written header line.
pub const HDR: usize = 128;
/// Slots per process (the words fill page 0 after the header line).
pub const CAP: u32 = ((PAGE - HDR) / 4) as u32;
pub const WORDS_OFF: usize = HDR;
pub const READS_OFF: usize = PAGE;

/// Word bits.
pub const F_FAST: u32 = 1;
/// Reserved for A3 (datagram sends); never set by block A.
pub const F_SEND_FAST: u32 = 2;
/// With [`F_FAST`] on a stream socket: data is read in the process, but an empty read
/// (WSAEWOULDBLOCK) is redone through the server. Wine sends a non-blocking stream send's
/// remainder in the background (a system APC in the sending thread, run at that thread's next
/// server request); a reader that drains to WSAEWOULDBLOCK without a request lets the remainder
/// sit unsent (ws2_32:sock test_write_events, FD_WRITE after the drain, under the AF_UNIX
/// loopback namespace). Datagram sends have no remainder. Only set together with `F_FAST`, so it
/// never meets a reason.
pub const F_STREAM: u32 = 0x80;
pub const REASON_SHIFT: u32 = 2;
pub const GEN_SHIFT: u32 = 8;
pub const GEN_MASK: u32 = 0x00ff_ffff;

/// The socket's state as the server's C side packs it for [`fast_flags`].
pub mod st {
    pub const NONBLOCKING: u32 = 1;
    /// `mask != 0` (WSAEventSelect / WSAAsyncSelect selection).
    pub const MASK: u32 = 2;
    pub const READQ: u32 = 4;
    pub const WRITEQ: u32 = 8;
    /// A pending poll request names the socket.
    pub const POLL: u32 = 16;
    pub const RD_SHUT: u32 = 32;
    pub const RESET: u32 = 64;
    /// A stream that was never connected (`vmm_never_connected`).
    pub const NEVER_CONN: u32 = 128;
    /// Urgent bytes held by the server (`vmm_oob_pending`).
    pub const OOB: u32 = 256;
    /// The fd has a completion port.
    pub const COMPLETION: u32 = 512;
    pub const DGRAM: u32 = 1024;
    pub const STREAM: u32 = 2048;
    pub const ICMP: u32 = 4096;
    /// No descriptor / not initialised.
    pub const UNINIT: u32 = 8192;
}

/// Why a word is not `FAST` (bits 2-7 of the word); 0 when it is.
pub mod reason {
    pub const OFF: u32 = 1;
    pub const BLOCKING: u32 = 2;
    pub const MASK: u32 = 3;
    pub const READQ: u32 = 4;
    pub const POLL: u32 = 5;
    pub const SHUT: u32 = 6;
    pub const NOTCONN: u32 = 7;
    pub const OOB: u32 = 8;
    pub const COMPLETION: u32 = 9;
    pub const TYPE: u32 = 10;
    pub const DEAD: u32 = 11;
}

/// The word's flags (bits 0-7) for a socket in `state` (pure; the server's one decision).
pub const fn fast_flags(state: u32, on: bool) -> u32 {
    let r = if !on {
        reason::OFF
    } else if state & st::UNINIT != 0 {
        reason::DEAD
    } else if state & (st::DGRAM | st::STREAM) == 0 || state & st::ICMP != 0 {
        reason::TYPE
    } else if state & st::NONBLOCKING == 0 {
        reason::BLOCKING
    } else if state & st::MASK != 0 {
        reason::MASK
    } else if state & st::READQ != 0 {
        reason::READQ
    } else if state & st::POLL != 0 {
        reason::POLL
    } else if state & (st::RD_SHUT | st::RESET) != 0 {
        reason::SHUT
    } else if state & st::NEVER_CONN != 0 && state & st::STREAM != 0 {
        reason::NOTCONN
    } else if state & st::OOB != 0 {
        reason::OOB
    } else if state & st::COMPLETION != 0 {
        reason::COMPLETION
    } else {
        0
    };
    if r != 0 {
        r << REASON_SHIFT
    } else if state & st::STREAM != 0 {
        F_FAST | F_STREAM
    } else {
        F_FAST
    }
}

/// The packed `fast_flags` of [`fast_flags`] for C (server side).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_afd_fast_flags(state: u32, on: i32) -> u32 {
    fast_flags(state, on != 0)
}

#[inline]
pub const fn word(r#gen: u32, flags: u32) -> u32 {
    (r#gen & GEN_MASK) << GEN_SHIFT | (flags & 0xff)
}

/// The next generation after `g` (24 bits, never 0: a zero word means "never published").
#[inline]
pub const fn next_gen(g: u32) -> u32 {
    let n = (g + 1) & GEN_MASK;
    if n == 0 { 1 } else { n }
}

// ---------------------------------------------------------------- server side

const BITMAP_WORDS: usize = (CAP as usize).div_ceil(64);

/// The server's private state of one process's table (an anonymous mapping, never guest-visible).
#[repr(C)]
pub struct AfdSrv {
    map: *mut u8,
    refs: u32,
    used: u32,
    bits: [u64; BITMAP_WORDS],
    gens: [u32; CAP as usize],
    seen: [u32; CAP as usize],
}

const SRV_BYTES: usize = core::mem::size_of::<AfdSrv>().div_ceil(PAGE) * PAGE;

impl AfdSrv {
    fn words(&self) -> *const AtomicU32 {
        // SAFETY: the mapping is SIZE bytes; WORDS_OFF + 4 * CAP <= PAGE.
        unsafe { self.map.add(WORDS_OFF) as *const AtomicU32 }
    }

    fn reads(&self) -> *const AtomicU32 {
        // SAFETY: READS_OFF + 4 * CAP <= SIZE.
        unsafe { self.map.add(READS_OFF) as *const AtomicU32 }
    }

    /// A free slot and its generation (the bitmap is the server's own).
    pub fn alloc(&mut self) -> Option<(u32, u32)> {
        if self.used >= CAP {
            return None;
        }
        for (w, bits) in self.bits.iter_mut().enumerate() {
            if *bits == u64::MAX {
                continue;
            }
            let b = (!*bits).trailing_zeros();
            let slot = (w * 64) as u32 + b;
            if slot >= CAP {
                return None;
            }
            *bits |= 1 << b;
            self.used += 1;
            let g = next_gen(self.gens[slot as usize]);
            self.gens[slot as usize] = g;
            // the last seen counter starts at what the process has written there (a reused slot)
            // SAFETY: slot < CAP.
            self.seen[slot as usize] =
                unsafe { &*self.reads().add(slot as usize) }.load(Ordering::Relaxed);
            // published slow until the caller publishes the real state
            // SAFETY: slot < CAP.
            unsafe { &*self.words().add(slot as usize) }
                .store(word(g, reason::OFF << REASON_SHIFT), Ordering::Release);
            return Some((slot, g));
        }
        None
    }

    /// Frees `slot`: its word gets a new generation (slow), so a process's cached one never matches.
    pub fn release(&mut self, slot: u32) {
        if slot >= CAP {
            return;
        }
        let (w, b) = ((slot / 64) as usize, slot % 64);
        if self.bits[w] & (1 << b) == 0 {
            return;
        }
        self.bits[w] &= !(1 << b);
        self.used -= 1;
        let g = next_gen(self.gens[slot as usize]);
        self.gens[slot as usize] = g;
        // SAFETY: slot < CAP.
        unsafe { &*self.words().add(slot as usize) }
            .store(word(g, reason::DEAD << REASON_SHIFT), Ordering::Release);
    }

    /// Publishes `flags` for an allocated `slot` with its current generation.
    pub fn publish(&self, slot: u32, flags: u32) {
        if slot >= CAP || self.bits[(slot / 64) as usize] & (1 << (slot % 64)) == 0 {
            return;
        }
        // SAFETY: slot < CAP.
        unsafe { &*self.words().add(slot as usize) }
            .store(word(self.gens[slot as usize], flags), Ordering::Release);
    }

    /// Whether the process did fast reads on `slot` since the last call (a hint, guest-written).
    pub fn reads_moved(&mut self, slot: u32) -> bool {
        if slot >= CAP {
            return false;
        }
        // SAFETY: slot < CAP: the server's own index into the process's page.
        let v = unsafe { &*self.reads().add(slot as usize) }.load(Ordering::Acquire);
        let moved = v != self.seen[slot as usize];
        self.seen[slot as usize] = v;
        moved
    }
}

/// Whether the server switch is on: by default ([`crate::config::DEFAULT_ON`]); off with
/// `VMMATE_NT_OFF=afdfast` (or `VMMATE_NT_NET=0`, `VMMATE_NT=0`) in the wineserver's environment.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_afd_srv_on() -> i32 {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => 0,
        2 => 1,
        _ => {
            let c = crate::config();
            let on = c.opted_in(b"afdfast", crate::family::Family::Net);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on as i32
        }
    }
}

/// Takes the server's mapping `map` ([`SIZE`] bytes of a fresh zeroed shm object) as a new
/// process table: writes the header and returns its private state (one reference), or NULL.
///
/// # Safety
/// `map` is a fresh writable mapping of [`SIZE`] bytes; it is unmapped by the last
/// [`vmm_afd_srv_unref`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_new(map: *mut u8) -> *mut AfdSrv {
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
    let s = p as *mut AfdSrv;
    // SAFETY: zeroed memory of SRV_BYTES >= size_of::<AfdSrv>() (all-zero is a valid AfdSrv but for map/refs).
    unsafe {
        (*s).map = map;
        (*s).refs = 1;
        let h = map as *const AtomicU32;
        (*h.add(1)).store(CAP, Ordering::Relaxed);
        (*h).store(MAGIC, Ordering::Release);
    }
    s
}

/// One more reference (a socket's slot entry holds one).
///
/// # Safety
/// `t` came from [`vmm_afd_srv_new`] and is still referenced.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_ref(t: *mut AfdSrv) {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    if let Some(t) = unsafe { t.as_mut() } {
        t.refs += 1;
    }
}

/// Drops a reference; the last one unmaps the table and the private state.
///
/// # Safety
/// `t` came from [`vmm_afd_srv_new`]; not used after its last reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_unref(t: *mut AfdSrv) {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    let Some(s) = (unsafe { t.as_mut() }) else {
        return;
    };
    s.refs -= 1;
    if s.refs == 0 {
        // SAFETY: the last reference: nothing uses either mapping any more.
        unsafe {
            libc::munmap(s.map.cast(), SIZE);
            libc::munmap(t.cast(), SRV_BYTES);
        }
    }
}

/// A new slot (its generation in `*gen`), or -1 when all [`CAP`] are used.
///
/// # Safety
/// `t` is a live table; `r#gen` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_alloc(t: *mut AfdSrv, r#gen: *mut u32) -> i32 {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    let Some(s) = (unsafe { t.as_mut() }) else {
        return -1;
    };
    match s.alloc() {
        Some((slot, g)) => {
            // SAFETY: caller contract.
            unsafe { *r#gen = g };
            slot as i32
        }
        None => -1,
    }
}

/// # Safety
/// `t` is a live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_release(t: *mut AfdSrv, slot: u32) {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    if let Some(s) = unsafe { t.as_mut() } {
        s.release(slot);
    }
}

/// # Safety
/// `t` is a live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_publish(t: *mut AfdSrv, slot: u32, flags: u32) {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    if let Some(s) = unsafe { t.as_ref() } {
        s.publish(slot, flags);
    }
}

/// The current generation of an allocated `slot` (0 when free).
///
/// # Safety
/// `t` is a live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_gen(t: *mut AfdSrv, slot: u32) -> u32 {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    match unsafe { t.as_ref() } {
        Some(s) if slot < CAP && s.bits[(slot / 64) as usize] & (1 << (slot % 64)) != 0 => {
            s.gens[slot as usize]
        }
        _ => 0,
    }
}

/// 1 when the process did fast reads on `slot` since the last call.
///
/// # Safety
/// `t` is a live table.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_afd_srv_reads_moved(t: *mut AfdSrv, slot: u32) -> i32 {
    // SAFETY: caller contract (a live table from vmm_afd_srv_new, or NULL).
    unsafe { t.as_mut() }.is_some_and(|s| s.reads_moved(slot)) as i32
}

// ---------------------------------------------------------------- process side

/// The process's mapping of its table (NULL until attached).
static TABLE: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
/// 0 not asked yet, 1 asking, 2 attached, 3 failed for good.
static TSTATE: AtomicU32 = AtomicU32::new(0);
/// 0 undecided, else 1 + mode (0 off, 1 on, 2 verify).
static MODE: AtomicU32 = AtomicU32::new(0);

pub const MODE_OFF: u32 = 0;
pub const MODE_ON: u32 = 1;
pub const MODE_VERIFY: u32 = 2;

/// The process's mode: 0 off (`VMMATE_NT_OFF=afdfast`, `VMMATE_NT_NET=0`, `VMMATE_NT=0`), 1 on,
/// 2 verify (`VMMATE_NT_VERIFY=afdfast`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_mode() -> u32 {
    let m = MODE.load(Ordering::Relaxed);
    if m != 0 {
        return m - 1;
    }
    let c = crate::config();
    let fam = crate::family::Family::Net;
    let m = if !c.routes_to_rust(b"afdfast", fam) {
        MODE_OFF
    } else if c.verifies(b"afdfast", fam) {
        MODE_VERIFY
    } else {
        MODE_ON
    };
    MODE.store(m + 1, Ordering::Relaxed);
    if m != MODE_OFF && crate::qstat::env_is(b"VMMATE_NT_AFD_STATS\0", b"1") {
        // SAFETY: registering a plain extern "C" function.
        unsafe { libc::atexit(print_stats) };
    }
    m
}

extern "C" fn print_stats() {
    crate::qstat::print_range(b"afd", pseudo::AFD_RECVMSG, pseudo::Q_LOCAL);
}

/// 1 when the caller should ask the server for the table now (it is the only asker), 0 when the
/// table is attached, -1 when there is none (failed, or another thread is asking).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_table_begin() -> i32 {
    match TSTATE.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => 1,
        Err(2) => 0,
        Err(_) => -1,
    }
}

/// Ends [`vmm_nt_afd_table_begin`]'s ask: `map` is the process's mapping of [`SIZE`] bytes, or
/// NULL (the server refused: no table for this process's life). Returns 1 when attached; a header
/// that is not the expected one detaches (the caller unmaps nothing: the mapping stays unused).
///
/// # Safety
/// `map` is NULL or a readable and writable shared mapping of [`SIZE`] bytes kept for the
/// process's life.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_afd_table_end(map: *mut u8) -> i32 {
    let ok = !map.is_null() && {
        let h = map as *const AtomicU32;
        // SAFETY: caller contract: the header is in the mapping.
        unsafe {
            (*h).load(Ordering::Acquire) == MAGIC && (*h.add(1)).load(Ordering::Relaxed) == CAP
        }
    };
    if ok {
        TABLE.store(map, Ordering::Release);
        TSTATE.store(2, Ordering::Release);
    } else {
        TSTATE.store(3, Ordering::Release);
    }
    ok as i32
}

#[cfg(test)]
pub(crate) fn test_detach() {
    TABLE.store(core::ptr::null_mut(), Ordering::Release);
    TSTATE.store(0, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn test_mode(m: u32) {
    MODE.store(m + 1, Ordering::Relaxed);
}

/// The per-handle side table: one `u64` per handle index, in lazily mapped blocks like the
/// descriptor cache (Wine's `fd_cache_entry` is a full 64-bit word with no room for a slot).
pub mod side {
    use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

    pub const BLOCK: usize = 8192;
    pub const BLOCKS: usize = 128;
    pub const MAX_INDEX: usize = BLOCK * BLOCKS;

    /// An ask is in flight (low 32 bits: its token).
    pub const PENDING: u64 = 1 << 63;
    /// A slot: bits 0-11 slot, 12-35 generation, 36-59 the handle's mirror generation (K2),
    /// bit 60 that generation is set.
    pub const VALID: u64 = 1 << 62;
    /// The server gave no slot (switch off, table full, not a socket): never ask again for this
    /// handle value until it is closed.
    pub const NONE: u64 = 1 << 61;
    pub const HAS_CHK: u64 = 1 << 60;

    static FIRST: [AtomicU64; BLOCK] = [const { AtomicU64::new(0) }; BLOCK];
    static BLOCKS_PTR: [AtomicPtr<AtomicU64>; BLOCKS] =
        [const { AtomicPtr::new(core::ptr::null_mut()) }; BLOCKS];

    pub fn entry(index: usize, create: bool) -> Option<&'static AtomicU64> {
        if index >= MAX_INDEX {
            return None;
        }
        let (b, i) = (index / BLOCK, index % BLOCK);
        if b == 0 {
            return Some(&FIRST[i]);
        }
        let mut p = BLOCKS_PTR[b].load(Ordering::Acquire);
        if p.is_null() {
            if !create {
                return None;
            }
            let bytes = BLOCK * 8;
            // SAFETY: anonymous zeroed memory, never unmapped once published.
            let m = unsafe {
                libc::mmap(
                    core::ptr::null_mut(),
                    bytes,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            };
            if m == libc::MAP_FAILED {
                return None;
            }
            match BLOCKS_PTR[b].compare_exchange(
                core::ptr::null_mut(),
                m.cast(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => p = m.cast(),
                Err(other) => {
                    // SAFETY: our own mapping, never published.
                    unsafe { libc::munmap(m, bytes) };
                    p = other;
                }
            }
        }
        // SAFETY: a published block of BLOCK entries; i < BLOCK.
        Some(unsafe { &*p.add(i) })
    }

    pub const fn pack(slot: u32, r#gen: u32, chk: Option<u32>) -> u64 {
        let mut v = VALID | (slot as u64 & 0xfff) | ((r#gen as u64 & 0xff_ffff) << 12);
        if let Some(c) = chk {
            v |= HAS_CHK | ((c as u64 & 0xff_ffff) << 36);
        }
        v
    }

    /// (slot, generation, check) of a VALID entry.
    pub const fn unpack(v: u64) -> (u32, u32, Option<u32>) {
        let chk = if v & HAS_CHK != 0 {
            Some(((v >> 36) & 0xff_ffff) as u32)
        } else {
            None
        };
        ((v & 0xfff) as u32, ((v >> 12) & 0xff_ffff) as u32, chk)
    }
}

/// The handle's mirror generation (K2), when the mirror covers it: a cached slot is only used
/// while the handle value still names the same handle.
fn handle_chk(handle: u32) -> Option<u32> {
    crate::obj::live(handle).map(|e| e.hgen & 0xff_ffff)
}

static TOKEN: AtomicU32 = AtomicU32::new(0);

/// Before a slow recv's `vmm_sock_fast` ask for `handle`: a non-zero token when the caller should
/// ask (the entry is empty and now marked as asked), 0 when not (already known, asked by another
/// thread, or no table).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_slot_begin(handle: u32) -> u64 {
    if TSTATE.load(Ordering::Acquire) != 2 {
        return 0;
    }
    let Some(e) = crate::obj::index_of(handle).and_then(|i| side::entry(i, true)) else {
        return 0;
    };
    let tok = side::PENDING | TOKEN.fetch_add(1, Ordering::Relaxed) as u64;
    match e.compare_exchange(0, tok, Ordering::AcqRel, Ordering::Relaxed) {
        Ok(_) => tok,
        Err(_) => 0,
    }
}

/// Ends an ask begun with `token`: `slot` < 0 means none was given. A close of the handle in the
/// meantime ([`vmm_nt_afd_forget`]) wins: the answer is dropped.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_slot_end(handle: u32, token: u64, slot: i32, r#gen: u32) {
    if token == 0 {
        return;
    }
    let Some(e) = crate::obj::index_of(handle).and_then(|i| side::entry(i, false)) else {
        return;
    };
    let v = if slot >= 0 && (slot as u32) < CAP && r#gen != 0 {
        side::pack(slot as u32, r#gen, handle_chk(handle))
    } else {
        side::NONE
    };
    let _ = e.compare_exchange(token, v, Ordering::AcqRel, Ordering::Relaxed);
}

/// `handle` was closed or its descriptor dropped from the cache: its slot entry goes too.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_forget(handle: u32) {
    if let Some(e) = crate::obj::index_of(handle).and_then(|i| side::entry(i, false)) {
        e.store(0, Ordering::Release);
    }
}

/// `vmm_nt_afd_recv_check`'s argument bits (the C side's view of the call).
pub mod arg {
    pub const APC: u32 = 1;
    pub const NO_EVENT: u32 = 2;
    pub const NOT_SYNC_EVENT: u32 = 4;
    pub const FORCE_ASYNC: u32 = 8;
    pub const OOB: u32 = 16;
    pub const COUNT: u32 = 32;
}

/// Negative answers of [`vmm_nt_afd_recv_check`].
pub mod slow {
    pub const OFF: i32 = -1;
    pub const NO_TABLE: i32 = -2;
    pub const NO_SLOT: i32 = -3;
    pub const GEN: i32 = -4;
    pub const ARGS: i32 = -5;
    /// The server's word says slow (its reason is counted).
    pub const WORD: i32 = -6;
}

/// The pure decision over a loaded word: Ok(slot) or the slow answer, with the server reason.
pub fn decide(
    entry: u64,
    chk_now: Option<u32>,
    word_now: Option<u32>,
    args: u32,
) -> Result<u32, (i32, u32)> {
    if args != 0 {
        return Err((slow::ARGS, 0));
    }
    if entry & side::VALID == 0 {
        return Err((slow::NO_SLOT, 0));
    }
    let (slot, r#gen, chk) = side::unpack(entry);
    if chk.is_some() && chk != chk_now {
        return Err((slow::NO_SLOT, 0));
    }
    let Some(w) = word_now else {
        return Err((slow::NO_TABLE, 0));
    };
    if (w >> GEN_SHIFT) & GEN_MASK != r#gen {
        return Err((slow::GEN, 0));
    }
    if w & F_FAST == 0 {
        return Err((slow::WORD, (w >> REASON_SHIFT) & 0x1f));
    }
    Ok(slot)
}

fn word_at(slot: u32) -> Option<u32> {
    let t = TABLE.load(Ordering::Acquire);
    if t.is_null() || slot >= CAP {
        return None;
    }
    // SAFETY: an attached table of SIZE bytes; slot < CAP.
    Some(
        unsafe { &*(t.add(WORDS_OFF) as *const AtomicU32).add(slot as usize) }
            .load(Ordering::Acquire),
    )
}

/// One event: the ntstats pseudo column and the process-wide total the exit line prints (one table,
/// qstat's, so `VMMATE_NT_AFD_STATS=1` shows what was counted).
fn count(k: u32) {
    crate::qstat::add(k, 1);
}

/// The process-wide total of AFD pseudo column `k` (tests, probes, the exit line).
pub fn total(k: u32) -> u64 {
    crate::qstat::total(k)
}

/// Whether a recv on `handle` may complete in the process (`args`: [`arg`] bits for what makes
/// the call ineligible; 0 when none). Returns the slot (>= 0) or a [`slow`] answer; the reason is
/// counted. In verify mode the answer is the same, and the caller takes the slow path and checks
/// the server's answer with [`vmm_nt_afd_verify`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_recv_check(handle: u32, args: u32) -> i32 {
    if vmm_nt_afd_mode() == MODE_OFF {
        return slow::OFF;
    }
    if TSTATE.load(Ordering::Acquire) != 2 {
        count(pseudo::AFD_SLOW_NOTABLE);
        return slow::NO_TABLE;
    }
    let entry = crate::obj::index_of(handle)
        .and_then(|i| side::entry(i, false))
        .map_or(0, |e| e.load(Ordering::Acquire));
    let chk = if entry & side::HAS_CHK != 0 {
        handle_chk(handle)
    } else {
        None
    };
    let w = if entry & side::VALID != 0 {
        word_at(side::unpack(entry).0)
    } else {
        None
    };
    match decide(entry, chk, w, args) {
        Ok(slot) => slot as i32,
        Err((s, r)) => {
            if s == slow::NO_SLOT && entry & side::VALID != 0 {
                // the handle value names another handle now: the entry is stale
                vmm_nt_afd_forget(handle);
            }
            count(match s {
                slow::NO_TABLE => pseudo::AFD_SLOW_NOTABLE,
                slow::NO_SLOT => pseudo::AFD_SLOW_NOSLOT,
                slow::GEN => pseudo::AFD_SLOW_GEN,
                slow::ARGS => pseudo::AFD_SLOW_ARGS,
                _ => pseudo::AFD_SLOW_SRV + r.min(11),
            });
            s
        }
    }
}

/// Right before a fast read on `slot`: the server's reconciliation hint (before the read, so a
/// request the server handles after the read always sees the counter moved).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_recv_begin(slot: u32) {
    let t = TABLE.load(Ordering::Acquire);
    if t.is_null() || slot >= CAP {
        return;
    }
    // SAFETY: an attached table of SIZE bytes; slot < CAP; page 1 is the process's.
    unsafe { &*(t.add(READS_OFF) as *const AtomicU32).add(slot as usize) }
        .fetch_add(1, Ordering::Release);
}

const STATUS_DEVICE_NOT_READY: u32 = 0xc000_00a3;

/// After a fast read on `slot`: counts its result (`status`: the NTSTATUS try_recv gave).
/// Returns 1 when the caller must redo the receive through the server: an empty read on a stream
/// socket ([`F_STREAM`]); then the fast read moved nothing and the slow path answers.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_recv_end(slot: u32, status: u32) -> i32 {
    if status == STATUS_DEVICE_NOT_READY {
        if word_at(slot).is_some_and(|w| w & F_STREAM != 0) {
            count(pseudo::AFD_FAST_EAGAIN_STREAM);
            return 1;
        }
        count(pseudo::AFD_FAST_EAGAIN);
    } else if status >= 0xc000_0000 {
        count(pseudo::AFD_FAST_ERROR);
    } else {
        count(pseudo::AFD_FAST_RECV);
    }
    0
}

const STATUS_ALERTED: u32 = 0x0000_0101;

/// Verify mode: a recv the process decided fast went to the server, which answered `status` with
/// the socket's `nonblocking`; anything but ALERTED on a non-blocking socket is a mismatch
/// (logged once, counted). Returns 1 when it matched.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_verify(handle: u32, status: u32, nonblocking: i32) -> i32 {
    static LOGGED: AtomicU32 = AtomicU32::new(0);
    let ok = status == STATUS_ALERTED && nonblocking != 0;
    count(if ok {
        pseudo::AFD_VERIFY_OK
    } else {
        pseudo::AFD_VERIFY_DIFF
    });
    if !ok && LOGGED.swap(1, Ordering::Relaxed) == 0 {
        crate::log::line(format_args!(
            "afdfast verify: handle {handle:#x} decided fast, server said {status:#x} nonblocking {nonblocking}"
        ));
    }
    ok as i32
}

/// M0: counts one AFD `NtDeviceIoControlFile` (`kind`: 0 IOCTL_AFD_WINE_RECVMSG, 1
/// IOCTL_AFD_WINE_SENDMSG, 2 IOCTL_AFD_POLL, 3 a poll with a zero timeout, 4 any other code; the C
/// side classifies with afd.h's own constants).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_afd_ioctl(kind: u32) {
    count(pseudo::AFD_RECVMSG + kind.min(4));
}

#[cfg(test)]
mod tests;
