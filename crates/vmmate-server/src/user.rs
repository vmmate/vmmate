// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The user (window manager + message queue) mirror's shared-memory layout
//! (docs/designs/vmmate-server.md, "User mirror"). Two files per environment in the
//! wineserver's directory:
//!
//! - `vmmate-user` (read-only in clients, written only by the owner of the window manager
//!   state: today the wineserver through patch 0049, later the native vmmate-server):
//!
//! ```text
//! header      4 KiB   magic, version, sizes, server start time, epoch, hook generation, writer state
//! casemap     64 KiB  the server's lower-case table (l_intl.nls): atom names compare exactly
//!                     as `memicmp_strW` compares them
//! index               record key -> record (open addressing, seqlocked, tagged by epoch)
//! heap                records, bump-allocated; a full heap or index starts a new epoch
//! ```
//!
//!   Records: a window's properties (`KIND_PROPS`, key = the handle's table index), the
//!   global atom table (`KIND_ATOMS`), a thread's hook chains (`KIND_HOOKS`, key = thread id:
//!   its queue's hook table and its desktop's global hook table).
//!
//! - `vmmate-user-rw` (read-write in clients): one 128-byte slot per thread id index
//!   (`tid >> 2`) holding how many hook chains the thread is calling that it started in
//!   process (per hook id), so that the server keeps a hook a chain still uses when it is
//!   removed (Wine's `hook_table.counts`, split between the server and the clients). The
//!   server zeroes a slot when a thread is created and when it goes. A client that writes
//!   another thread's slot changes only when dead hooks of its own environment are freed.
//!
//! Readers never trust the mappings: every offset and length is bounds-checked, every read of
//! mutable state is validated by a sequence counter and the epoch afterwards, and anything
//! unexpected is a miss (the request goes to the server).

use crate::layout::{View, hash_u64};

pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMUSRM1");
pub const VERSION: u32 = 2;

pub const HEADER_SIZE: usize = 4096;
pub const CASEMAP_OFF: usize = HEADER_SIZE;
pub const CASEMAP_MAX: usize = 32768;
pub const INDEX_OFF: usize = CASEMAP_OFF + CASEMAP_MAX * 2;
pub const INDEX_SLOTS: usize = 1 << 15;
pub const SLOT_SIZE: usize = 32;
pub const HEAP_OFF: usize = INDEX_OFF + INDEX_SLOTS * SLOT_SIZE;
pub const HEAP_SIZE: usize = 16 << 20;
pub const TOTAL_SIZE: usize = HEAP_OFF + HEAP_SIZE;
pub const INDEX_BITS: u32 = INDEX_SLOTS.trailing_zeros();
const _: () = assert!(INDEX_SLOTS.is_power_of_two());

