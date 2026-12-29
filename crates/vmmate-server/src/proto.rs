// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The wire between ntdll's bridge (client, x86_64 under Rosetta) and the native vmmate-server
//! (arm64): one shared mapping per environment, `<server dir>/vmmate-ring`, created by the
//! server (mode 0600, in the environment's private server directory) and mapped read-write by
//! its clients (docs/designs/vmmate-server.md, "Transport").
//!
//! ```text
//! header   4 KiB   magic, version, server start time, doorbell, server_sleeping, pending bitmap
//! channels         CHANNELS x CHANNEL_SIZE: one per client thread (two when a signal handler
//!                  nests a call), claimed by the client with a CAS on `owner`
//! ```
//!
//! A *message* is a byte string; a channel carries it in parts of at most `PAYLOAD` bytes, so a
//! 3 MB hive save travels through a 32 KiB channel. Request message:
//!
//! ```text
//! MsgHeader { op, flags, reply_max, data_len, extra_len }  32 bytes
//! fixed     64 bytes   Wine's request struct (union generic_request), verbatim
//! data      data_len   Wine's request data (the request's data vectors, concatenated)
//! extra     extra_len  op-specific input the bridge adds (token, event, file content, pids)
//! ```
//!
//! Reply message:
//!
//! ```text
//! RepHeader { status, data_len, extra_len, nclose }  16 bytes
//! fixed     64 bytes   Wine's reply struct (union generic_reply), verbatim
//! data      data_len   Wine's reply data (at most the request's reply_max)
//! extra     extra_len  op-specific output (a saved hive's text)
//! close     nclose x u32  event handles this process duplicated for notifications that have
//!                         fired: the bridge closes them
//! ```
//!
//! The server parses every field with bounds checks; a client can only hurt its own
//! environment, whose registry it may change anyway.

use core::sync::atomic::{AtomicU32, AtomicU64};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMRING2");
pub const VERSION: u32 = 1;

pub const HEADER_SIZE: usize = 4096;
pub const CHANNELS: usize = 4096;
pub const CHANNEL_SIZE: usize = 32 * 1024;
pub const CH_HEADER: usize = 64;
pub const PAYLOAD: usize = CHANNEL_SIZE - CH_HEADER;
pub const TOTAL_SIZE: usize = HEADER_SIZE + CHANNELS * CHANNEL_SIZE;
/// Largest message either way (a hive file, a value): 256 MiB.
pub const MESSAGE_MAX: usize = 256 << 20;

// ---- ring header (offsets) ----
pub const H_MAGIC: usize = 0; // u64, written last
pub const H_VERSION: usize = 8; // u32
pub const H_SERVER_START: usize = 16; // i64: the wineserver's start time
pub const H_SERVER_PID: usize = 24; // u32
pub const H_PROTOCOL: usize = 28; // u32: Wine's SERVER_PROTOCOL_VERSION the server speaks
pub const H_DOORBELL: usize = 64; // u32, its own cache line
pub const H_SLEEPING: usize = 128; // u32: the server is (about to be) asleep on the doorbell
pub const H_STOP: usize = 132; // u32: the server is gone
/// u32 of HF_* bits: what this server does beyond `VERSION` (zero on a server that predates the
/// word, whose header is zero there). A client uses a feature only when its bit is set.
pub const H_FEATURES: usize = 136;
/// The server takes each process's deferred closes out of its slot (`DQ_*`, dclose.rs).
pub const HF_DCLOSE: u32 = 1;
/// One bit per channel with a request posted (or a part to pull): CHANNELS / 64 words.
pub const H_PENDING: usize = 512;
const _: () = assert!(H_PENDING + CHANNELS / 8 <= HEADER_SIZE);

// ---- deferred closes (INST1 part 2, dclose.rs): one slot per process in the header's last 3 KiB ----
/// The first slot. The bytes from here to the header's end are zero on a server without
/// `HF_DCLOSE` and never read by it; a client never writes them unless the bit is set.
pub const DQ_BASE: usize = 1024;
/// Processes that can defer at the same time (the others close with a request, as today).
pub const DQ_SLOTS: usize = 24;
/// One Apple Silicon cache line each: two processes' closes never share a line.
pub const DQ_SLOT_SIZE: usize = 128;
/// owner: the client's Unix pid (0 = free), claimed with a CAS; the server frees it at exit
pub const DQ_OWNER: usize = 0;
/// the owner's Windows process id (the handle table the values belong to)
pub const DQ_WINPID: usize = 4;
/// values in the slot or on their way in: the client adds one before it stores a value, the
/// server takes one off for each value it took out (0 = nothing queued)
pub const DQ_COUNT: usize = 8;
/// bumped by the server when another process changed this process's handle table (a duplicate
/// into it, a duplicate that closed its source): what the client knew about its handles is stale
pub const DQ_FOREIGN: usize = 12;
/// the queued handle values (0 = empty), filled from the first
pub const DQ_VALUES: usize = 16;
/// Set by the server in a queued value it is closing (a native handle's low two bits are zero):
/// from here the client cannot take the value back, and it still counts as queued until the
/// server has closed the handle (its shadow has left the mirror) and stores 0.
pub const DQ_TAKEN: u32 = 1;
/// Closes a process can have waiting.
pub const DQ_DEPTH: usize = 8;
const _: () = assert!(DQ_BASE >= H_PENDING + CHANNELS / 8);
const _: () = assert!(DQ_BASE + DQ_SLOTS * DQ_SLOT_SIZE <= HEADER_SIZE);
const _: () = assert!(DQ_VALUES + 4 * DQ_DEPTH <= DQ_SLOT_SIZE);

