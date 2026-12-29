// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The user mirror's writer: runs in the process that owns the window manager state (the
//! wineserver, patch 0049), on its one request thread, so there is exactly one writer.
//!
//! The rules the server-side hooks follow (docs/designs/vmmate-server.md, "User mirror"):
//! - a record is published only from the live state, by the server, while it handles a
//!   request (a read the mirror could not serve);
//! - every change to what a record holds drops it *before the reply to the changing request
//!   is sent*: a window's properties (set, remove, the window destroyed: its handle freed),
//!   the global atom table (an atom added or deleted), a thread's queue hook table (a hook
//!   added, removed, marked dead or freed, the table created, the thread gone); a change to a
//!   global hook table or to a thread's desktop bumps the hook generation, which makes every
//!   hook record stale at once;
//! - a reader that sees a record therefore sees the state as it was between two requests.

use crate::layout::View;
use crate::user::*;
use core::sync::atomic::{AtomicU32, Ordering};

/// One window property as the server holds it (`server/window.c` `struct property`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PropIn {
    pub data: u64,
    pub atom: u32,
    pub type_: u32,
}

/// One atom of the global atom table.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct AtomIn {
    pub name: *const u8,
    pub atom: u32,
    /// bytes
    pub len: u32,
}

/// One hook (`server/hook.c` `struct hook`) of a table a thread's hook record covers.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HookIn {
    pub proc_: u64,
    pub module: *const u8,
    pub handle: u32,
    /// the hook's process id (0: any process)
    pub pid: u32,
    /// the hook's thread id (0: any thread)
    pub tid: u32,
    pub flags: u32,
    pub event_min: i32,
    pub event_max: i32,
    pub unicode: u32,
    /// bytes
    pub module_len: u32,
    /// 0: the thread's queue table, 1: its desktop's global table
    pub table: u16,
    /// id - WH_MINHOOK
    pub index: u16,
    pub pad: u32,
}

/// A window as the server holds it (`server/window.c` `struct window`): what
/// `get_window_info`, `get_window_tree` (with the children records) and `get_window_region`
/// (without the surface) read.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WinIn {
    pub id: u64,
    pub instance: u64,
    pub user_data: u64,
    pub extra: *const u8,
    /// the window region's rectangles (4 x i32 each), `nrects` of them
    pub rects: *const i32,
    pub handle: u32,
    /// parent's full handle, 0 without a parent (desktop windows)
    pub parent: u32,
    pub owner: u32,
    /// WF_*
    pub flags: u32,
    pub tid: u32,
    pub style: u32,
    pub ex_style: u32,
    pub last_active: u32,
    pub priv_off: i32,
    pub priv_len: i32,
    pub nextra: u32,
    pub nrects: u32,
    pub visible: [i32; 4],
    /// phase 4 (patch 0053)
    pub window: [i32; 4],
    pub client: [i32; 4],
    pub surface: [i32; 4],
    /// paint flags & (PAINT_CLIENT_FLAGS | PAINT_PIXEL_FORMAT_CHILD)
    pub paint: u32,
    /// the process id of the window's thread, 0 without one
    pub pid: u32,
}

pub struct Writer {
    v: View,
    rw: View,
    /// the thread whose request the server is running (0: none), patch 0061
    cur_tid: u32,
}

#[inline]
fn align8(x: usize) -> usize {
    (x + 7) & !7
}

