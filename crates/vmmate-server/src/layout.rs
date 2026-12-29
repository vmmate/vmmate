// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The registry mirror's shared-memory layout (docs/designs/vmmate-server.md, "Registry
//! mirror"). One file per environment in the wineserver's directory, written only by the
//! process that owns the registry (today the wineserver, through patch 0040; later the native
//! vmmate-server) and mapped read-only by every client process of that environment.
//!
//! ```text
//! header      4 KiB   magic, version, sizes, server start time, epoch, writer state
//! casemap     64 KiB  the server's lower-case table (l_intl.nls), so names compare exactly
//!                     as the server compares them
//! process dir         pid -> handle-shadow region (open addressing, tombstones)
//! regions             per process: handle index -> (key serial, granted access), seqlocked
//! key index           key serial -> record (open addressing, seqlocked, tagged by epoch)
//! heap                key records, bump-allocated; a full heap or index starts a new epoch
//! ```
//!
//! Readers never trust the mapping: every offset and length is bounds-checked, every read of
//! mutable state is validated by a sequence counter and the epoch afterwards, and anything
//! unexpected is a miss (the request goes to the server).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMREGM1");
/// 3: records carry the key's id and flags, subkey entries their names (local opens, reg-v1).
pub const VERSION: u32 = 3;

pub const HEADER_SIZE: usize = 4096;
pub const CASEMAP_OFF: usize = HEADER_SIZE;
/// Room for the case table, in u16 entries (Wine's l_intl.nls table has ~0x1900).
pub const CASEMAP_MAX: usize = 32768;
pub const DIR_OFF: usize = CASEMAP_OFF + CASEMAP_MAX * 2;
pub const DIR_SLOTS: usize = 2048;
pub const DIR_SLOT_SIZE: usize = 16;
pub const REGIONS_OFF: usize = DIR_OFF + DIR_SLOTS * DIR_SLOT_SIZE;
/// Processes of one environment with a key handle at the same time.
pub const REGIONS: usize = 512;
/// Handle indices shadowed per process (handle values up to 4 * REGION_ENTRIES).
pub const REGION_ENTRIES: usize = 8192;
pub const SHADOW_SIZE: usize = 24;
pub const REGION_SIZE: usize = REGION_ENTRIES * SHADOW_SIZE;
pub const INDEX_OFF: usize = REGIONS_OFF + REGIONS * REGION_SIZE;
pub const INDEX_SLOTS: usize = 1 << 16;
pub const SLOT_SIZE: usize = 32;
pub const HEAP_OFF: usize = INDEX_OFF + INDEX_SLOTS * SLOT_SIZE;
pub const HEAP_SIZE: usize = 64 << 20;
pub const TOTAL_SIZE: usize = HEAP_OFF + HEAP_SIZE;