// header fields
pub const H_MAGIC: usize = 0;
pub const H_VERSION: usize = 8;
pub const H_TOTAL: usize = 16;
pub const H_SERVER_START: usize = 24;
pub const H_EPOCH: usize = 32;
pub const H_CASEMAP_LEN: usize = 40;
pub const H_WRITER_PID: usize = 44;
/// Bumped when any global hook table or a thread's desktop changes: every hook record
/// published before is stale.
pub const H_HOOK_GEN: usize = 48;
/// What the server that wrote this mirror supports (FEAT_*), written at its start (before any
/// client connects).
pub const H_FEATURES: usize = 56;
/// The server runs `vmm_batch` requests (patch 0050).
pub const FEAT_BATCH: u32 = 1;
/// The server parks its 16 ms KUSER_SHARED_DATA clock while no client thread runs
/// (docs/designs/server-idle-tick.md): clients keep their `RW_RUNNING` word.
pub const FEAT_IDLE_TICK: u32 = 2;
/// K9b: clients answer `find_atom` from the atoms record (`VMMATE_NT_ON=atoms` in the server's environment);
/// the server republishes a dropped atoms record in its `find_atom` handler.
pub const FEAT_ATOMS: u32 = 4;
/// K9d: clients serve `WH_WINEVENT` chains (`start_hook_chain`, `get_hook_info`) whose walk meets only
/// in-context hooks (`VMMATE_NT_ON=winevent` in the server's environment; docs/designs/k9-server-trips.md §7).
pub const FEAT_WINEVENT: u32 = 8;
/// C1: while the clock tick is parked, a woken client writes KUSER's clocks itself under the writer token
/// ([`RW_KUSER_TOKEN`]) and posts the unpark (docs/designs/c1-idle-unpark.md; `VMMATE_IDLE_UNPARK=0` in
/// the server's environment: off).
pub const FEAT_KUSER_UNPARK: u32 = 16;
/// The server's clock tick is parked (u32, 0/1; server-written, docs/designs/server-idle-tick.md).
/// A client thread that becomes running reads it (acquire) after publishing its `RW_RUNNING`.
pub const H_TICK_PARKED: usize = 60;
const _: () = assert!(H_TICK_PARKED >= H_FEATURES + 4 && H_TICK_PARKED + 4 <= W_BUMP);
const _: () = assert!(H_FEATURES >= H_HOOK_GEN + 8 && H_FEATURES + 4 <= W_BUMP);
// writer-private state (in the mapping so that it can be inspected; readers ignore it)
pub const W_BUMP: usize = 1024;
pub const W_LIVE: usize = 1028;
pub const W_TOMB: usize = 1032;
pub const W_RESETS: usize = 1036;
pub const W_PUBLISHED: usize = 1040; // u64
pub const W_DROPPED: usize = 1048; // u64

// index slot: seq u32, epoch u32 (low bits), key u64, off u32, len u32 (0 = tombstone)
pub const I_SEQ: usize = 0;
pub const I_EPOCH: usize = 4;
pub const I_KEY: usize = 8;
pub const I_OFF: usize = 16;
pub const I_LEN: usize = 20;

// record header (offsets relative to the record)
pub const R_KEY: usize = 0; // u64
pub const R_LEN: usize = 8;
pub const R_KIND: usize = 12;
pub const R_BODY: usize = 16;

pub const KIND_PROPS: u32 = 1;
pub const KIND_ATOMS: u32 = 2;
pub const KIND_HOOKS: u32 = 3;

#[inline]
pub fn key_of(kind: u32, id: u32) -> u64 {
    ((kind as u64) << 56) | id as u64
}

// KIND_PROPS body: handle u32, count u32, then `count` entries of PE_SIZE (the server's
// array order, free entries left out). Names are resolved through the atom table record: a
// window holds atoms, and an atom's name can change under it (GlobalDeleteAtom can free an
// atom a property still uses, and the number be reused).
pub const P_HANDLE: usize = R_BODY;
pub const P_COUNT: usize = R_BODY + 4;
pub const P_ENTRIES: usize = R_BODY + 8;
// property entry: atom u32, type u32, data u64
pub const PE_ATOM: usize = 0;
pub const PE_TYPE: usize = 4;
pub const PE_DATA: usize = 8;
pub const PE_SIZE: usize = 16;
/// `server/window.c` `enum property_type`
pub const PROP_TYPE_STRING: u32 = 1;
pub const PROP_TYPE_ATOM: u32 = 2;

// KIND_ATOMS body: count u32, buckets u32 (a power of two), then `count` entries of AE_SIZE,
// then `buckets` u16 (entry index + 1, 0 = empty; linear probing on `name_hash`), then names
pub const A_COUNT: usize = R_BODY;
pub const A_BUCKETS: usize = R_BODY + 4;
pub const A_ENTRIES: usize = R_BODY + 8;
// atom entry: atom u32, len u32 (bytes), name_off u32, pad u32
pub const AE_ATOM: usize = 0;
pub const AE_LEN: usize = 4;
pub const AE_NAME_OFF: usize = 8;
pub const AE_SIZE: usize = 16;

