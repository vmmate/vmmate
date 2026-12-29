// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The user mirror's reader: answers `get_window_property`, `get_window_properties`,
//! `get_hook_info` and `start_hook_chain` requests in the client process, from the mapping,
//! exactly as the wineserver's handlers (`server/window.c`, `server/hook.c`, `server/atom.c`)
//! would, or reports a miss so the request goes to the server unchanged.
//!
//! Served only when everything is known: the record is present (published from the live
//! state), the handle names its object under the server's generation rule, the hook id is
//! not one with owner-thread rules (low-level hooks run in their owner thread; `WH_WINEVENT`
//! only with FEAT_WINEVENT, and a walk that meets an out-of-context WinEvent hook, which the
//! server posts to its owner, is left to the server), and every read validated. Errors other
//! than "no such atom" are always left to the server.
//!
//! `start_hook_chain` served here is counted in the thread's read-write slot instead of the
//! server's `hook_table.counts`; the matching `finish_hook_chain` is [`Reader::hook_finish`].

use crate::layout::View;
use crate::user::*;
use core::sync::atomic::{Ordering, fence};

pub const OP_GET_PROP: u32 = 1;
pub const OP_GET_PROPS: u32 = 2;
pub const OP_HOOK_INFO: u32 = 3;
pub const OP_HOOK_START: u32 = 4;
pub const OP_WIN_INFO: u32 = 5;
pub const OP_WIN_TREE: u32 = 6;
pub const OP_WIN_LIST: u32 = 7;
pub const OP_WIN_REGION: u32 = 8;
/// `get_visible_region` (phase 4a, patch 0053)
pub const OP_VIS_REGION: u32 = 9;
/// `find_atom` in the global atom table (K9b, docs/designs/k9-server-trips.md §6; only with FEAT_ATOMS)
pub const OP_FIND_ATOM: u32 = 10;

#[path = "user_overlay.rs"]
pub mod overlay;
#[path = "user_regions.rs"]
mod regions;
#[path = "user_update.rs"]
pub mod update;

pub const STATUS_OBJECT_NAME_NOT_FOUND: u32 = 0xc000_0034;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xc000_0023;
pub const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
const GWL_EXSTYLE: i32 = -20;
const GWL_STYLE: i32 = -16;
const GWLP_USERDATA: i32 = -21;
const GWLP_ID: i32 = -12;
const GWLP_HINSTANCE: i32 = -6;
const GWLP_WNDPROC: i32 = -4;
const MAX_USER_HANDLES: u32 = (0xffef - 0x20 + 1) >> 1;
const MAX_ATOM_LEN: u32 = 255;
const MAXINTATOM: u32 = 0xc000;

/// One request and, when served, its reply. The C bridge (patch 0049,
/// `dlls/ntdll/unix/server.c`) fills the request part from the request it was about to send
/// and copies the reply part into the reply it returns.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UserCall {
    /// request data (`get_window_property`: the property name)
    pub name: *const u8,
    /// the reply data buffer (`wine_server_set_reply`)
    pub reply: *mut u8,
    pub op: u32,
    /// window (properties) or hook (`get_hook_info`) handle
    pub handle: u32,
    pub atom: u32,
    /// request data bytes
    pub namelen: u32,
    pub reply_max: u32,
    /// the calling process and thread (Windows ids)
    pub pid: u32,
    pub tid: u32,
    /// hook id (`start_hook_chain`)
    pub id: i32,
    pub event: i32,
    pub get_next: i32,
    // reply
    pub error: u32,
    pub reply_size: u32,
    pub r_handle: u32,
    pub r_id: i32,
    pub r_pid: u32,
    pub r_tid: u32,
    pub r_unicode: i32,
    pub r_total: i32,
    /// property data
    pub r_data: u64,
    /// hook procedure
    pub r_proc: u64,
    /// `start_hook_chain`: counted in the thread's slot (its finish must be `hook_finish`)
    pub local: u32,
    pub pad: u32,
    // window requests
    /// `get_window_info`: offset and size of the value
    pub offset: i32,
    pub size: u32,
    /// `get_window_list`: children (recursive); `get_window_region`: surface
    pub flags: u32,
    /// `get_window_list`: the thread whose windows are listed (0: all)
    pub filter_tid: u32,
    /// `get_window_tree` reply: parent, owner, next, prev, first sibling, last sibling, first
    /// child, last child
    pub r_tree: [u32; 8],
    /// `get_window_region` reply: the visible rectangle
    pub r_rect: [i32; 4],
    /// `get_window_region` reply: total_size
    pub r_size: u32,
    pub pad2: u32,
    /// `get_visible_region` reply: win_rect (top_win is `r_handle`, top_rect `r_rect`)
    pub r_rect2: [i32; 4],
    /// `get_visible_region` reply: paint_flags
    pub r_flags: u32,
    pub pad3: u32,
    /// phase 4b (patch 0054): the calling thread's overlay of kept window writes (null: none)
    pub overlay: *mut u8,
    /// predictions: set_window_pos window, client and extra rectangles (`in_len` extra ones)
    pub in_rects: [i32; 16],
    /// predictions: set_window_info new_info, init_window_info is_unicode
    pub in_value: u64,
    pub in_len: u32,
    pub pad4: u32,
}

impl UserCall {
    pub fn new(op: u32) -> UserCall {
        UserCall {
            name: core::ptr::null(),
            reply: core::ptr::null_mut(),
            op,
            handle: 0,
            atom: 0,
            namelen: 0,
            reply_max: 0,
            pid: 0,
            tid: 0,
            id: 0,
            event: 0,
            get_next: 0,
            error: 0,
            reply_size: 0,
            r_handle: 0,
            r_id: 0,
            r_pid: 0,
            r_tid: 0,
            r_unicode: 0,
            r_total: 0,
            r_data: 0,
            r_proc: 0,
            local: 0,
            pad: 0,
            offset: 0,
            size: 0,
            flags: 0,
            filter_tid: 0,
            r_tree: [0; 8],
            r_rect: [0; 4],
            r_size: 0,
            pad2: 0,
            r_rect2: [0; 4],
            r_flags: 0,
            pad3: 0,
            overlay: core::ptr::null_mut(),
            in_rects: [0; 16],
            in_value: 0,
            in_len: 0,
            pad4: 0,
        }
    }
    fn clear_reply(&mut self) {
        self.error = 0;
        self.reply_size = 0;
        self.r_handle = 0;
        self.r_id = 0;
        self.r_pid = 0;
        self.r_tid = 0;
        self.r_unicode = 0;
        self.r_total = 0;
        self.r_data = 0;
        self.r_proc = 0;
        self.local = 0;
        self.r_tree = [0; 8];
        self.r_rect = [0; 4];
        self.r_size = 0;
        self.r_rect2 = [0; 4];
        self.r_flags = 0;
    }
}