impl Writer {
    /// Initialise zeroed mappings: `base` of `TOTAL_SIZE` bytes and `rw` of `RW_SIZE`.
    ///
    /// # Safety
    /// Both must point to that many writable bytes that stay mapped while the writer exists.
    pub unsafe fn init(
        base: *mut u8,
        size: usize,
        rw: *mut u8,
        rw_size: usize,
        server_start: i64,
        casemap: &[u16],
        writer_pid: u32,
    ) -> Option<Writer> {
        if size < TOTAL_SIZE
            || rw_size < RW_SIZE
            || casemap.is_empty()
            || casemap.len() > CASEMAP_MAX
        {
            return None;
        }
        let v = View { base, size };
        for (i, c) in casemap.iter().enumerate() {
            // SAFETY: CASEMAP_OFF + 2 * CASEMAP_MAX is inside the mapping.
            unsafe {
                core::ptr::write(
                    base.add(CASEMAP_OFF + i * 2) as *mut [u8; 2],
                    c.to_le_bytes(),
                )
            };
        }
        v.st32(H_VERSION, VERSION);
        v.st64(H_TOTAL, size as u64);
        v.st64(H_SERVER_START, server_start as u64);
        v.st32(H_CASEMAP_LEN, casemap.len() as u32);
        v.st32(H_WRITER_PID, writer_pid);
        v.a64(H_HOOK_GEN).store(1, Ordering::Release);
        v.a64(H_EPOCH).store(2, Ordering::Release);
        // The magic last: a reader that sees it sees the rest.
        v.a64(H_MAGIC).store(MAGIC, Ordering::Release);
        Some(Writer {
            v,
            rw: View {
                base: rw,
                size: rw_size,
            },
            cur_tid: 0,
        })
    }

    pub fn view(&self) -> View {
        self.v
    }

    fn epoch(&self) -> u64 {
        self.v.ld64(H_EPOCH)
    }

    /// Start a new epoch: every record becomes invisible, the heap and index are empty.
    pub fn reset(&mut self) {
        let e = self.epoch().wrapping_add(2);
        self.v.a64(H_EPOCH).store(e, Ordering::SeqCst);
        self.v.st32(W_BUMP, 0);
        self.v.st32(W_LIVE, 0);
        self.v.st32(W_TOMB, 0);
        self.v.st32(W_RESETS, self.v.ld32(W_RESETS).wrapping_add(1));
    }

    /// `key`'s live slot in this epoch, or the slot to insert it into: (index, live).
    fn find_slot(&self, key: u64) -> Option<(usize, bool)> {
        let ep = self.epoch() as u32;
        let mut i = index_hash(key);
        let mut reuse = None;
        for _ in 0..INDEX_SLOTS {
            let s = slot(i);
            if self.v.ld32(s + I_EPOCH) != ep {
                return Some((reuse.unwrap_or(i), false));
            }
            if self.v.ld32(s + I_LEN) == 0 {
                reuse.get_or_insert(i);
            } else if self.v.ld64(s + I_KEY) == key {
                return Some((i, true));
            }
            i = (i + 1) & (INDEX_SLOTS - 1);
        }
        reuse.map(|r| (r, false))
    }

    /// Is a record for `key` present?
    pub fn has(&self, key: u64) -> bool {
        matches!(self.find_slot(key), Some((_, true)))
    }

    /// Is a record for `key` present with `value` at offset `at` (its full handle: records
    /// keyed by a handle's table index may still be an earlier window's of that index)?
    pub fn has_with(&self, key: u64, at: usize, value: u32) -> bool {
        match self.find_slot(key) {
            Some((i, true)) => {
                let s = slot(i);
                let off = self.v.ld32(s + I_OFF) as usize;
                let len = self.v.ld32(s + I_LEN) as usize;
                at + 4 <= len && self.v.ld32(off + at) == value
            }
            _ => false,
        }
    }