// header fields
pub const H_MAGIC: usize = 0;
pub const H_VERSION: usize = 8;
pub const H_TOTAL: usize = 16;
pub const H_SERVER_START: usize = 24;
pub const H_EPOCH: usize = 32;
pub const H_CASEMAP_LEN: usize = 40;
pub const H_WRITER_PID: usize = 44;
/// The `\REGISTRY` root key: serial (u64) and id (u32), 0 when unknown (no local opens of
/// absolute names). Written once by the native server before readers attach.
pub const H_ROOT_SERIAL: usize = 48;
pub const H_ROOT_ID: usize = 56;
/// Local opens allowed (the native server owns key handles and accepts adoptions), u32.
pub const H_LOCAL_OPENS: usize = 60;
/// u32, sticky: the server could not record a child's local floor (no directory slot), so a
/// process without a directory slot must not make local opens (writer `set_local_floor`).
pub const H_FLOOR_LOST: usize = 64;
// writer-private state (in the mapping so that it can be inspected; readers ignore it)
pub const W_BUMP: usize = 1024;
pub const W_LIVE: usize = 1028;
pub const W_TOMB: usize = 1032;
pub const W_RESETS: usize = 1036;
pub const W_PUBLISHED: usize = 1040; // u64
pub const W_REGION_USED: usize = 1088; // [u64; REGIONS / 64]
pub const W_REGION_GEN: usize = 1152; // [u32; REGIONS]
// The change counter (docs/designs/controller-warm-session.md, "The change counter"): written
// only by the native vmmate-server (`Server::start` sets the magic), read by the controller
// (crates/vmmate/src/warm.rs duplicates these offsets: the controller does not link this
// crate). Readers in ntdll ignore the writer-private area. ABI: never move these.
/// `VMMCHG01`, stored last (Release) once the counters are valid.
pub const W_CHG_MAGIC: usize = 3584;
/// Bumped (Release) on every registry change.
pub const W_CHG_GEN: usize = 3592;
/// Bumped when a change is in a watched class.
pub const W_CHG_WATCH_GEN: usize = 3600;
/// The watched classes changed since the counters were enabled (sticky OR).
pub const W_CHG_WATCH_MASK: usize = 3608;
pub const CHG_MAGIC: u64 = u64::from_le_bytes(*b"VMMCHG01");
/// Watched classes: boot-time and logon programs (Run, RunOnce, ...).
pub const CHG_RUN: u64 = 1;
/// `Session Manager` (PendingFileRenameOperations).
pub const CHG_PFRO: u64 = 2;
/// `ControlSetNNN\Services` and below.
pub const CHG_SERVICES: u64 = 4;
pub const CHG_ALL: u64 = CHG_RUN | CHG_PFRO | CHG_SERVICES;
/// Mask only: a key on a watched path (or on the way to one) is a registry link, so writes can
/// reach a watched key's target unseen. The controller keeps no session then.
pub const CHG_LINKED: u64 = 8;
const _: () = assert!(W_REGION_USED + REGIONS / 8 <= W_REGION_GEN);
const _: () = assert!(W_REGION_GEN + REGIONS * 4 <= W_CHG_MAGIC);
const _: () = assert!(W_CHG_WATCH_MASK + 8 <= HEADER_SIZE);
const _: () = assert!(TOTAL_SIZE < u32::MAX as usize);

// process directory slot: pid u32 (0 empty, TOMB deleted), gen u32, region u32, local floor u32
pub const D_PID: usize = 0;
pub const D_GEN: usize = 4;
pub const D_REGION: usize = 8;
/// The first local handle index (`local.rs`) the process may allocate: above every local-range
/// handle it inherited (written before the child can run its first open, see local.rs).
pub const D_FLOOR: usize = 12;
pub const PID_EMPTY: u32 = 0;
pub const PID_TOMB: u32 = u32::MAX;

// handle shadow entry: seq u32, gen u32, access u32, pad, serial u64 (0 = no key)
pub const S_SEQ: usize = 0;
pub const S_GEN: usize = 4;
pub const S_ACCESS: usize = 8;
pub const S_SERIAL: usize = 16;

// key index slot: seq u32, epoch u32 (low bits), serial u64, off u32, len u32 (0 = tombstone)
pub const I_SEQ: usize = 0;
pub const I_EPOCH: usize = 4;
pub const I_SERIAL: usize = 8;
pub const I_OFF: usize = 16;
pub const I_LEN: usize = 20;