/// A validated look at one record.
#[derive(Clone, Copy)]
struct Rec {
    off: usize,
    len: usize,
    slot: usize,
    seq: u32,
}

pub struct Reader {
    pub v: View,
    pub rw: View,
    casemap_len: usize,
}

/// One hook entry of a hook record, read.
#[derive(Clone, Copy)]
struct Hook {
    handle: u32,
    pid: u32,
    proc_: u64,
    tid: u32,
    flags: u32,
    evmin: i32,
    evmax: i32,
    unicode: u32,
    modlen: u32,
    mod_off: u32,
    table: u16,
    index: u16,
}

impl Reader {
    /// Check a mapping's header. `server_start` must be the connected server's.
    pub fn new(v: View, rw: View, server_start: i64) -> Option<Reader> {
        if v.size < TOTAL_SIZE
            || rw.size < RW_SIZE
            || v.a64(H_MAGIC).load(Ordering::Acquire) != MAGIC
        {
            return None;
        }
        if v.ld32(H_VERSION) != VERSION
            || v.ld64(H_TOTAL) as usize > v.size
            || v.ld64(H_SERVER_START) as i64 != server_start
        {
            return None;
        }
        let casemap_len = v.ld32(H_CASEMAP_LEN) as usize;
        if casemap_len == 0 || casemap_len > CASEMAP_MAX {
            return None;
        }
        Some(Reader { v, rw, casemap_len })
    }

    fn epoch(&self) -> u64 {
        self.v.a64(H_EPOCH).load(Ordering::Acquire)
    }

    /// Records dropped so far (and epochs started), and how many of the drops happened while the
    /// server ran thread `tid`'s requests (patch 0061: verify mode tells changes another thread
    /// made between a read and its check from its own).
    pub fn drops(&self, tid: u32) -> (u64, u64) {
        let all = self
            .v
            .ld64(W_DROPPED)
            .wrapping_add(self.v.ld32(W_RESETS) as u64);
        let own = rw_slot(tid).map_or(0, |at| self.rw.a64(at + RW_DROPS).load(Ordering::Acquire));
        (all, own)
    }

    fn record(&self, key: u64, epoch: u64, kind: u32) -> Option<Rec> {
        let ep = epoch as u32;
        let mut i = index_hash(key);
        for _ in 0..INDEX_SLOTS {
            let s = slot(i);
            let seq = self.v.a32(s + I_SEQ).load(Ordering::Acquire);
            if self.v.ld32(s + I_EPOCH) != ep {
                return None;
            }
            if seq & 1 == 0 && self.v.ld64(s + I_KEY) == key {
                let off = self.v.ld32(s + I_OFF) as usize;
                let len = self.v.ld32(s + I_LEN) as usize;
                fence(Ordering::Acquire);
                if self.v.ld32(s + I_SEQ) != seq || len == 0 {
                    return None;
                }
                if off < HEAP_OFF
                    || !(R_BODY..=RECORD_MAX).contains(&len)
                    || !self.v.ok(off, len)
                    || off + len > HEAP_OFF + HEAP_SIZE
                {
                    return None;
                }
                if self.v.rd64(off + R_KEY)? != key || self.v.rd32(off + R_KIND)? != kind {
                    return None;
                }
                return Some(Rec {
                    off,
                    len,
                    slot: s,
                    seq,
                });
            }
            if seq & 1 != 0 && self.v.ld64(s + I_KEY) == key {
                return None; // being written
            }
            i = (i + 1) & (INDEX_SLOTS - 1);
        }
        None
    }

    fn still(&self, r: &Rec) -> bool {
        self.v.ld32(r.slot + I_SEQ) == r.seq
    }

    /// A u32 of a record at record offset `at`, checked.
    fn f32(&self, r: &Rec, at: usize) -> Option<u32> {
        if at.checked_add(4)? > r.len {
            return None;
        }
        self.v.rd32(r.off + at)
    }
    fn f16(&self, r: &Rec, at: usize) -> Option<u16> {
        if at.checked_add(2)? > r.len {
            return None;
        }
        self.v.rd16(r.off + at)
    }
    fn f64(&self, r: &Rec, at: usize) -> Option<u64> {
        if at.checked_add(8)? > r.len {
            return None;
        }
        self.v.rd64(r.off + at)
    }

    /// (offset in the mapping) of `len` bytes at record offset `at`, checked.
    fn span(&self, r: &Rec, at: u32, len: u32) -> Option<usize> {
        let (at, len) = (at as usize, len as usize);
        if at.checked_add(len)? > r.len {
            return None;
        }
        Some(r.off + at)
    }

    /// `server/unicode.c` `memicmp_strW` over `len` bytes: equal?
    fn same_name(&self, a: usize, b: *const u8, len: usize) -> Option<bool> {
        for i in 0..len / 2 {
            let ca = self.v.rd16(a + i * 2)?;
            // SAFETY: `b` is the request's name, valid for `len` bytes.
            let cb = u16::from_le_bytes(unsafe {
                core::ptr::read_unaligned(b.add(i * 2) as *const [u8; 2])
            });
            if to_lower(&self.v, self.casemap_len, ca)? != to_lower(&self.v, self.casemap_len, cb)?
            {
                return Some(false);
            }
        }
        Some(true)
    }