/// `include/winuser.h`: WH_MINHOOK .. WH_WINEVENT (Wine's NB_HOOKS)
pub const WH_MINHOOK: i32 = -1;
pub const WH_KEYBOARD_LL: i32 = 13;
pub const WH_MOUSE_LL: i32 = 14;
pub const WH_WINEVENT: i32 = 15;
pub const NB_HOOKS: usize = (WH_WINEVENT - WH_MINHOOK + 1) as usize;
pub const WINEVENT_INCONTEXT: u32 = 0x0004;
pub const WINEVENT_SKIPOWNTHREAD: u32 = 0x0001;
pub const WINEVENT_SKIPOWNPROCESS: u32 = 0x0002;

// KIND_HOOKS body: tid u32, hook gen u32 (low bits of H_HOOK_GEN when published), count
// u32, flags u32 (HF_*), chains [2 tables][NB_HOOKS] x (start u16, count u16), hooks, names
pub const K_TID: usize = R_BODY;
pub const K_GEN: usize = R_BODY + 4;
pub const K_COUNT: usize = R_BODY + 8;
pub const K_FLAGS: usize = R_BODY + 12;
pub const K_CHAINS: usize = R_BODY + 16;
pub const K_HOOKS: usize = K_CHAINS + 2 * NB_HOOKS * 4;
/// The thread has a queue hook table / its desktop has a global hook table.
pub const HF_QUEUE: u32 = 1;
pub const HF_GLOBAL: u32 = 2;
// hook entry
pub const HE_HANDLE: usize = 0;
pub const HE_PID: usize = 4;
pub const HE_PROC: usize = 8; // u64; 0 = removed while its chain was in use
pub const HE_TID: usize = 16;
pub const HE_FLAGS: usize = 20;
pub const HE_EVMIN: usize = 24;
pub const HE_EVMAX: usize = 28;
pub const HE_UNICODE: usize = 32;
pub const HE_MODLEN: usize = 36;
pub const HE_MOD_OFF: usize = 40;
pub const HE_TABLE: usize = 44; // u16: 0 queue, 1 global
pub const HE_INDEX: usize = 46; // u16: id - WH_MINHOOK
pub const HE_SIZE: usize = 48;
const _: () = assert!(K_HOOKS.is_multiple_of(8));

/// Largest record published.
pub const RECORD_MAX: usize = 256 << 10;

// read-write file: per thread id index, the client-counted hook chains in use
pub const RW_SLOTS: usize = 1 << 16;
pub const RW_SLOT_SIZE: usize = 128;
pub const RW_SIZE: usize = RW_SLOTS * RW_SLOT_SIZE;
const _: () = assert!(NB_HOOKS * 4 <= RW_SLOT_SIZE);

/// Offset in a thread's read-write slot (patch 0061): how many records the server dropped while
/// it ran this thread's requests (u64), for verify mode to tell its own changes from other
/// threads' (`Reader::drops`).
pub const RW_DROPS: usize = 120;
const _: () = assert!(NB_HOOKS * 4 <= RW_DROPS && RW_DROPS + 8 <= RW_SLOT_SIZE);
/// Offset in a thread's read-write slot: 1 while the thread runs (not blocked in a wait), u32.
/// The server sets it when it creates the thread and clears it when the thread is gone; the
/// thread clears it right before each blocking wait and sets it on every return
/// (docs/designs/server-idle-tick.md).
pub const RW_RUNNING: usize = 112;
const _: () = assert!(NB_HOOKS * 4 <= RW_RUNNING && RW_RUNNING + 4 <= RW_DROPS);