// key record (offsets relative to the record; all u32 unless noted)
pub const R_SERIAL: usize = 0; // u64
pub const R_MODIF: usize = 8; // i64
pub const R_LEN: usize = 16;
pub const R_FLAGS: usize = 20;
pub const R_NAMELEN: usize = 24;
pub const R_CLASSLEN: usize = 28;
pub const R_NSUB: usize = 32;
pub const R_NVAL: usize = 36;
pub const R_MAX_SUBKEY: usize = 40;
pub const R_MAX_CLASS: usize = 44;
pub const R_MAX_VALUE: usize = 48;
pub const R_MAX_DATA: usize = 52;
pub const R_NAME_OFF: usize = 56;
pub const R_CLASS_OFF: usize = 60;
pub const R_SUB_OFF: usize = 64;
pub const R_VAL_OFF: usize = 68;
pub const R_PATH_OFF: usize = 72;
pub const R_PATHLEN: usize = 76;
/// The key's id in the server's table (with the serial: what an adoption names), u32.
pub const R_KEYID: usize = 80;
/// RK_* flags of the key itself, u32.
pub const R_KFLAGS: usize = 84;
pub const R_FIXED: usize = 88;
/// Record flag: the subkey serials and the values are present (otherwise only the key's own
/// information: what `enum_key` of its parent returns about it).
pub const RF_CONTENT: u32 = 1;
/// Record flag: the subkey entries carry ids, flags and names (written by the native server;
/// the wineserver's own mirror (patch 0040) leaves them out). Local opens need it.
pub const RF_NAMES: u32 = 2;
// RK_*: what a local open must know about a key it walks through or ends on
/// a symbolic link (followed by the server)
pub const RK_SYMLINK: u32 = 1;
/// has its own security descriptor (the access check needs the caller's token)
pub const RK_SD: u32 = 2;
/// a predefined key (Perflib), or a key no handle may be made for locally
pub const RK_PREDEF: u32 = 4;
/// shares the 64-bit parent's subkeys for 32-bit views (`KEY_WOWSHARE`)
pub const RK_WOWSHARE: u32 = 8;
/// has a `Wow6432Node` (32-bit view) child
pub const RK_WOW: u32 = 16;
/// its 32-bit view is itself (`get_wow6432node(key) == key`: no `Wow6432Node` child, and no
/// ancestor's `Wow6432Node` redirects it), so a 32-bit open relative to it keeps it as the parent.
/// Exact because the server starts a new epoch whenever a `Wow6432Node` link changes.
pub const RK_W64SELF: u32 = 32;
// subkey entry (content records): serial u64, key id u32, RK flags u32, name offset u32 (in the
// record), name length u32 (bytes); id, flags and name are 0 without RF_NAMES
pub const SUB_SERIAL: usize = 0;
pub const SUB_KEYID: usize = 8;
pub const SUB_KFLAGS: usize = 12;
pub const SUB_NAME_OFF: usize = 16;
pub const SUB_NAMELEN: usize = 20;
pub const SUB_SIZE: usize = 24;
// value entry
pub const V_NAMELEN: usize = 0;
pub const V_TYPE: usize = 4;
pub const V_LEN: usize = 8;
pub const V_NAME_OFF: usize = 12;
pub const V_DATA_OFF: usize = 16;
pub const V_SIZE: usize = 20;

/// Largest record published (a key with more data is served by the server).
pub const RECORD_MAX: usize = 1 << 20;

/// Fibonacci hashing into a power-of-two table.
#[inline]
pub fn hash_u64(v: u64, bits: u32) -> usize {
    (v.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - bits)) as usize
}

pub const INDEX_BITS: u32 = INDEX_SLOTS.trailing_zeros();
pub const DIR_BITS: u32 = DIR_SLOTS.trailing_zeros();
const _: () = assert!(INDEX_SLOTS.is_power_of_two() && DIR_SLOTS.is_power_of_two());

/// A view of the mapping. Every accessor bounds-checks; out-of-range reads return `None`.
#[derive(Clone, Copy)]
pub struct View {
    pub base: *mut u8,
    pub size: usize,
}

// SAFETY: the mapping is shared memory; all mutable state is accessed through atomics or
// validated (seqlock) reads.
unsafe impl Send for View {}
// SAFETY: as for Send above: shared memory whose mutable state is reached only through atomics or
// validated seqlock reads, so `&View` may be shared across threads.
unsafe impl Sync for View {}