    /// Copy `len` bytes at mapping offset `src` into the reply buffer at `at`.
    fn out(&self, c: &UserCall, at: u32, src: usize, len: u32) -> bool {
        if len == 0 {
            return true;
        }
        if c.reply.is_null() || at.checked_add(len).is_none_or(|e| e > c.reply_max) {
            return false;
        }
        // SAFETY: the reply buffer holds reply_max bytes (UserCall contract), checked above.
        unsafe { self.v.copy_out(src, c.reply.add(at as usize), len as usize) }
    }
    fn out_bytes(c: &UserCall, at: u32, bytes: &[u8]) -> bool {
        let len = bytes.len() as u32;
        if c.reply.is_null() || at.checked_add(len).is_none_or(|e| e > c.reply_max) {
            return false;
        }
        // SAFETY: as above.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), c.reply.add(at as usize), bytes.len())
        };
        true
    }

    /// Serve one request. True when `c` holds the reply (the request must not go to the
    /// server); false for a miss (nothing in `c` is meaningful, the reply buffer may have
    /// been written).
    pub fn serve(&self, c: &mut UserCall) -> bool {
        c.clear_reply();
        match c.op {
            OP_GET_PROP => self.get_prop(c),
            OP_GET_PROPS => self.get_props(c),
            OP_HOOK_INFO => self.hook_info(c),
            OP_HOOK_START => self.hook_start(c),
            OP_WIN_INFO => self.win_info(c),
            OP_WIN_TREE => self.win_tree(c),
            OP_WIN_LIST => self.win_list(c),
            OP_WIN_REGION if c.flags != 0 => self.surface_region(c),
            OP_WIN_REGION => self.win_region(c),
            OP_VIS_REGION => self.vis_region(c),
            OP_FIND_ATOM => self.find_atom_op(c),
            _ => false,
        }
    }

    // ---------------------------------------------------------------- properties

    fn props_rec(&self, handle: u32, epoch: u64) -> Option<(Rec, u32)> {
        let rec = self.record(key_of(KIND_PROPS, handle_index(handle)?), epoch, KIND_PROPS)?;
        let full = self.f32(&rec, P_HANDLE)?;
        if !handle_matches(handle, full) {
            return None;
        }
        let n = self.f32(&rec, P_COUNT)?;
        if (P_ENTRIES as u64 + n as u64 * PE_SIZE as u64) > rec.len as u64 {
            return None;
        }
        Some((rec, n))
    }

    /// `server/atom.c` `get_int_atom_value`
    fn int_atom(c: &UserCall, len: usize) -> u32 {
        let ch = |i: usize| -> u16 {
            // SAFETY: i < len / 2, inside the request name.
            u16::from_le_bytes(unsafe {
                core::ptr::read_unaligned(c.name.add(i * 2) as *const [u8; 2])
            })
        };
        if ch(0) != b'#' as u16 {
            return 0;
        }
        let mut ret = 0u32;
        for i in 1..len / 2 {
            let d = ch(i);
            if !(b'0' as u16..=b'9' as u16).contains(&d) {
                return 0;
            }
            ret = ret * 10 + (d - b'0' as u16) as u32;
            if ret >= MAXINTATOM {
                return 0;
            }
        }
        ret
    }

    fn get_prop(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let Some((rec, n)) = self.props_rec(c.handle, epoch) else {
            return false;
        };
        // `get_req_unicode_str`: whole characters
        let namelen = (c.namelen & !1) as usize;
        let mut atoms_rec = None;
        let atom;
        if namelen > 0 {
            if c.name.is_null() || namelen > (MAX_ATOM_LEN * 2) as usize {
                return false; // STATUS_INVALID_PARAMETER from find_atom
            }
            let int = Self::int_atom(c, namelen);
            if int != 0 {
                atom = int;
            } else {
                // `find_atom` in the global atom table
                let Some(ar) = self.record(key_of(KIND_ATOMS, 0), epoch, KIND_ATOMS) else {
                    return false;
                };
                let Some(found) = self.find_atom(&ar, c.name, namelen) else {
                    return false;
                };
                atoms_rec = Some(ar);
                match found {
                    Some(a) => atom = a,
                    None => {
                        c.error = STATUS_OBJECT_NAME_NOT_FOUND;
                        atom = 0;
                    }
                }
            }
        } else {
            atom = c.atom;
        }
        if atom != 0 {
            for i in 0..n as usize {
                let e = P_ENTRIES + i * PE_SIZE;
                let Some(a) = self.f32(&rec, e + PE_ATOM) else {
                    return false;
                };
                if a == atom {
                    let Some(d) = self.f64(&rec, e + PE_DATA) else {
                        return false;
                    };
                    c.r_data = d;
                    break;
                }
            }
        }
        fence(Ordering::Acquire);
        self.still(&rec) && atoms_rec.is_none_or(|a| self.still(&a)) && self.epoch() == epoch
    }

    /// K9b: `server/atom.c` `find_atom` on the global table, from the atoms record (FEAT_ATOMS: the server
    /// republishes a dropped record in its `find_atom` handler). The atom in `r_data`. An empty or over-long
    /// name takes the request path (the server's status), as does a missing or changed record. `add_atom` and
    /// `delete_atom` drop the record inside their request, before the reply, when a name comes or goes.
    fn find_atom_op(&self, c: &mut UserCall) -> bool {
        if self.v.a32(H_FEATURES).load(Ordering::Acquire) & FEAT_ATOMS == 0 {
            return false;
        }
        // `get_req_unicode_str`: whole characters
        let namelen = (c.namelen & !1) as usize;
        if namelen == 0 || c.name.is_null() || namelen > (MAX_ATOM_LEN * 2) as usize {
            return false;
        }
        let int = Self::int_atom(c, namelen);
        if int != 0 {
            c.r_data = int as u64;
            return true;
        }
        let epoch = self.epoch();
        let Some(ar) = self.record(key_of(KIND_ATOMS, 0), epoch, KIND_ATOMS) else {
            return false;
        };
        let Some(found) = self.find_atom(&ar, c.name, namelen) else {
            return false;
        };
        match found {
            Some(a) => c.r_data = a as u64,
            None => c.error = STATUS_OBJECT_NAME_NOT_FOUND,
        }
        fence(Ordering::Acquire);
        self.still(&ar) && self.epoch() == epoch
    }

    /// The atom of `name` in the atom table record: Some(Some(atom)), Some(None) when the
    /// table has no such name, None when the record is unusable.
    fn find_atom(&self, ar: &Rec, name: *const u8, namelen: usize) -> Option<Option<u32>> {
        let n = self.f32(ar, A_COUNT)? as usize;
        let nb = self.f32(ar, A_BUCKETS)? as usize;
        if !nb.is_power_of_two() || nb > 1 << 17 {
            return None;
        }
        let buckets = A_ENTRIES + AE_SIZE * n;
        if (buckets + 2 * nb) as u64 > ar.len as u64 {
            return None;
        }
        let mut h = 0u32;
        for i in 0..namelen / 2 {
            // SAFETY: the request's name, valid for namelen bytes.
            let ch = u16::from_le_bytes(unsafe {
                core::ptr::read_unaligned(name.add(i * 2) as *const [u8; 2])
            });
            h = name_hash_step(h, to_lower(&self.v, self.casemap_len, ch)?);
        }
        let mut b = h as usize & (nb - 1);
        for _ in 0..nb {
            let slot = self.f16(ar, buckets + 2 * b)? as usize;
            if slot == 0 {
                return Some(None);
            }
            if slot > n {
                return None;
            }
            let e = A_ENTRIES + (slot - 1) * AE_SIZE;
            let len = self.f32(ar, e + AE_LEN)?;
            if len as usize == namelen {
                let at = self.span(ar, self.f32(ar, e + AE_NAME_OFF)?, len)?;
                if self.same_name(at, name, namelen)? {
                    return Some(Some(self.f32(ar, e + AE_ATOM)?));
                }
            }
            b = (b + 1) & (nb - 1);
        }
        None
    }

    fn get_props(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let Some((rec, n)) = self.props_rec(c.handle, epoch) else {
            return false;
        };
        c.r_total = n as i32;
        let count = n.min(c.reply_max / 16);
        for i in 0..count as usize {
            let e = P_ENTRIES + i * PE_SIZE;
            let (Some(a), Some(t), Some(d)) = (
                self.f32(&rec, e + PE_ATOM),
                self.f32(&rec, e + PE_TYPE),
                self.f64(&rec, e + PE_DATA),
            ) else {
                return false;
            };
            // struct property_data { atom_t atom; int string; lparam_t data; }
            let mut pd = [0u8; 16];
            pd[0..4].copy_from_slice(&a.to_le_bytes());
            pd[4..8].copy_from_slice(&((t == PROP_TYPE_STRING) as u32).to_le_bytes());
            pd[8..16].copy_from_slice(&d.to_le_bytes());
            if !Self::out_bytes(c, (i * 16) as u32, &pd) {
                return false;
            }
        }
        c.reply_size = count * 16;
        fence(Ordering::Acquire);
        self.still(&rec) && self.epoch() == epoch
    }

    // ---------------------------------------------------------------- hooks

    /// This thread's hook record, current for the hook generation.
    fn hooks_rec(&self, tid: u32, epoch: u64) -> Option<(Rec, u64, u32, u32)> {
        let hgen = self.v.a64(H_HOOK_GEN).load(Ordering::Acquire);
        let rec = self.record(key_of(KIND_HOOKS, tid), epoch, KIND_HOOKS)?;
        if self.f32(&rec, K_TID)? != tid || self.f32(&rec, K_GEN)? != hgen as u32 {
            return None;
        }
        let n = self.f32(&rec, K_COUNT)?;
        if (K_HOOKS as u64 + n as u64 * HE_SIZE as u64) > rec.len as u64 {
            return None;
        }
        let flags = self.f32(&rec, K_FLAGS)?;
        Some((rec, hgen, n, flags))
    }

    fn hook_at(&self, rec: &Rec, i: usize) -> Option<Hook> {
        let e = K_HOOKS + i * HE_SIZE;
        Some(Hook {
            handle: self.f32(rec, e + HE_HANDLE)?,
            pid: self.f32(rec, e + HE_PID)?,
            proc_: self.f64(rec, e + HE_PROC)?,
            tid: self.f32(rec, e + HE_TID)?,
            flags: self.f32(rec, e + HE_FLAGS)?,
            evmin: self.f32(rec, e + HE_EVMIN)? as i32,
            evmax: self.f32(rec, e + HE_EVMAX)? as i32,
            unicode: self.f32(rec, e + HE_UNICODE)?,
            modlen: self.f32(rec, e + HE_MODLEN)?,
            mod_off: self.f32(rec, e + HE_MOD_OFF)?,
            table: self.f16(rec, e + HE_TABLE)?,
            index: self.f16(rec, e + HE_INDEX)?,
        })
    }

    /// (start, count) of chain (table, index), checked against the hook count.
    fn chain(&self, rec: &Rec, n: u32, table: usize, index: usize) -> Option<(usize, usize)> {
        let c = K_CHAINS + (table * NB_HOOKS + index) * 4;
        let start = self.f16(rec, c)? as usize;
        let count = self.f16(rec, c + 2)? as usize;
        if start + count > n as usize {
            return None;
        }
        Some((start, count))
    }

    /// Hook ids served here: not the low-level hooks (run in their owner's thread, unless its
    /// process is suspended), and WH_WINEVENT only with FEAT_WINEVENT (K9d). An out-of-context
    /// WinEvent hook is posted to its owner while the server walks the chain, so a walk that
    /// meets one (`first_valid` → `Err`) is left to the server before anything is answered.
    fn served_index(&self, index: usize) -> bool {
        let id = index as i32 + WH_MINHOOK;
        if index >= NB_HOOKS || id == WH_KEYBOARD_LL || id == WH_MOUSE_LL {
            return false;
        }
        id != WH_WINEVENT || self.v.a32(H_FEATURES).load(Ordering::Acquire) & FEAT_WINEVENT != 0
    }

    /// `server/hook.c` `run_hook_in_thread` for the calling thread.
    fn runs_here(h: &Hook, c: &UserCall) -> bool {
        if h.pid != 0 && h.pid != c.pid {
            return false;
        }
        if h.flags & WINEVENT_SKIPOWNPROCESS != 0 && h.pid == c.pid {
            return false;
        }
        if h.tid != 0 && h.tid != c.tid {
            return false;
        }
        if h.flags & WINEVENT_SKIPOWNTHREAD != 0 && h.tid == c.tid {
            return false;
        }
        true
    }

    /// The first valid hook of entries `from..end` (`get_first_valid_hook` / the loop of
    /// `get_next_hook`): Ok(Some(i)), Ok(None) when there is none, Err(()) when the server
    /// would do something this port does not (an out-of-context hook).
    fn first_valid(
        &self,
        rec: &Rec,
        from: usize,
        end: usize,
        c: &UserCall,
    ) -> Result<Option<(usize, Hook)>, ()> {
        for i in from..end {
            let h = self.hook_at(rec, i).ok_or(())?;
            if h.proc_ != 0 && Self::runs_here(&h, c) && c.event >= h.evmin && c.event <= h.evmax {
                if h.flags & WINEVENT_INCONTEXT == 0 {
                    return Err(());
                }
                return Ok(Some((i, h)));
            }
        }
        Ok(None)
    }

    /// Reply with hook `h` (`get_hook_info` / `start_hook_chain` fields and module name).
    /// `truncate`: the module is cut to the reply buffer (get_hook_info) instead of missing.
    fn reply_hook(&self, rec: &Rec, h: &Hook, c: &mut UserCall, truncate: bool) -> bool {
        c.r_handle = h.handle;
        c.r_id = h.index as i32 + WH_MINHOOK;
        c.r_pid = 0;
        c.r_tid = 0;
        c.r_proc = h.proc_;
        c.r_unicode = h.unicode as i32;
        let mut len = h.modlen;
        if len > c.reply_max {
            if !truncate {
                return false;
            }
            len = c.reply_max;
        }
        let Some(src) = self.span(rec, h.mod_off, h.modlen) else {
            return false;
        };
        if !self.out(c, 0, src, len) {
            return false;
        }
        c.reply_size = len;
        true
    }

    fn hook_info(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let Some((rec, hgen, n, flags)) = self.hooks_rec(c.tid, epoch) else {
            return false;
        };
        let mut at = None;
        for i in 0..n as usize {
            let Some(h) = self.hook_at(&rec, i) else {
                return false;
            };
            if handle_matches(c.handle, h.handle) {
                at = Some((i, h));
                break;
            }
        }
        let Some((i, h)) = at else {
            return false; // another thread's hook, or no such hook: the server answers
        };
        if (h.tid != 0 && h.tid != c.tid) || !self.served_index(h.index as usize) {
            return false;
        }
        let target = if c.get_next != 0 {
            let (t, x) = (h.table as usize, h.index as usize);
            if t > 1 {
                return false;
            }
            let Some((start, count)) = self.chain(&rec, n, t, x) else {
                return false;
            };
            if i < start || i >= start + count {
                return false;
            }
            match self.first_valid(&rec, i + 1, start + count, c) {
                Err(()) => return false,
                Ok(Some((_, nh))) => Some(nh),
                Ok(None) if t == 0 && flags & HF_GLOBAL != 0 => {
                    let Some((gs, gc)) = self.chain(&rec, n, 1, x) else {
                        return false;
                    };
                    match self.first_valid(&rec, gs, gs + gc, c) {
                        Err(()) => return false,
                        Ok(f) => f.map(|(_, g)| g),
                    }
                }
                Ok(None) => None,
            }
        } else {
            Some(h)
        };
        if let Some(t) = target
            && !self.reply_hook(&rec, &t, c, true)
        {
            return false;
        }
        fence(Ordering::Acquire);
        self.still(&rec)
            && self.epoch() == epoch
            && self.v.a64(H_HOOK_GEN).load(Ordering::Acquire) == hgen
    }

    fn slot_count(&self, tid: u32, index: usize) -> Option<&core::sync::atomic::AtomicU32> {
        let s = rw_slot(tid)?;
        (index < NB_HOOKS).then(|| self.rw.a32(s + index * 4))
    }

    fn hook_start(&self, c: &mut UserCall) -> bool {
        if c.id < WH_MINHOOK || c.id > WH_WINEVENT {
            return false;
        }
        let index = (c.id - WH_MINHOOK) as usize;
        if !self.served_index(index) {
            return false;
        }
        let Some(cnt) = self.slot_count(c.tid, index) else {
            return false;
        };
        // Counted before the record is read (Dekker with the server, which drops the record
        // before it reads the count when it removes a hook): either the server sees this
        // chain in use and keeps a removed hook, or this read sees the record gone.
        cnt.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let served = self.hook_start_inner(c, index);
        if !served || c.local == 0 {
            cnt.fetch_sub(1, Ordering::SeqCst);
        }
        served
    }

    fn hook_start_inner(&self, c: &mut UserCall, index: usize) -> bool {
        let epoch = self.epoch();
        let Some((rec, hgen, n, _)) = self.hooks_rec(c.tid, epoch) else {
            return false;
        };
        let mut found = None;
        for t in 0..2 {
            let Some((start, count)) = self.chain(&rec, n, t, index) else {
                return false;
            };
            match self.first_valid(&rec, start, start + count, c) {
                Err(()) => return false,
                Ok(Some((_, h))) => {
                    found = Some(h);
                    break;
                }
                Ok(None) => {}
            }
        }
        if let Some(h) = found {
            if !self.reply_hook(&rec, &h, c, false) {
                return false;
            }
            c.local = 1;
        }
        fence(Ordering::SeqCst);
        self.still(&rec)
            && self.epoch() == epoch
            && self.v.a64(H_HOOK_GEN).load(Ordering::SeqCst) == hgen
    }

    /// K9d diagnostics (the request log only): why a hook request of thread `tid` for hook index
    /// `index` (`None`: the entries whose handle is `handle`, as for a `get_hook_info`, whose hook
    /// index the caller does not know) was not served, as text: the record's state and every
    /// matching entry (index, table, flags, filters, event range, live). The entries are read
    /// without the record's seqlock retry, so a line may be torn by a concurrent publish: it ends
    /// in " ok" when the record was still the same afterwards, else " torn". Returns the bytes
    /// written to `out`.
    pub fn hook_describe(
        &self,
        tid: u32,
        index: Option<usize>,
        handle: u32,
        out: &mut [u8],
    ) -> usize {
        use core::fmt::Write;
        struct W<'a>(&'a mut [u8], usize);
        impl Write for W<'_> {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let n = s.len().min(self.0.len() - self.1);
                self.0[self.1..self.1 + n].copy_from_slice(&s.as_bytes()[..n]);
                self.1 += n;
                Ok(())
            }
        }
        let mut w = W(out, 0);
        let feat = self.v.a32(H_FEATURES).load(Ordering::Acquire);
        let epoch = self.epoch();
        let Some((rec, hgen, n, flags)) = self.hooks_rec(tid, epoch) else {
            let _ = write!(
                w,
                "feat={feat:x} no-record gen={}",
                self.v.a64(H_HOOK_GEN).load(Ordering::Acquire)
            );
            return w.1;
        };
        let _ = write!(w, "feat={feat:x} gen={hgen} n={n} flags={flags:x}");
        for i in 0..n as usize {
            let Some(h) = self.hook_at(&rec, i) else {
                let _ = write!(w, " bad@{i}");
                break;
            };
            let hit = match index {
                Some(ix) => h.index as usize == ix,
                None => h.handle == handle,
            };
            if !hit {
                continue;
            }
            let _ = write!(
                w,
                " [i{} t{} f{:x} p{:x} t{:x} ev{:x}-{:x} {}]",
                h.index,
                h.table,
                h.flags,
                h.pid,
                h.tid,
                h.evmin,
                h.evmax,
                if h.proc_ != 0 { "live" } else { "dead" }
            );
        }
        fence(Ordering::SeqCst);
        let ok = self.still(&rec) && self.epoch() == epoch;
        let _ = write!(w, "{}", if ok { " ok" } else { " torn" });
        w.1
    }

    /// A chain this thread started here (`local`) ends. True when the server must still be
    /// told (it may hold hooks removed while the chain ran, which it frees once no chain
    /// uses them): the record is gone or shows such a hook in either table's chain.
    pub fn hook_finish(&self, tid: u32, index: usize) -> bool {
        let Some(cnt) = self.slot_count(tid, index) else {
            return true;
        };
        let mut cur = cnt.load(Ordering::SeqCst);
        while cur > 0 {
            match cnt.compare_exchange_weak(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => break,
                Err(v) => cur = v,
            }
        }
        fence(Ordering::SeqCst);
        let epoch = self.epoch();
        let Some((rec, hgen, n, _)) = self.hooks_rec(tid, epoch) else {
            return true;
        };
        for t in 0..2 {
            let Some((start, count)) = self.chain(&rec, n, t, index) else {
                return true;
            };
            for i in start..start + count {
                match self.hook_at(&rec, i) {
                    Some(h) if h.proc_ != 0 => {}
                    _ => return true,
                }
            }
        }
        fence(Ordering::SeqCst);
        !(self.still(&rec)
            && self.epoch() == epoch
            && self.v.a64(H_HOOK_GEN).load(Ordering::SeqCst) == hgen)
    }
}