/// Offset in the read-write file (slot 0, which no thread has): the KUSER clock's writer token while the
/// idle tick is parked (u32, `crate::kusertick` TOKEN_*; docs/designs/c1-idle-unpark.md).
pub const RW_KUSER_TOKEN: usize = 0;
/// Slot 0 too: bumped by every client take of the token (u32), so the server ages one take, not a holder id.
pub const RW_KUSER_GEN: usize = 4;

/// The read-write slot of a thread id, if it has one. Wine's thread ids are multiples of 4 from 4 on,
/// so slot 0 holds the file's own words ([`RW_KUSER_TOKEN`]).
#[inline]
pub fn rw_slot(tid: u32) -> Option<usize> {
    let i = (tid >> 2) as usize;
    (i != 0 && i < RW_SLOTS).then_some(i * RW_SLOT_SIZE)
}

/// `server/user.c` `handle_to_entry`: the table index of a user handle.
#[inline]
pub fn handle_index(h: u32) -> Option<u32> {
    let low = (h & 0xffff) as i32;
    let i = (low - 0x20) >> 1; // FIRST_USER_HANDLE
    (i >= 0).then_some(i as u32)
}

/// `handle_to_entry`'s generation rule: does `h` name the object whose full handle is `full`?
#[inline]
pub fn handle_matches(h: u32, full: u32) -> bool {
    if handle_index(h) != handle_index(full) {
        return false;
    }
    let g = h >> 16;
    g == 0 || g == 0xffff || g == full >> 16
}

#[inline]
pub fn slot(i: usize) -> usize {
    INDEX_OFF + i * SLOT_SIZE
}

/// The lower-case mapping (`server/unicode.c` `to_lower`), read from this mapping's table.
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

/// Hash of an atom name over its lower-cased characters (this mirror's own bucket hash).
#[inline]
pub fn name_hash_step(h: u32, lower: u16) -> u32 {
    h.wrapping_mul(65599).wrapping_add(lower as u32)
}

/// Buckets for `n` atoms: a power of two, at least twice `n`.
#[inline]
pub fn atom_buckets(n: usize) -> usize {
    (2 * n).next_power_of_two().max(16)
}

#[inline]
pub fn index_hash(key: u64) -> usize {
    hash_u64(key, INDEX_BITS)
}

// ---- window records (get_window_info, get_window_tree, get_window_list, get_window_region)

pub const KIND_WIN: u32 = 4;
pub const KIND_CHILDREN: u32 = 5;
/// phase 4 (patch 0060): a thread's caret (its thread input's, when not shared), key = thread id
pub const KIND_CARET: u32 = 6;
pub const CR_TID: usize = R_BODY;
pub const CR_CARET: usize = R_BODY + 4;
pub const CR_RECT: usize = R_BODY + 8; // 4 x i32
pub const CR_HIDE: usize = R_BODY + 24; // i32
pub const CR_STATE: usize = R_BODY + 28; // i32
pub const CR_SIZE: usize = R_BODY + 32;

/// phase 4 (patch 0061): a window's update state (key = the handle's table index): its paint
/// flags (the update bits), DPI and update region, republished by the server after every
/// request that changed it
pub const KIND_UPDATE: u32 = 7;
pub const U_HANDLE: usize = R_BODY;
/// `paint_flags & PAINT_UPDATE_FLAGS`
pub const U_PAINT: usize = R_BODY + 4;
/// `get_window_dpi` (0: unaware, the monitor's)
pub const U_DPI: usize = R_BODY + 8;
/// `get_monitor_dpi`
pub const U_MDPI: usize = R_BODY + 12;
/// UF_*
pub const U_FLAGS: usize = R_BODY + 16;
/// rectangles of the update region (window coordinates), 4 x i32 each
pub const U_NRECTS: usize = R_BODY + 20;
pub const U_RECTS: usize = R_BODY + 24;
/// has an update region (`update_region` not NULL; it may still have no rectangles)
pub const UF_REGION: u32 = 1;
/// `server/window.c` update paint flags
pub const PAINT_INTERNAL: u32 = 0x0010;
pub const PAINT_ERASE: u32 = 0x0020;
pub const PAINT_NONCLIENT: u32 = 0x0040;
pub const PAINT_DELAYED_ERASE: u32 = 0x0080;
pub const PAINT_UPDATE_FLAGS: u32 =
    PAINT_INTERNAL | PAINT_ERASE | PAINT_NONCLIENT | PAINT_DELAYED_ERASE;