    /// Drop `key`'s record. Visible to readers before this returns (seq_cst: a reader that
    /// validates after this sees the record gone).
    pub fn invalidate(&mut self, key: u64) {
        if let Some((i, true)) = self.find_slot(key) {
            let s = slot(i);
            let seq = self.v.a32(s + I_SEQ);
            let q = seq.load(Ordering::Relaxed);
            seq.store(q.wrapping_add(1) | 1, Ordering::SeqCst);
            self.v.a32(s + I_LEN).store(0, Ordering::SeqCst);
            seq.store(q.wrapping_add(2) & !1, Ordering::SeqCst);
            self.v.st32(W_LIVE, self.v.ld32(W_LIVE).saturating_sub(1));
            self.v.st32(W_TOMB, self.v.ld32(W_TOMB) + 1);
            self.v.st64(W_DROPPED, self.v.ld64(W_DROPPED) + 1);
            // patch 0061: and the drops while a thread's requests ran, in its slot
            if let Some(at) = rw_slot(self.cur_tid) {
                let d = self.rw.a64(at + RW_DROPS);
                d.store(d.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
            }
        }
    }

    /// Records dropped so far (and epochs started), and how many while thread `tid`'s requests
    /// ran (patch 0061; the reader's `drops`).
    pub fn drops(&self, tid: u32) -> (u64, u64) {
        let all = self
            .v
            .ld64(W_DROPPED)
            .wrapping_add(self.v.ld32(W_RESETS) as u64);
        let own = rw_slot(tid).map_or(0, |at| self.rw.a64(at + RW_DROPS).load(Ordering::Acquire));
        (all, own)
    }

    /// The server runs thread `tid`'s request now (0: none): drops count for it (patch 0061).
    pub fn set_thread(&mut self, tid: u32) {
        self.cur_tid = tid;
    }

    /// Room for a record of `len` bytes: its mapping offset (a new epoch when full).
    fn alloc(&mut self, len: usize) -> Option<usize> {
        if len > RECORD_MAX {
            return None;
        }
        let used = (self.v.ld32(W_LIVE) + self.v.ld32(W_TOMB)) as usize;
        if self.v.ld32(W_BUMP) as usize + len > HEAP_SIZE || used + 1 > INDEX_SLOTS * 3 / 4 {
            self.reset();
        }
        let off = HEAP_OFF + self.v.ld32(W_BUMP) as usize;
        self.v.st32(W_BUMP, self.v.ld32(W_BUMP) + len as u32);
        Some(off)
    }

    fn put(&self, at: usize, bytes: &[u8]) {
        debug_assert!(self.v.ok(at, bytes.len()));
        // SAFETY: `at` is inside a record allocated by `alloc` (callers stay within its length).
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), self.v.base.add(at), bytes.len()) }
    }
    fn put16(&self, at: usize, v: u16) {
        self.put(at, &v.to_le_bytes());
    }
    fn put32(&self, at: usize, v: u32) {
        self.put(at, &v.to_le_bytes());
    }
    fn put64(&self, at: usize, v: u64) {
        self.put(at, &v.to_le_bytes());
    }

    /// Make the record at `off` (len bytes, header written) `key`'s.
    fn commit(&mut self, key: u64, off: usize, len: usize) -> bool {
        let Some((i, live)) = self.find_slot(key) else {
            self.reset();
            return false;
        };
        let s = slot(i);
        let seq = self.v.a32(s + I_SEQ);
        let was_tomb = !live && self.v.ld32(s + I_EPOCH) == self.epoch() as u32;
        let q = seq.load(Ordering::Relaxed);
        seq.store(q.wrapping_add(1) | 1, Ordering::SeqCst);
        self.v.st32(s + I_EPOCH, self.epoch() as u32);
        self.v.st64(s + I_KEY, key);
        self.v.st32(s + I_OFF, off as u32);
        self.v.st32(s + I_LEN, len as u32);
        seq.store(q.wrapping_add(2) & !1, Ordering::SeqCst);
        if !live {
            self.v.st32(W_LIVE, self.v.ld32(W_LIVE) + 1);
            if was_tomb {
                self.v.st32(W_TOMB, self.v.ld32(W_TOMB).saturating_sub(1));
            }
        }
        self.v.st64(W_PUBLISHED, self.v.ld64(W_PUBLISHED) + 1);
        true
    }

    fn header(&self, off: usize, key: u64, len: usize, kind: u32) {
        self.put64(off + R_KEY, key);
        self.put32(off + R_LEN, len as u32);
        self.put32(off + R_KIND, kind);
    }

    /// Publish window `handle`'s properties (in the server's array order, free entries
    /// left out).
    pub fn publish_props(&mut self, handle: u32, props: &[PropIn]) -> bool {
        let Some(idx) = handle_index(handle) else {
            return false;
        };
        let len = align8(P_ENTRIES + PE_SIZE * props.len());
        let key = key_of(KIND_PROPS, idx);
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_PROPS);
        self.put32(off + P_HANDLE, handle);
        self.put32(off + P_COUNT, props.len() as u32);
        for (i, p) in props.iter().enumerate() {
            let e = off + P_ENTRIES + i * PE_SIZE;
            self.put32(e + PE_ATOM, p.atom);
            self.put32(e + PE_TYPE, p.type_);
            self.put64(e + PE_DATA, p.data);
        }
        self.commit(key, off, len)
    }

    /// Publish the global atom table.
    ///
    /// # Safety
    /// `atoms` holds valid entries whose `name` pointers are valid for `len` bytes.
    pub unsafe fn publish_atoms(&mut self, atoms: &[AtomIn]) -> bool {
        let key = key_of(KIND_ATOMS, 0);
        let nb = atom_buckets(atoms.len());
        let cmlen = self.v.ld32(H_CASEMAP_LEN) as usize;
        if atoms.len() >= u16::MAX as usize {
            self.invalidate(key);
            return false;
        }
        let buckets = A_ENTRIES + AE_SIZE * atoms.len();
        let mut len = buckets + 2 * nb;
        for a in atoms {
            len += a.len as usize;
        }
        let len = align8(len);
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_ATOMS);
        self.put32(off + A_COUNT, atoms.len() as u32);
        self.put32(off + A_BUCKETS, nb as u32);
        for b in 0..nb {
            self.put16(off + buckets + 2 * b, 0);
        }
        let mut names = buckets + 2 * nb;
        for (i, a) in atoms.iter().enumerate() {
            let e = off + A_ENTRIES + i * AE_SIZE;
            self.put32(e + AE_ATOM, a.atom);
            self.put32(e + AE_LEN, a.len);
            self.put32(e + AE_NAME_OFF, names as u32);
            self.put32(e + AE_NAME_OFF + 4, 0);
            let name: &[u8] = if a.len == 0 {
                &[]
            } else {
                // SAFETY: per this function's contract.
                unsafe { core::slice::from_raw_parts(a.name, a.len as usize) }
            };
            self.put(off + names, name);
            names += name.len();
            let mut h = 0u32;
            for ch in name.as_chunks::<2>().0 {
                let c = u16::from_le_bytes(*ch);
                let Some(l) = to_lower(&self.v, cmlen, c) else {
                    self.invalidate(key);
                    return false;
                };
                h = name_hash_step(h, l);
            }
            let mut b = h as usize & (nb - 1);
            loop {
                let at = off + buckets + 2 * b;
                if self.v.rd16(at) == Some(0) {
                    self.put16(at, i as u16 + 1);
                    break;
                }
                b = (b + 1) & (nb - 1);
            }
        }
        self.commit(key, off, len)
    }

    /// Publish thread `tid`'s hook chains: `hooks` in chain order, queue table first, each
    /// table's chains by index; `flags` HF_*.
    ///
    /// # Safety
    /// `hooks` holds valid entries whose `module` pointers are valid for `module_len` bytes.
    pub unsafe fn publish_hooks(&mut self, tid: u32, hooks: &[HookIn], flags: u32) -> bool {
        let key = key_of(KIND_HOOKS, tid);
        let mut len = K_HOOKS + HE_SIZE * hooks.len();
        for h in hooks {
            len += h.module_len as usize;
        }
        let len = align8(len);
        // chains: the entries of one (table, index) must be contiguous, in order
        let mut start = [[0u16; NB_HOOKS]; 2];
        let mut count = [[0u16; NB_HOOKS]; 2];
        for (i, h) in hooks.iter().enumerate() {
            let (t, x) = (h.table as usize, h.index as usize);
            if t > 1 || x >= NB_HOOKS || i > u16::MAX as usize {
                self.invalidate(key);
                return false;
            }
            if count[t][x] == 0 {
                start[t][x] = i as u16;
            } else if start[t][x] as usize + count[t][x] as usize != i {
                self.invalidate(key);
                return false;
            }
            count[t][x] += 1;
        }
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_HOOKS);
        self.put32(off + K_TID, tid);
        self.put32(off + K_GEN, self.v.ld64(H_HOOK_GEN) as u32);
        self.put32(off + K_COUNT, hooks.len() as u32);
        self.put32(off + K_FLAGS, flags);
        for t in 0..2 {
            for x in 0..NB_HOOKS {
                let c = off + K_CHAINS + (t * NB_HOOKS + x) * 4;
                self.put16(c, start[t][x]);
                self.put16(c + 2, count[t][x]);
            }
        }
        let mut names = K_HOOKS + HE_SIZE * hooks.len();
        for (i, h) in hooks.iter().enumerate() {
            let e = off + K_HOOKS + i * HE_SIZE;
            self.put32(e + HE_HANDLE, h.handle);
            self.put32(e + HE_PID, h.pid);
            self.put64(e + HE_PROC, h.proc_);
            self.put32(e + HE_TID, h.tid);
            self.put32(e + HE_FLAGS, h.flags);
            self.put32(e + HE_EVMIN, h.event_min as u32);
            self.put32(e + HE_EVMAX, h.event_max as u32);
            self.put32(e + HE_UNICODE, h.unicode);
            self.put32(e + HE_MODLEN, h.module_len);
            self.put32(e + HE_MOD_OFF, names as u32);
            self.put16(e + HE_TABLE, h.table);
            self.put16(e + HE_INDEX, h.index);
            if h.module_len > 0 {
                // SAFETY: per this function's contract.
                self.put(off + names, unsafe {
                    core::slice::from_raw_parts(h.module, h.module_len as usize)
                });
                names += h.module_len as usize;
            }
        }
        self.commit(key, off, len)
    }

    /// Publish a window's record.
    ///
    /// # Safety
    /// `w.extra` is valid for `nextra` bytes and `w.rects` for `4 * nrects` i32s.
    pub unsafe fn publish_win(&mut self, w: &WinIn) -> bool {
        let Some(idx) = handle_index(w.handle) else {
            return false;
        };
        let key = key_of(KIND_WIN, idx);
        let rects_at = (W_EXTRA + w.nextra as usize + 3) & !3;
        let Some(len) = (w.nrects as usize)
            .checked_mul(16)
            .and_then(|r| r.checked_add(rects_at))
        else {
            self.invalidate(key);
            return false;
        };
        let len = align8(len);
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_WIN);
        self.put32(off + W_HANDLE, w.handle);
        self.put32(off + W_PARENT, w.parent);
        self.put32(off + W_OWNER, w.owner);
        self.put32(off + W_FLAGS, w.flags);
        self.put32(off + W_TID, w.tid);
        self.put32(off + W_STYLE, w.style);
        self.put32(off + W_EXSTYLE, w.ex_style);
        self.put32(off + W_LAST_ACTIVE, w.last_active);
        self.put64(off + W_ID, w.id);
        self.put64(off + W_INSTANCE, w.instance);
        self.put64(off + W_USERDATA, w.user_data);
        self.put32(off + W_PRIV_OFF, w.priv_off as u32);
        self.put32(off + W_PRIV_LEN, w.priv_len as u32);
        self.put32(off + W_NEXTRA, w.nextra);
        self.put32(off + W_NRECTS, w.nrects);
        for (i, v) in w.visible.iter().enumerate() {
            self.put32(off + W_VISIBLE + 4 * i, *v as u32);
        }
        for i in 0..4 {
            self.put32(off + W_WINDOW + 4 * i, w.window[i] as u32);
            self.put32(off + W_CLIENT + 4 * i, w.client[i] as u32);
            self.put32(off + W_SURFACE + 4 * i, w.surface[i] as u32);
        }
        self.put32(off + W_PAINT, w.paint);
        self.put32(off + W_PID, w.pid);
        if w.nextra > 0 {
            // SAFETY: per this function's contract.
            self.put(off + W_EXTRA, unsafe {
                core::slice::from_raw_parts(w.extra, w.nextra as usize)
            });
        }
        for i in 0..4 * w.nrects as usize {
            // SAFETY: per this function's contract.
            self.put32(off + rects_at + 4 * i, unsafe { *w.rects.add(i) } as u32);
        }
        self.commit(key, off, len)
    }

    /// Publish `parent`'s linked children in Z-order: `children` holds (full handle, thread
    /// id) pairs.
    pub fn publish_children(&mut self, parent: u32, children: &[[u32; 2]]) -> bool {
        let Some(idx) = handle_index(parent) else {
            return false;
        };
        let key = key_of(KIND_CHILDREN, idx);
        let len = align8(C_ENTRIES + CE_SIZE * children.len());
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_CHILDREN);
        self.put32(off + C_PARENT, parent);
        self.put32(off + C_COUNT, children.len() as u32);
        for (i, c) in children.iter().enumerate() {
            self.put32(off + C_ENTRIES + i * CE_SIZE, c[0]);
            self.put32(off + C_ENTRIES + i * CE_SIZE + 4, c[1]);
        }
        self.commit(key, off, len)
    }

    /// Publish thread `tid`'s caret (its thread input is not shared): window, rectangle, hide
    /// count, state.
    pub fn publish_caret(
        &mut self,
        tid: u32,
        caret: u32,
        rect: [i32; 4],
        hide: i32,
        state: i32,
    ) -> bool {
        let key = key_of(KIND_CARET, tid);
        let len = align8(CR_SIZE);
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_CARET);
        self.put32(off + CR_TID, tid);
        self.put32(off + CR_CARET, caret);
        for (i, v) in rect.iter().enumerate() {
            self.put32(off + CR_RECT + 4 * i, *v as u32);
        }
        self.put32(off + CR_HIDE, hide as u32);
        self.put32(off + CR_STATE, state as u32);
        self.commit(key, off, len)
    }

    /// Publish window `handle`'s update state (patch 0061): `paint` its update paint flags,
    /// `dpi` / `mdpi` its window and monitor DPI, `flags` UF_*, `rects` its update region
    /// (window coordinates).
    pub fn publish_update(
        &mut self,
        handle: u32,
        paint: u32,
        dpi: u32,
        mdpi: u32,
        flags: u32,
        rects: &[[i32; 4]],
    ) -> bool {
        let Some(idx) = handle_index(handle) else {
            return false;
        };
        let key = key_of(KIND_UPDATE, idx);
        let len = align8(U_RECTS + 16 * rects.len());
        let Some(off) = self.alloc(len) else {
            self.invalidate(key);
            return false;
        };
        self.header(off, key, len, KIND_UPDATE);
        self.put32(off + U_HANDLE, handle);
        self.put32(off + U_PAINT, paint);
        self.put32(off + U_DPI, dpi);
        self.put32(off + U_MDPI, mdpi);
        self.put32(off + U_FLAGS, flags);
        self.put32(off + U_NRECTS, rects.len() as u32);
        for (i, r) in rects.iter().enumerate() {
            for (j, v) in r.iter().enumerate() {
                self.put32(off + U_RECTS + 16 * i + 4 * j, *v as u32);
            }
        }
        self.commit(key, off, len)
    }

    /// Every record of the object at `handle`'s table index goes (it changed or is gone). Not
    /// the update record (patch 0061): a property change does not touch it, and readers check
    /// its full handle, so a gone window's is never read for the index's next window (which
    /// publishes its own when created).
    pub fn handle_changed(&mut self, handle: u32) {
        if let Some(i) = handle_index(handle) {
            for kind in [KIND_PROPS, KIND_WIN, KIND_CHILDREN] {
                self.invalidate(key_of(kind, i));
            }
        }
    }

    /// Every hook record is stale (a global hook table or a thread's desktop changed).
    /// Is thread `tid`'s hook record present and of the current hook generation? K9d: a record
    /// published before [`Self::hooks_all_changed`] is still in the table but no reader uses it
    /// (`hooks_rec` checks `K_GEN`); counting it as present kept the server from ever
    /// republishing it, so after any global hook change every thread's chains went to the
    /// server for good (Firefox: 4,428 `WH_GETMESSAGE` chains per 20 s).
    pub fn has_current_hooks(&self, tid: u32) -> bool {
        self.has_with(
            key_of(KIND_HOOKS, tid),
            K_GEN,
            self.v.ld64(H_HOOK_GEN) as u32,
        )
    }

    pub fn hooks_all_changed(&mut self) {
        let g = self.v.ld64(H_HOOK_GEN).wrapping_add(1);
        self.v.a64(H_HOOK_GEN).store(g, Ordering::SeqCst);
    }

    /// The client-counted chains of hook index `index` thread `tid` is calling.
    pub fn local_chains(&self, tid: u32, index: usize) -> u32 {
        match rw_slot(tid) {
            Some(s) if index < NB_HOOKS => {
                // pairs with the client's increment before it validates its record
                core::sync::atomic::fence(Ordering::SeqCst);
                self.rw.a32(s + index * 4).load(Ordering::SeqCst)
            }
            _ => 0,
        }
    }

    /// Thread `tid` was created or is gone: its slot starts at zero.
    pub fn thread_reset(&mut self, tid: u32) {
        if let Some(s) = rw_slot(tid) {
            for i in 0..NB_HOOKS {
                self.rw.a32(s + i * 4).store(0, Ordering::SeqCst);
            }
        }
        self.invalidate(key_of(KIND_HOOKS, tid));
    }

    /// Thread `tid`'s running word (idle tick, docs/designs/server-idle-tick.md): set when the server creates the
    /// thread, cleared when it is gone.
    pub fn set_running(&self, tid: u32, on: bool) {
        if let Some(s) = rw_slot(tid) {
            self.rw
                .a32(s + crate::user::RW_RUNNING)
                .store(on as u32, Ordering::SeqCst);
        }
    }

    /// Whether thread `tid` runs. A thread without a slot counts as running (never parks).
    pub fn running(&self, tid: u32) -> bool {
        match rw_slot(tid) {
            Some(s) => {
                self.rw
                    .a32(s + crate::user::RW_RUNNING)
                    .load(Ordering::SeqCst)
                    != 0
            }
            None => true,
        }
    }

    /// The KUSER clock's writer token (C1, docs/designs/c1-idle-unpark.md).
    pub fn kuser_token(&self) -> &AtomicU32 {
        self.rw.a32(crate::user::RW_KUSER_TOKEN)
    }

    /// The token's take generation (C1).
    pub fn kuser_gen(&self) -> &AtomicU32 {
        self.rw.a32(crate::user::RW_KUSER_GEN)
    }

    /// Publish whether the clock tick is parked: parking is stored with sequential consistency
    /// (the server re-scans the running words afterwards), unparking with release (after the
    /// time was written).
    pub fn set_parked(&self, parked: bool) {
        let a = self.v.a32(crate::user::H_TICK_PARKED);
        if parked {
            a.store(1, Ordering::SeqCst);
        } else {
            a.store(0, Ordering::Release);
        }
    }

    pub fn stats(&self) -> (u32, u32, u32, u64, u64) {
        (
            self.v.ld32(W_LIVE),
            self.v.ld32(W_TOMB),
            self.v.ld32(W_RESETS),
            self.v.ld64(W_PUBLISHED),
            self.v.ld64(W_DROPPED),
        )
    }
}

// The C header (engine/server/vmmate_server.h) has the same layouts.
const _: () = assert!(core::mem::size_of::<PropIn>() == 16);
const _: () = assert!(
    core::mem::size_of::<WinIn>() == 160
        && core::mem::offset_of!(WinIn, handle) == 40
        && core::mem::offset_of!(WinIn, window) == 104
);
const _: () = assert!(core::mem::size_of::<AtomIn>() == 16);
const _: () =
    assert!(core::mem::size_of::<HookIn>() == 56 && core::mem::offset_of!(HookIn, table) == 48);