/// A window record, read.
#[derive(Clone, Copy)]
struct Win {
    rec: Rec,
    handle: u32,
    parent: u32,
    owner: u32,
    flags: u32,
}

/// Records a window list walk read (validated at the end), and its count.
const LIST_RECS: usize = 256;
struct ListWalk {
    max: u32,
    count: u32,
    /// write the handles (the second walk: the server writes nothing when they do not fit)
    write: bool,
    thread_seen: bool,
    recs: [Option<Rec>; LIST_RECS],
    nrecs: usize,
}

/// A children record, read: (record, count); with `ov`, the calling thread's reordered list
/// (patch 0054) computed from that record.
#[derive(Clone, Copy)]
struct Kids {
    rec: Rec,
    n: usize,
    ov: *const overlay::OvKids,
}

impl Reader {
    /// The window record of `handle` (the server's generation rule applies).
    fn win(&self, handle: u32, epoch: u64) -> Option<Win> {
        let rec = self.record(key_of(KIND_WIN, handle_index(handle)?), epoch, KIND_WIN)?;
        let full = self.f32(&rec, W_HANDLE)?;
        if !handle_matches(handle, full) {
            return None;
        }
        Some(Win {
            rec,
            handle: full,
            parent: self.f32(&rec, W_PARENT)?,
            owner: self.f32(&rec, W_OWNER)?,
            flags: self.f32(&rec, W_FLAGS)?,
        })
    }