// KIND_WIN body (key = the window handle's table index)
pub const W_HANDLE: usize = R_BODY;
/// parent's full handle, 0 for a desktop window (no parent)
pub const W_PARENT: usize = R_BODY + 4;
pub const W_OWNER: usize = R_BODY + 8;
pub const W_FLAGS: usize = R_BODY + 12;
/// owning thread id, 0 once detached from its thread
pub const W_TID: usize = R_BODY + 16;
pub const W_STYLE: usize = R_BODY + 20;
pub const W_EXSTYLE: usize = R_BODY + 24;
pub const W_LAST_ACTIVE: usize = R_BODY + 28;
pub const W_ID: usize = R_BODY + 32; // u64
pub const W_INSTANCE: usize = R_BODY + 40; // u64
pub const W_USERDATA: usize = R_BODY + 48; // u64
pub const W_PRIV_OFF: usize = R_BODY + 56; // i32
pub const W_PRIV_LEN: usize = R_BODY + 60; // i32
pub const W_NEXTRA: usize = R_BODY + 64;
pub const W_NRECTS: usize = R_BODY + 68;
pub const W_VISIBLE: usize = R_BODY + 72; // 4 x i32
/// phase 4 (patch 0053): the window, client and surface rectangles (parent client coordinates)
pub const W_WINDOW: usize = R_BODY + 88; // 4 x i32
pub const W_CLIENT: usize = R_BODY + 104; // 4 x i32
pub const W_SURFACE: usize = R_BODY + 120; // 4 x i32
/// the server's paint flags masked to PAINT_CLIENT_FLAGS | PAINT_PIXEL_FORMAT_CHILD
pub const W_PAINT: usize = R_BODY + 136;
/// the process id of the window's thread (0: no thread)
pub const W_PID: usize = R_BODY + 140;
/// the window's extra bytes, then (4-aligned) its region's rectangles (4 x i32 each)
pub const W_EXTRA: usize = R_BODY + 144;
/// `is_linked`: in its parent's Z-order list
pub const WF_LINKED: u32 = 1;
pub const WF_UNICODE: u32 = 2;
/// has a window region (`win_region`), whose rectangles follow the extra bytes
pub const WF_REGION: u32 = 4;

// KIND_CHILDREN body (key = the parent handle's table index): the parent's linked children in
// Z-order, each (full handle, thread id)
pub const C_PARENT: usize = R_BODY;
pub const C_COUNT: usize = R_BODY + 4;
pub const C_ENTRIES: usize = R_BODY + 8;
pub const CE_SIZE: usize = 8;

pub const WS_EX_LAYOUTRTL: u32 = 0x0040_0000;
pub const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_MINIMIZE: u32 = 0x2000_0000;
pub const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
// server/window.c paint flags kept in records (SET_WINPOS_* of protocol.def)
pub const PAINT_HAS_SURFACE: u32 = 0x01;
pub const PAINT_HAS_PIXEL_FORMAT: u32 = 0x02;
pub const PAINT_HAS_LAYERED_SURFACE: u32 = 0x04;
pub const PAINT_CLIENT_FLAGS: u32 = 0x07;
pub const PAINT_PIXEL_FORMAT_CHILD: u32 = 0x0100;
// get_visible_region flags (DCX_*)
pub const DCX_WINDOW: u32 = 0x0001;
pub const DCX_CLIPCHILDREN: u32 = 0x0008;
pub const DCX_PARENTCLIP: u32 = 0x0020;