// ---- channel header (offsets from the channel base) ----
/// IDLE / REQUEST / REPLY
pub const C_STATE: usize = 0;
/// the client is (about to be) asleep on `state`
pub const C_WAITS: usize = 4;
/// owner: the client's Unix pid (0 = free), claimed with a CAS
pub const C_OWNER: usize = 8;
/// the owner's Windows process id
pub const C_WINPID: usize = 12;
/// CF_* flags of the owner process
pub const C_FLAGS: usize = 16;
/// bytes of this part in the payload
pub const C_PART_LEN: usize = 20;
/// offset of this part in the whole message
pub const C_PART_OFF: usize = 24;
/// length of the whole message
pub const C_TOTAL: usize = 28;
/// PART_* kind of this exchange
pub const C_KIND: usize = 32;
/// the owner's Windows thread id (diagnostics)
pub const C_WINTID: usize = 36;
/// the owner process's deferred-close slot + 1 (`DQ_*`), 0 = none: published with each request
/// by a client that defers; a server with `HF_DCLOSE` empties that slot before the request
pub const C_DSLOT: usize = 40;

pub const IDLE: u32 = 0;
pub const REQUEST: u32 = 1;
pub const REPLY: u32 = 2;

/// Client -> server: a request part (the last when part_off + part_len == total).
pub const PART_REQ: u32 = 1;
/// Client -> server: send the reply part starting at `part_off`.
pub const PART_PULL: u32 = 2;
/// Server -> client: request part stored, send the next one.
pub const PART_ACK: u32 = 3;
/// Server -> client: a reply part.
pub const PART_REP: u32 = 4;
/// Server -> client: the message was malformed or the server could not take it.
pub const PART_ERR: u32 = 5;

/// Owner flag: a WoW64 (32-bit) process (the server's `is_wow64_process`).
pub const CF_WOW64: u32 = 1;

// ---- messages ----
pub const MSG_HEADER: usize = 32;
pub const FIXED: usize = 64;
pub const REP_HEADER: usize = 16;

// request ops (the bridge maps Wine's request codes onto these)
pub const OP_CREATE_KEY: u32 = 1;
pub const OP_OPEN_KEY: u32 = 2;
pub const OP_DELETE_KEY: u32 = 3;
pub const OP_FLUSH_KEY: u32 = 4;
pub const OP_ENUM_KEY: u32 = 5;
pub const OP_SET_KEY_VALUE: u32 = 6;
pub const OP_GET_KEY_VALUE: u32 = 7;
pub const OP_ENUM_KEY_VALUE: u32 = 8;
pub const OP_DELETE_KEY_VALUE: u32 = 9;
pub const OP_LOAD_REGISTRY: u32 = 10;
pub const OP_UNLOAD_REGISTRY: u32 = 11;
pub const OP_SAVE_REGISTRY: u32 = 12;
pub const OP_SET_REGISTRY_NOTIFICATION: u32 = 13;
pub const OP_RENAME_KEY: u32 = 14;
/// NtRestoreKey: the fixed fields of a save_registry request (hkey 12, file 16)
/// and the flags at 24; extra: u32 file status, then the file's content.
pub const OP_RESTORE_KEY: u32 = 15;
pub const OP_CLOSE_HANDLE: u32 = 20;
pub const OP_SET_HANDLE_INFO: u32 = 21;
pub const OP_DUP_HANDLE: u32 = 22;
pub const OP_COMPARE_OBJECTS: u32 = 23;
pub const OP_SET_OBJECT_PERMANENCE: u32 = 24;
pub const OP_GET_OBJECT_INFO: u32 = 25;
pub const OP_GET_OBJECT_NAME: u32 = 26;
pub const OP_GET_OBJECT_TYPE: u32 = 27;
pub const OP_GET_SECURITY_OBJECT: u32 = 28;
pub const OP_SET_SECURITY_OBJECT: u32 = 29;
/// A process was created with handles to inherit (the bridge, after `new_process`).
pub const OP_INHERIT: u32 = 40;
/// Nothing but the close list (the bridge drains duplicated event handles).
pub const OP_PING: u32 = 41;
/// Per-family counters of the server (status, measurements).
pub const OP_STATS: u32 = 42;
/// Adopt a local key handle (local.rs): fixed fields handle, key id, serial lo/hi, access,
/// attributes (offsets 12..36).
pub const OP_ADOPT: u32 = 43;