    /// The children record of window `parent` (a full handle).
    fn kids(&self, parent: u32, epoch: u64) -> Option<Kids> {
        let rec = self.record(
            key_of(KIND_CHILDREN, handle_index(parent)?),
            epoch,
            KIND_CHILDREN,
        )?;
        if self.f32(&rec, C_PARENT)? != parent {
            return None;
        }
        let n = self.f32(&rec, C_COUNT)? as usize;
        if (C_ENTRIES as u64 + n as u64 * CE_SIZE as u64) > rec.len as u64 {
            return None;
        }
        Some(Kids {
            rec,
            n,
            ov: core::ptr::null(),
        })
    }

    /// The children of `parent` as the calling thread sees them: its overlay's order when its
    /// kept writes reordered them (and the server's list has not changed since), else the record.
    fn kids_ov(&self, parent: u32, epoch: u64, ov: *const overlay::Overlay) -> Option<Kids> {
        let k = self.kids(parent, epoch)?;
        // SAFETY: the caller's per-thread overlay (UserCall contract) or null.
        if let Some(o) = unsafe { ov.as_ref() }.and_then(|o| o.find_kids(parent)) {
            if o.base_slot as usize != k.rec.slot
                || o.base_seq != k.rec.seq
                || o.n as usize > overlay::OV_KID_MAX
            {
                return None; // the server's list changed: ask it
            }
            return Some(Kids {
                rec: k.rec,
                n: o.n as usize,
                ov: o,
            });
        }
        Some(k)
    }