impl View {
    #[inline]
    pub fn ok(&self, off: usize, len: usize) -> bool {
        off.checked_add(len).is_some_and(|e| e <= self.size)
    }
    #[inline]
    pub fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off.is_multiple_of(4) && self.ok(off, 4));
        // SAFETY: callers pass in-range, aligned offsets (checked by `ok` where untrusted).
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }
    #[inline]
    pub fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off.is_multiple_of(8) && self.ok(off, 8));
        // SAFETY: as above.
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }
    #[inline]
    pub fn ld32(&self, off: usize) -> u32 {
        self.a32(off).load(Ordering::Relaxed)
    }
    #[inline]
    pub fn ld64(&self, off: usize) -> u64 {
        self.a64(off).load(Ordering::Relaxed)
    }
    #[inline]
    pub fn st32(&self, off: usize, v: u32) {
        self.a32(off).store(v, Ordering::Relaxed)
    }
    #[inline]
    pub fn st64(&self, off: usize, v: u64) {
        self.a64(off).store(v, Ordering::Relaxed)
    }
    /// Unaligned little-endian u32 at a checked offset (record contents).
    #[inline]
    pub fn rd32(&self, off: usize) -> Option<u32> {
        if !self.ok(off, 4) {
            return None;
        }
        // SAFETY: in range; racy reads of shared memory are validated by the caller.
        Some(u32::from_le_bytes(unsafe {
            core::ptr::read_volatile(self.base.add(off) as *const [u8; 4])
        }))
    }
    #[inline]
    pub fn rd64(&self, off: usize) -> Option<u64> {
        if !self.ok(off, 8) {
            return None;
        }
        // SAFETY: as above.
        Some(u64::from_le_bytes(unsafe {
            core::ptr::read_volatile(self.base.add(off) as *const [u8; 8])
        }))
    }
    #[inline]
    pub fn rd8(&self, off: usize) -> Option<u8> {
        if !self.ok(off, 1) {
            return None;
        }
        // SAFETY: as above.
        Some(unsafe { core::ptr::read_volatile(self.base.add(off)) })
    }
    #[inline]
    pub fn rd16(&self, off: usize) -> Option<u16> {
        if !self.ok(off, 2) {
            return None;
        }
        // SAFETY: as above.
        Some(u16::from_le_bytes(unsafe {
            core::ptr::read_volatile(self.base.add(off) as *const [u8; 2])
        }))
    }
    /// Copy `len` bytes at `off` into `dst` (bounds-checked; racy, validated by the caller).
    ///
    /// # Safety
    /// `dst` must be valid for `len` bytes of writes.
    #[inline]
    pub unsafe fn copy_out(&self, off: usize, dst: *mut u8, len: usize) -> bool {
        if !self.ok(off, len) {
            return false;
        }
        if len > 0 {
            // SAFETY: source in range; the destination is the caller's buffer of >= len bytes.
            unsafe { core::ptr::copy_nonoverlapping(self.base.add(off), dst, len) };
        }
        true
    }
    #[inline]
    pub fn epoch(&self) -> u64 {
        self.a64(H_EPOCH).load(Ordering::Acquire)
    }
    #[inline]
    pub fn dir_slot(i: usize) -> usize {
        DIR_OFF + i * DIR_SLOT_SIZE
    }
    #[inline]
    pub fn shadow(region: usize, index: usize) -> usize {
        REGIONS_OFF + region * REGION_SIZE + index * SHADOW_SIZE
    }
    #[inline]
    pub fn slot(i: usize) -> usize {
        INDEX_OFF + i * SLOT_SIZE
    }
}

/// The lower-case mapping the wineserver uses for registry names (`server/unicode.c`
/// `to_lower`: a three-level table read from l_intl.nls). `None` if the table is malformed.
#[inline]
pub fn to_lower(map: &View, len: usize, ch: u16) -> Option<u16> {
    let at = |i: usize| -> Option<u16> {
        if i >= len {
            return None;
        }
        map.rd16(CASEMAP_OFF + i * 2)
    };
    let a = at((ch >> 8) as usize)?;
    let b = at(a as usize + ((ch >> 4) & 0x0f) as usize)?;
    let c = at(b as usize + (ch & 0x0f) as usize)?;
    Some(ch.wrapping_add(c))
}

/// Seqlock helpers: a writer makes the counter odd while it changes the protected fields.
#[inline]
pub fn seq_begin_write(seq: &AtomicU32) {
    let s = seq.load(Ordering::Relaxed);
    seq.store(s.wrapping_add(1) | 1, Ordering::Relaxed);
    fence(Ordering::Release);
}
#[inline]
pub fn seq_end_write(seq: &AtomicU32) {
    let s = seq.load(Ordering::Relaxed);
    seq.store(s.wrapping_add(1) & !1, Ordering::Release);
}