/// Request flag: `extra` carries a token description (TOKEN_* records).
pub const MF_TOKEN: u32 = 1;
/// Request flag (a server with `HF_DCLOSE`): leave the close list out of this reply; the
/// sender is not the bridge and could not close the event handles in it (dclose's idle ping).
pub const MF_KEEP_CLOSES: u32 = 2;

/// Reply status (not a Wine status): the server needs the caller's token; the bridge sends the
/// same request again with a token description in `extra` and `MF_TOKEN`.
pub const STATUS_VMM_NEED_TOKEN: u32 = 0xe0de_0001;

// token description records: [u32 kind][u32 len][len bytes], 4-aligned
pub const TOKEN_USER: u32 = 1; // SID of the effective token's user
pub const TOKEN_OWNER: u32 = 2; // the process token's default owner SID
pub const TOKEN_PRIMARY_GROUP: u32 = 3; // the process token's primary group SID
pub const TOKEN_DEFAULT_DACL: u32 = 4; // the process token's default DACL (ACL bytes)
pub const TOKEN_GROUP: u32 = 5; // u32 attributes + SID (effective token), repeated
pub const TOKEN_PRIV: u32 = 6; // u32 luid low, u32 luid high, u32 attributes (effective token)

/// Key handles live in their own range, which Wine's handle allocator never produces (its
/// handles are `(index + 1) << 2 < 2^26`, global handles are XORed with 0x544a4def, pseudo
/// handles are >= 0xfffffffa or 0x7fffffff) and below the predefined HKEYs (0x80000000+).
pub const HANDLE_BASE: u32 = 0x1000_0000;
pub const HANDLE_ENTRIES: u32 = 0x00ff_ffff;
pub const HANDLE_END: u32 = HANDLE_BASE + ((HANDLE_ENTRIES + 1) << 2);

#[inline]
pub fn is_native_handle(h: u32) -> bool {
    (HANDLE_BASE + 4..HANDLE_END).contains(&h) && h & 3 == 0
}
#[inline]
pub fn native_index(h: u32) -> Option<u32> {
    is_native_handle(h).then(|| ((h - HANDLE_BASE) >> 2) - 1)
}
#[inline]
pub fn native_handle(index: u32) -> u32 {
    HANDLE_BASE + ((index + 1) << 2)
}

/// Little-endian field access on a byte slice (bounds-checked; `None` when short).
#[inline]
pub fn get32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}
#[inline]
pub fn get64(b: &[u8], off: usize) -> Option<u64> {
    let s = b.get(off..off.checked_add(8)?)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}
#[inline]
pub fn put32(b: &mut [u8], off: usize, v: u32) {
    if let Some(s) = b.get_mut(off..off + 4) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}
#[inline]
pub fn put64(b: &mut [u8], off: usize, v: u64) {
    if let Some(s) = b.get_mut(off..off + 8) {
        s.copy_from_slice(&v.to_le_bytes());
    }
}

/// The ring mapping, as both sides see it.
#[derive(Clone, Copy)]
pub struct Ring {
    pub base: *mut u8,
}

// SAFETY: shared memory accessed through atomics (headers) and copies (payloads).
unsafe impl Send for Ring {}
// SAFETY: as for Send above: headers are atomics and payloads are copied, so `&Ring` may be
// shared across threads.
unsafe impl Sync for Ring {}

impl Ring {
    #[inline]
    pub fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off.is_multiple_of(4) && off + 4 <= TOTAL_SIZE);
        // SAFETY: every caller passes a constant in-range, aligned offset.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }
    #[inline]
    pub fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off.is_multiple_of(8) && off + 8 <= TOTAL_SIZE);
        // SAFETY: as above.
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }
    #[inline]
    pub fn channel(i: usize) -> usize {
        HEADER_SIZE + i * CHANNEL_SIZE
    }
    #[inline]
    pub fn ch32(&self, ch: usize, field: usize) -> &AtomicU32 {
        self.a32(Self::channel(ch) + field)
    }
    #[inline]
    pub fn pending(&self, word: usize) -> &AtomicU64 {
        self.a64(H_PENDING + word * 8)
    }
    /// Field `field` (`DQ_*`) of deferred-close slot `slot`.
    #[inline]
    pub fn dq32(&self, slot: usize, field: usize) -> &AtomicU32 {
        debug_assert!(slot < DQ_SLOTS && field + 4 <= DQ_SLOT_SIZE);
        self.a32(DQ_BASE + slot * DQ_SLOT_SIZE + field)
    }
    /// The payload area of channel `ch`.
    #[inline]
    pub fn payload(&self, ch: usize) -> *mut u8 {
        // SAFETY: in range for ch < CHANNELS.
        unsafe { self.base.add(Self::channel(ch) + CH_HEADER) }
    }
}

const _: () = assert!(TOTAL_SIZE < (1usize << 31));