    /// Is window `w` linked, as the calling thread sees it?
    fn linked(c: &UserCall, w: &Win) -> bool {
        w.flags & WF_LINKED != 0
            || Self::ov_entry(c, w.handle).is_some_and(|o| o.set & overlay::OVF_LINKED != 0)
    }

    fn kid(&self, k: &Kids, i: usize) -> Option<(u32, u32)> {
        // SAFETY: points into the caller's overlay (kids_ov), valid for this request.
        if let Some(o) = unsafe { k.ov.as_ref() } {
            return (i < k.n).then(|| (o.pairs[i][0], o.pairs[i][1]));
        }
        let e = C_ENTRIES + i * CE_SIZE;
        Some((self.f32(&k.rec, e)?, self.f32(&k.rec, e + 4)?))
    }

    /// `server/window.c` `DECL_HANDLER(get_window_info)`
    fn win_info(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let Some(w) = self.win(c.handle, epoch) else {
            return false;
        };
        let r = &w.rec;
        let Some(la) = self.f32(r, W_LAST_ACTIVE) else {
            return false;
        };
        // reply->last_active: the window itself unless last_active is a live window
        let mut la_rec = None;
        c.r_handle = w.handle;
        if la != w.handle {
            // a live window has a record only while it lives; without one the server answers
            let Some(lw) = self.win(la, epoch) else {
                return false;
            };
            c.r_handle = la;
            la_rec = Some(lw.rec);
        }
        c.r_unicode = (w.flags & WF_UNICODE != 0) as i32;
        let v = match c.offset {
            GWL_STYLE => self.f32(r, W_STYLE).map(u64::from),
            GWL_EXSTYLE => self.f32(r, W_EXSTYLE).map(u64::from),
            GWLP_ID => self.f64(r, W_ID),
            GWLP_HINSTANCE => self.f64(r, W_INSTANCE),
            GWLP_WNDPROC => Some((w.flags & WF_UNICODE != 0) as u64),
            GWLP_USERDATA => self.f64(r, W_USERDATA),
            off => {
                let (Some(nextra), Some(poff), Some(plen)) = (
                    self.f32(r, W_NEXTRA),
                    self.f32(r, W_PRIV_OFF),
                    self.f32(r, W_PRIV_LEN),
                ) else {
                    return false;
                };
                let (size, nextra, poff, plen) =
                    (c.size as i32, nextra as i32, poff as i32, plen as i32);
                // the server's checks, in its int arithmetic; failures (ERROR_INVALID_INDEX)
                // are its to answer
                if c.size > 8
                    || off < 0
                    || off as i64 > nextra as i64 - size as i64
                    || ((off as i64) < poff as i64 + plen as i64
                        && off as i64 + size as i64 >= poff as i64)
                {
                    return false;
                }
                let mut b = [0u8; 8];
                let Some(src) = self.span(r, (W_EXTRA as i32 + off) as u32, c.size) else {
                    return false;
                };
                // SAFETY: b holds 8 bytes, size <= 8 checked above.
                if !unsafe { self.v.copy_out(src, b.as_mut_ptr(), c.size as usize) } {
                    return false;
                }
                Some(u64::from_le_bytes(b))
            }
        };
        let Some(mut v) = v else {
            return false;
        };
        // patch 0054: this thread's kept writes to the window
        if let Some(o) = Self::ov_entry(c, w.handle) {
            use overlay::*;
            if o.set & OVF_UNICODE != 0 {
                c.r_unicode = o.unicode as i32;
            }
            match c.offset {
                GWL_STYLE if o.set & OVF_STYLE != 0 => v = u64::from(o.style),
                GWL_EXSTYLE if o.set & OVF_EXSTYLE != 0 => v = u64::from(o.ex_style),
                GWLP_ID if o.set & OVF_ID != 0 => v = o.id,
                GWLP_HINSTANCE if o.set & OVF_INSTANCE != 0 => v = o.instance,
                GWLP_USERDATA if o.set & OVF_USERDATA != 0 => v = o.user_data,
                GWLP_WNDPROC if o.set & OVF_UNICODE != 0 => v = u64::from(o.unicode),
                off if off >= 0 => {
                    let mut b = v.to_le_bytes();
                    for (i, byte) in b.iter_mut().enumerate().take(c.size as usize) {
                        let at = off as usize + i;
                        if at < OV_EXTRA && o.extra_mask >> at & 1 != 0 {
                            *byte = o.extra[at];
                        }
                    }
                    v = u64::from_le_bytes(b);
                }
                _ => {}
            }
        }
        c.r_data = v;
        fence(Ordering::Acquire);
        self.still(r) && la_rec.is_none_or(|l| self.still(&l)) && self.epoch() == epoch
    }

    /// The calling thread's overlay entry for window `handle` (patch 0054).
    fn ov_entry(c: &UserCall, handle: u32) -> Option<overlay::OvWin> {
        // SAFETY: the caller's per-thread overlay (UserCall contract) or null.
        let o = unsafe { (c.overlay as *const overlay::Overlay).as_ref() }?;
        o.find(handle).copied()
    }

    /// `DECL_HANDLER(get_window_tree)`
    fn win_tree(&self, c: &mut UserCall) -> bool {
        let epoch = self.epoch();
        let Some(w) = self.win(c.handle, epoch) else {
            return false;
        };
        let mut t = [0u32; 8];
        let mut sib = None;
        if w.parent != 0 {
            let Some(k) = self.kids_ov(w.parent, epoch, c.overlay as *const overlay::Overlay)
            else {
                return false;
            };
            t[0] = w.parent;
            t[1] = w.owner;
            if Self::linked(c, &w) {
                let mut pos = None;
                for i in 0..k.n {
                    match self.kid(&k, i) {
                        Some((h, _)) if h == w.handle => {
                            pos = Some(i);
                            break;
                        }
                        Some(_) => {}
                        None => return false,
                    }
                }
                let Some(i) = pos else {
                    return false; // linked but not listed: not consistent, ask the server
                };
                if i + 1 < k.n {
                    t[2] = self.kid(&k, i + 1).map_or(0, |e| e.0);
                }
                if i > 0 {
                    t[3] = self.kid(&k, i - 1).map_or(0, |e| e.0);
                }
            }
            if k.n > 0 {
                t[4] = self.kid(&k, 0).map_or(0, |e| e.0);
                t[5] = self.kid(&k, k.n - 1).map_or(0, |e| e.0);
            }
            sib = Some(k.rec);
        }
        let Some(own) = self.kids_ov(w.handle, epoch, c.overlay as *const overlay::Overlay) else {
            return false;
        };
        if own.n > 0 {
            t[6] = self.kid(&own, 0).map_or(0, |e| e.0);
            t[7] = self.kid(&own, own.n - 1).map_or(0, |e| e.0);
        }
        c.r_tree = t;
        fence(Ordering::Acquire);
        self.still(&w.rec)
            && sib.is_none_or(|s| self.still(&s))
            && self.still(&own.rec)
            && self.epoch() == epoch
    }

    /// `DECL_HANDLER(get_window_list)` for a given window (no desktop handle): its siblings
    /// from it on (a linked window that is not a desktop window), or all its descendants
    /// (`children`, depth first as `get_window_list` recurses); the top-level windows of the
    /// current desktop (no window) are the server's.
    fn win_list(&self, c: &mut UserCall) -> bool {
        if c.handle == 0 {
            return false;
        }
        let epoch = self.epoch();
        let Some(w) = self.win(c.handle, epoch) else {
            return false;
        };
        // patch 0054: `size` 1: the handle is the thread's desktop window and the request had
        // none (the current desktop's top-level windows, never recursive)
        let toplevel = c.size == 1;
        if toplevel && w.parent != 0 {
            return false;
        }
        let mut l = ListWalk {
            max: (c.reply_max / 4).min(MAX_USER_HANDLES),
            count: 0,
            write: false,
            thread_seen: c.filter_tid == 0,
            recs: [None; LIST_RECS],
            nrecs: 0,
        };
        // count first, then write only a list that fits (the reply buffer is the caller's)
        if !self.list_walk(c, &w, toplevel, epoch, &mut l) {
            return false;
        }
        if l.count <= l.max {
            l.count = 0;
            l.nrecs = 0;
            l.write = true;
            l.thread_seen = c.filter_tid == 0;
            if !self.list_walk(c, &w, toplevel, epoch, &mut l) {
                return false;
            }
        }
        // a thread id the lists never show may not exist (the server's error): ask it
        if !l.thread_seen {
            return false;
        }
        c.r_total = l.count as i32;
        if l.count > l.max {
            c.error = STATUS_BUFFER_TOO_SMALL;
        } else {
            c.reply_size = l.count * 4;
        }
        fence(Ordering::Acquire);
        self.still(&w.rec)
            && l.recs[..l.nrecs]
                .iter()
                .all(|r| r.is_some_and(|r| self.still(&r)))
            && self.epoch() == epoch
    }

    fn list_walk(
        &self,
        c: &UserCall,
        w: &Win,
        toplevel: bool,
        epoch: u64,
        l: &mut ListWalk,
    ) -> bool {
        let l = &mut *l;
        if toplevel {
            let Some(k) = self.kids_ov(w.handle, epoch, c.overlay as *const overlay::Overlay)
            else {
                return false;
            };
            l.recs[0] = Some(k.rec);
            l.nrecs = 1;
            for i in 0..k.n {
                let Some((h, tid)) = self.kid(&k, i) else {
                    return false;
                };
                l.thread_seen |= tid == c.filter_tid;
                if !self.list_add(c, l, h, tid) {
                    return false;
                }
            }
        } else if c.flags != 0 {
            if self.list_children(w.handle, c, l, epoch, 0).is_none() {
                return false;
            }
        } else {
            if w.parent == 0 || !Self::linked(c, w) {
                return false;
            }
            let Some(k) = self.kids_ov(w.parent, epoch, c.overlay as *const overlay::Overlay)
            else {
                return false;
            };
            l.recs[0] = Some(k.rec);
            l.nrecs = 1;
            let mut start = None;
            for i in 0..k.n {
                let Some((h, tid)) = self.kid(&k, i) else {
                    return false;
                };
                if h == w.handle && start.is_none() {
                    start = Some(i);
                }
                l.thread_seen |= tid == c.filter_tid;
            }
            let Some(start) = start else {
                return false;
            };
            for i in start..k.n {
                let Some((h, tid)) = self.kid(&k, i) else {
                    return false;
                };
                if !self.list_add(c, l, h, tid) {
                    return false;
                }
            }
        }
        true
    }

    /// `append_window_to_list`
    fn list_add(&self, c: &UserCall, l: &mut ListWalk, h: u32, tid: u32) -> bool {
        if c.filter_tid != 0 && tid != c.filter_tid {
            return true;
        }
        if l.write && l.count < l.max && !Self::out_bytes(c, l.count * 4, &h.to_le_bytes()) {
            return false;
        }
        l.count += 1;
        true
    }

    /// The children of `parent` and, after each, its own descendants.
    fn list_children(
        &self,
        parent: u32,
        c: &UserCall,
        l: &mut ListWalk,
        epoch: u64,
        depth: u32,
    ) -> Option<()> {
        if depth > 64 || l.nrecs >= LIST_RECS {
            return None;
        }
        let k = self.kids_ov(parent, epoch, c.overlay as *const overlay::Overlay)?;
        l.recs[l.nrecs] = Some(k.rec);
        l.nrecs += 1;
        for i in 0..k.n {
            let (h, tid) = self.kid(&k, i)?;
            l.thread_seen |= tid == c.filter_tid;
            if !self.list_add(c, l, h, tid) {
                return None;
            }
            self.list_children(h, c, l, epoch, depth + 1)?;
        }
        Some(())
    }

    /// `DECL_HANDLER(get_window_region)` without the surface region.
    fn win_region(&self, c: &mut UserCall) -> bool {
        if c.flags != 0 {
            return false;
        }
        let epoch = self.epoch();
        let Some(w) = self.win(c.handle, epoch) else {
            return false;
        };
        let r = &w.rec;
        for i in 0..4 {
            let Some(v) = self.f32(r, W_VISIBLE + 4 * i) else {
                return false;
            };
            c.r_rect[i] = v as i32;
        }
        if let Some(o) = Self::ov_entry(c, w.handle)
            && o.set & overlay::OVF_RECTS != 0
        {
            c.r_rect = o.visible; // patch 0054: a kept set_window_pos
        }
        if w.flags & WF_REGION != 0 {
            let (Some(ex), Some(nextra), Some(nrects)) = (
                self.f32(r, W_EXSTYLE),
                self.f32(r, W_NEXTRA),
                self.f32(r, W_NRECTS),
            ) else {
                return false;
            };
            if ex & WS_EX_LAYOUTRTL != 0 {
                return false; // mirrored by the server
            }
            let at = (W_EXTRA + nextra as usize + 3) & !3;
            let empty = [0u8; 16];
            let (src, total) = if nrects == 0 {
                (None, 16u32) // get_region_data: one empty rectangle
            } else {
                let Some(total) = nrects.checked_mul(16) else {
                    return false;
                };
                let Some(src) = self.span(r, at as u32, total) else {
                    return false;
                };
                (Some(src), total)
            };
            c.r_size = total;
            if c.reply_max >= total {
                let ok = match src {
                    Some(s) => self.out(c, 0, s, total),
                    None => Self::out_bytes(c, 0, &empty),
                };
                if !ok {
                    return false;
                }
                c.reply_size = total;
            } else {
                c.error = STATUS_BUFFER_OVERFLOW;
            }
        }
        fence(Ordering::Acquire);
        self.still(r) && self.epoch() == epoch
    }
}

// The C header (engine/server/vmmate_server.h) has the same layout (C_ASSERT in patch 0049).
const _: () = assert!(
    core::mem::size_of::<UserCall>() == 296
        && core::mem::offset_of!(UserCall, r_rect2) == 184
        && core::mem::offset_of!(UserCall, overlay) == 208
        && core::mem::offset_of!(UserCall, in_value) == 280
        && core::mem::offset_of!(UserCall, offset) == 112
        && core::mem::offset_of!(UserCall, r_tree) == 128
        && core::mem::offset_of!(UserCall, error) == 56
        && core::mem::offset_of!(UserCall, r_data) == 88
);
