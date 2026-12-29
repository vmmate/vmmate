// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The registry mirror's writer: runs in the process that owns the registry (the wineserver,
//! patch 0040), on its one request thread, so there is exactly one writer.
//!
//! What it keeps consistent (the rules the server-side hooks follow, docs/designs/
//! vmmate-server.md "Consistency"):
//! - a key's record is published only from the live key, by the server, while it handles a
//!   request (an open, or a read it served itself);
//! - every change to a key (values, subkeys, class, name, time, deletion) invalidates the
//!   key's record and its parent's *before the reply to the changing request is sent*, so a
//!   reader that sees a record sees the key as it is at some moment between requests;
//! - a bulk change (loading a hive) or a rename (every descendant's full path) starts a new
//!   epoch, which invalidates every record;
//! - a handle's shadow entry is written when the server stores a key object in a handle
//!   entry and cleared when it removes it; a process's region goes when its table does.

use crate::layout::*;
use core::sync::atomic::Ordering;

/// One subkey of a key being published: what its parent's `KeyFullInformation` needs.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ChildIn {
    pub serial: u64,
    pub namelen: u32,
    pub classlen: u32,
}

/// One value of a key being published.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ValueIn {
    pub name: *const u8,
    pub data: *const u8,
    pub namelen: u32,
    pub type_: u32,
    pub len: u32,
    pub pad: u32,
}

/// A key as the server holds it (see `server/registry.c` `struct key`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct KeyIn {
    pub serial: u64,
    pub modif: i64,
    pub name: *const u8,
    pub class: *const u8,
    pub subs: *const ChildIn,
    pub vals: *const ValueIn,
    pub namelen: u32,
    pub classlen: u32,
    pub nsub: u32,
    pub nval: u32,
    /// 1: include subkey serials and values (else only the key's own information)
    pub content: u32,
    /// the key's full name (`\REGISTRY\...`, what `KeyNameInformation` returns), bytes
    pub pathlen: u32,
    pub path: *const u8,
}

/// What the native server adds to a record (local opens, layout `RF_NAMES`): the key's id and
/// RK flags, and per subkey (in `KeyIn::subs` order) its id, flags and name.
#[derive(Clone, Copy, Debug)]
pub struct KeyExt {
    pub keyid: u32,
    pub kflags: u32,
    /// `nsub` entries
    pub subs: *const ChildExt,
}

#[derive(Clone, Copy, Debug)]
pub struct ChildExt {
    pub keyid: u32,
    pub kflags: u32,
    pub name: *const u8,
    pub namelen: u32,
}

const LOST_FLOORS: usize = 128;

pub struct Writer {
    v: View,
    /// The change counter, kept here and only stored into the (guest-writable) header:
    /// (enabled, gen, watch gen, watch mask).
    chg: (bool, u64, u64, u64),
    /// Floors `set_local_floor` could not record (no directory slot), (pid, floor), pid 0
    /// free: applied when the process gets a slot later (`region_of`), dropped with the
    /// process. Past `LOST_FLOORS` of them every new slot gets no local opens (`lost_overflow`).
    lost_floors: [(u32, u32); LOST_FLOORS],
    lost_overflow: bool,
}

#[inline]
fn align8(x: usize) -> usize {
    (x + 7) & !7
}

impl Writer {
    /// Initialise a zeroed mapping of `TOTAL_SIZE` bytes.
    ///
    /// # Safety
    /// `base` must point to `size` writable bytes that stay mapped while the writer exists.
    pub unsafe fn init(
        base: *mut u8,
        size: usize,
        server_start: i64,
        casemap: &[u16],
        writer_pid: u32,
    ) -> Option<Writer> {
        if size < TOTAL_SIZE || casemap.is_empty() || casemap.len() > CASEMAP_MAX {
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
        v.a64(H_EPOCH).store(2, Ordering::Release);
        // The magic last: a reader that sees it sees the rest.
        v.a64(H_MAGIC).store(MAGIC, Ordering::Release);
        Some(Writer {
            v,
            chg: (false, 0, 0, 0),
            lost_floors: [(0, 0); LOST_FLOORS],
            lost_overflow: false,
        })
    }

    pub fn view(&self) -> View {
        self.v
    }

    /// Advertise the `\REGISTRY` root key and allow local opens (native server only).
    pub fn set_root(&mut self, serial: u64, keyid: u32, local_opens: bool) {
        self.v.st32(H_ROOT_ID, keyid);
        self.v.st64(H_ROOT_SERIAL, serial);
        self.v
            .a32(H_LOCAL_OPENS)
            .store(local_opens as u32, Ordering::Release);
    }

    /// The first local handle index process `pid` may allocate (it inherited local-range
    /// handles below it). Creates the process's directory slot when needed.
    ///
    /// Without a directory slot (every region or slot taken) the floor cannot be told: the
    /// header's `H_FLOOR_LOST` is set instead, and every process without a directory slot then
    /// makes no local opens (reader `local_floor`), rather than allocate from 0 over a handle it
    /// inherited.
    pub fn set_local_floor(&mut self, pid: u32, floor: u32) -> bool {
        let slot = if self.region_of(pid, true).is_some() {
            self.dir_find(pid)
        } else {
            None
        };
        let Some(i) = slot else {
            self.v.a32(H_FLOOR_LOST).store(1, Ordering::Release);
            if let Some(e) = self.lost_floors.iter_mut().find(|(p, _)| *p == pid) {
                e.1 = e.1.max(floor);
            } else if let Some(e) = self.lost_floors.iter_mut().find(|(p, _)| *p == 0) {
                *e = (pid, floor);
            } else {
                self.lost_overflow = true;
            }
            return false;
        };
        let d = View::dir_slot(i) + D_FLOOR;
        if floor > self.v.ld32(d) {
            self.v.a32(d).store(floor, Ordering::Release);
        }
        true
    }

    /// Advertise the change counter (zeroed, the mask set to `mask`, then the magic with
    /// Release). Only the native server calls it, after the hives are loaded: the in-wineserver
    /// writer never bumps them.
    pub fn enable_changes(&mut self, mask: u64) {
        self.chg = (true, 0, 0, mask);
        self.store_changes();
        self.v.a64(W_CHG_MAGIC).store(CHG_MAGIC, Ordering::Release);
    }

    /// One registry change; `watch`: the watched classes it touches (0 for none).
    pub fn note_change(&mut self, watch: u64) {
        if !self.chg.0 {
            return;
        }
        if watch != 0 {
            self.chg.3 |= watch;
            self.chg.2 = self.chg.2.wrapping_add(1);
        }
        self.chg.1 = self.chg.1.wrapping_add(1);
        self.store_changes();
    }

    /// The counter into the header (the values come from this writer, never read back).
    fn store_changes(&self) {
        self.v.st64(W_CHG_WATCH_MASK, self.chg.3);
        self.v
            .a64(W_CHG_WATCH_GEN)
            .store(self.chg.2, Ordering::Release);
        self.v.a64(W_CHG_GEN).store(self.chg.1, Ordering::Release);
    }

    /// (gen, watch gen, watch mask), 0s when the counter is not enabled.
    pub fn changes(&self) -> (u64, u64, u64) {
        (self.chg.1, self.chg.2, self.chg.3)
    }

    fn epoch(&self) -> u64 {
        self.v.ld64(H_EPOCH)
    }

    /// Start a new epoch: every record becomes invisible, the heap and index are empty.
    pub fn reset(&mut self) {
        let e = self.epoch().wrapping_add(2);
        self.v.a64(H_EPOCH).store(e, Ordering::Release);
        self.v.st32(W_BUMP, 0);
        self.v.st32(W_LIVE, 0);
        self.v.st32(W_TOMB, 0);
        self.v.st32(W_RESETS, self.v.ld32(W_RESETS).wrapping_add(1));
    }

    /// Find `serial`'s live slot in this epoch, or the slot to insert it into.
    /// Returns (index, live).
    fn find_slot(&self, serial: u64) -> Option<(usize, bool)> {
        let ep = self.epoch() as u32;
        let mut i = hash_u64(serial, INDEX_BITS);
        let mut reuse = None;
        for _ in 0..INDEX_SLOTS {
            let s = View::slot(i);
            if self.v.ld32(s + I_EPOCH) != ep {
                return Some((reuse.unwrap_or(i), false)); // empty in this epoch: end of chain
            }
            let len = self.v.ld32(s + I_LEN);
            if len == 0 {
                reuse.get_or_insert(i); // tombstone
            } else if self.v.ld64(s + I_SERIAL) == serial {
                return Some((i, true));
            }
            i = (i + 1) & (INDEX_SLOTS - 1);
        }
        reuse.map(|r| (r, false))
    }

    /// Is a record for `serial` present (with content if `content`)?
    pub fn has(&self, serial: u64, content: bool) -> bool {
        match self.find_slot(serial) {
            Some((i, true)) => {
                if !content {
                    return true;
                }
                let s = View::slot(i);
                let off = self.v.ld32(s + I_OFF) as usize;
                self.v
                    .rd32(off + R_FLAGS)
                    .is_some_and(|f| f & RF_CONTENT != 0)
            }
            _ => false,
        }
    }

    /// Drop `serial`'s record (a change to the key, or the key is gone).
    pub fn invalidate(&mut self, serial: u64) {
        if let Some((i, true)) = self.find_slot(serial) {
            let s = View::slot(i);
            let seq = self.v.a32(s + I_SEQ);
            seq_begin_write(seq);
            self.v.st32(s + I_LEN, 0);
            seq_end_write(seq);
            self.v.st32(W_LIVE, self.v.ld32(W_LIVE).saturating_sub(1));
            self.v.st32(W_TOMB, self.v.ld32(W_TOMB) + 1);
        }
    }

    fn record_len(k: &KeyIn, ext: Option<&KeyExt>) -> Option<usize> {
        let mut n = R_FIXED + k.namelen as usize + k.classlen as usize + k.pathlen as usize;
        if k.content != 0 {
            n = align8(n) + SUB_SIZE * k.nsub as usize + V_SIZE * k.nval as usize;
            for i in 0..k.nval as usize {
                // SAFETY: the caller passes nval entries.
                let v = unsafe { &*k.vals.add(i) };
                n = n.checked_add(v.namelen as usize + v.len as usize)?;
            }
            if let Some(x) = ext {
                for i in 0..k.nsub as usize {
                    // SAFETY: nsub entries.
                    n = n.checked_add(unsafe { (*x.subs.add(i)).namelen } as usize)?;
                }
            }
        }
        Some(align8(n))
    }

    /// Publish a key's record. Returns false when it was not published (too big).
    ///
    /// # Safety
    /// Every pointer in `k` must be valid for its length (`subs`/`vals` for `nsub`/`nval`
    /// entries, which are read even without `content` to compute the maxima).
    pub unsafe fn publish(&mut self, k: &KeyIn) -> bool {
        // SAFETY: per this function's contract.
        unsafe { self.publish_ext(k, None) }
    }

    /// [`Writer::publish`] with the native server's additions (`RF_NAMES`).
    ///
    /// # Safety
    /// As `publish`; `ext.subs` (when given) valid for `k.nsub` entries, each name for its length.
    pub unsafe fn publish_ext(&mut self, k: &KeyIn, ext: Option<&KeyExt>) -> bool {
        let Some(len) = Self::record_len(k, ext) else {
            return false;
        };
        if len > RECORD_MAX {
            self.invalidate(k.serial);
            return false;
        }
        // Room in the heap and the index (3/4 full counting tombstones), else a new epoch.
        let used = (self.v.ld32(W_LIVE) + self.v.ld32(W_TOMB)) as usize;
        if self.v.ld32(W_BUMP) as usize + len > HEAP_SIZE || used + 1 > INDEX_SLOTS * 3 / 4 {
            self.reset();
        }
        let off = HEAP_OFF + self.v.ld32(W_BUMP) as usize;
        self.v.st32(W_BUMP, self.v.ld32(W_BUMP) + len as u32);

        let b = self.v.base;
        let put = |at: usize, bytes: &[u8]| {
            // SAFETY: `off + len` is inside the heap (checked above), every `at` below is
            // inside the record.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), b.add(off + at), bytes.len()) }
        };
        let put32 = |at: usize, v: u32| put(at, &v.to_le_bytes());
        // SAFETY (slices below): pointers valid for their lengths per this fn's contract.
        let slice = |p: *const u8, n: u32| -> &[u8] {
            if n == 0 {
                &[]
            } else {
                // SAFETY: `p` is valid for `n` bytes per publish's contract (n > 0 here).
                unsafe { core::slice::from_raw_parts(p, n as usize) }
            }
        };

        let (mut max_subkey, mut max_class, mut max_value, mut max_data) = (0u32, 0u32, 0u32, 0u32);
        for i in 0..k.nsub as usize {
            // SAFETY: nsub entries.
            let c = unsafe { &*k.subs.add(i) };
            max_subkey = max_subkey.max(c.namelen);
            max_class = max_class.max(c.classlen);
        }
        for i in 0..k.nval as usize {
            // SAFETY: nval entries.
            let v = unsafe { &*k.vals.add(i) };
            max_value = max_value.max(v.namelen);
            max_data = max_data.max(v.len);
        }
        put(R_SERIAL, &k.serial.to_le_bytes());
        put(R_MODIF, &k.modif.to_le_bytes());
        put32(R_LEN, len as u32);
        let names = k.content != 0 && ext.is_some();
        put32(
            R_FLAGS,
            if k.content != 0 { RF_CONTENT } else { 0 } | if names { RF_NAMES } else { 0 },
        );
        put32(R_KEYID, ext.map_or(0, |x| x.keyid));
        put32(R_KFLAGS, ext.map_or(0, |x| x.kflags));
        put32(R_NAMELEN, k.namelen);
        put32(R_CLASSLEN, k.classlen);
        put32(R_NSUB, k.nsub);
        put32(R_NVAL, k.nval);
        put32(R_MAX_SUBKEY, max_subkey);
        put32(R_MAX_CLASS, max_class);
        put32(R_MAX_VALUE, max_value);
        put32(R_MAX_DATA, max_data);
        let mut at = R_FIXED;
        put32(R_NAME_OFF, at as u32);
        put(at, slice(k.name, k.namelen));
        at += k.namelen as usize;
        put32(R_CLASS_OFF, at as u32);
        put(at, slice(k.class, k.classlen));
        at += k.classlen as usize;
        put32(R_PATH_OFF, at as u32);
        put32(R_PATHLEN, k.pathlen);
        put(at, slice(k.path, k.pathlen));
        at += k.pathlen as usize;
        if k.content != 0 {
            at = align8(at);
            put32(R_SUB_OFF, at as u32);
            let subs = at;
            at += SUB_SIZE * k.nsub as usize;
            for i in 0..k.nsub as usize {
                let e = subs + i * SUB_SIZE;
                // SAFETY: nsub entries.
                put(
                    e + SUB_SERIAL,
                    &unsafe { (*k.subs.add(i)).serial }.to_le_bytes(),
                );
                let (keyid, kflags, name, namelen) = match ext {
                    Some(x) => {
                        // SAFETY: `ext.subs` has nsub entries (publish_ext's contract).
                        let c = unsafe { &*x.subs.add(i) };
                        (c.keyid, c.kflags, c.name, c.namelen)
                    }
                    None => (0, 0, core::ptr::null(), 0),
                };
                put32(e + SUB_KEYID, keyid);
                put32(e + SUB_KFLAGS, kflags);
                put32(e + SUB_NAME_OFF, at as u32);
                put32(e + SUB_NAMELEN, namelen);
                put(at, slice(name, namelen));
                at += namelen as usize;
            }
            let vals = at;
            put32(R_VAL_OFF, vals as u32);
            at += V_SIZE * k.nval as usize;
            for i in 0..k.nval as usize {
                // SAFETY: nval entries.
                let v = unsafe { &*k.vals.add(i) };
                let e = vals + i * V_SIZE;
                put32(e + V_NAMELEN, v.namelen);
                put32(e + V_TYPE, v.type_);
                put32(e + V_LEN, v.len);
                put32(e + V_NAME_OFF, at as u32);
                put(at, slice(v.name, v.namelen));
                at += v.namelen as usize;
                put32(e + V_DATA_OFF, at as u32);
                put(at, slice(v.data, v.len));
                at += v.len as usize;
            }
        } else {
            put32(R_SUB_OFF, 0);
            put32(R_VAL_OFF, 0);
        }
        debug_assert!(at <= len);

        let Some((i, live)) = self.find_slot(k.serial) else {
            self.reset();
            return false;
        };
        let s = View::slot(i);
        let seq = self.v.a32(s + I_SEQ);
        let was_tomb = !live && self.v.ld32(s + I_EPOCH) == self.epoch() as u32;
        seq_begin_write(seq);
        self.v.st32(s + I_EPOCH, self.epoch() as u32);
        self.v.st64(s + I_SERIAL, k.serial);
        self.v.st32(s + I_OFF, off as u32);
        self.v.st32(s + I_LEN, len as u32);
        seq_end_write(seq);
        if !live {
            self.v.st32(W_LIVE, self.v.ld32(W_LIVE) + 1);
            if was_tomb {
                self.v.st32(W_TOMB, self.v.ld32(W_TOMB).saturating_sub(1));
            }
        }
        self.v.st64(W_PUBLISHED, self.v.ld64(W_PUBLISHED) + 1);
        true
    }

    fn dir_find(&self, pid: u32) -> Option<usize> {
        let mut i = hash_u64(pid as u64, DIR_BITS);
        for _ in 0..DIR_SLOTS {
            let p = self.v.ld32(View::dir_slot(i) + D_PID);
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

    /// The (region, generation) of `pid`, allocating one when `create`.
    fn region_of(&mut self, pid: u32, create: bool) -> Option<(usize, u32)> {
        if let Some(i) = self.dir_find(pid) {
            let d = View::dir_slot(i);
            return Some((self.v.ld32(d + D_REGION) as usize, self.v.ld32(d + D_GEN)));
        }
        if !create || pid == PID_EMPTY || pid == PID_TOMB {
            return None;
        }
        // a free region
        let mut region = None;
        for w in 0..REGIONS / 64 {
            let used = self.v.ld64(W_REGION_USED + w * 8);
            if used != u64::MAX {
                let bit = (!used).trailing_zeros() as usize;
                self.v.st64(W_REGION_USED + w * 8, used | (1 << bit));
                region = Some(w * 64 + bit);
                break;
            }
        }
        let r = region?;
        let rgen = self.v.ld32(W_REGION_GEN + r * 4).wrapping_add(1).max(1);
        self.v.st32(W_REGION_GEN + r * 4, rgen);
        // a free directory slot (empty or tombstone)
        let mut i = hash_u64(pid as u64, DIR_BITS);
        for _ in 0..DIR_SLOTS {
            let d = View::dir_slot(i);
            let p = self.v.ld32(d + D_PID);
            if p == PID_EMPTY || p == PID_TOMB {
                self.v.st32(d + D_GEN, rgen);
                self.v.st32(d + D_REGION, r as u32);
                // (a reused slot: the previous owner's floor is not this process's; a floor
                // that could not be recorded when it was set is this process's now)
                let floor = match self.lost_floors.iter_mut().find(|(p, _)| *p == pid) {
                    Some(e) => core::mem::take(e).1,
                    None if self.lost_overflow => crate::local::LOCAL_MAX,
                    None => 0,
                };
                self.v.a32(d + D_FLOOR).store(floor, Ordering::Relaxed);
                self.v.a32(d + D_PID).store(pid, Ordering::Release);
                return Some((r, rgen));
            }
            i = (i + 1) & (DIR_SLOTS - 1);
        }
        self.free_region(r);
        None
    }

    fn free_region(&mut self, r: usize) {
        let w = W_REGION_USED + (r / 64) * 8;
        self.v.st64(w, self.v.ld64(w) & !(1u64 << (r % 64)));
    }

    /// Record (or clear, with serial 0) what handle `index` of process `pid` refers to.
    pub fn shadow(&mut self, pid: u32, index: u32, serial: u64, access: u32) {
        let index = index as usize;
        if index >= REGION_ENTRIES {
            return;
        }
        let Some((r, rgen)) = self.region_of(pid, serial != 0) else {
            return;
        };
        let e = View::shadow(r, index);
        if serial == 0 && self.v.ld32(e + S_GEN) != rgen {
            return; // never set in this region's life
        }
        let seq = self.v.a32(e + S_SEQ);
        seq_begin_write(seq);
        self.v.st32(e + S_GEN, rgen);
        self.v.st32(e + S_ACCESS, access);
        self.v.st64(e + S_SERIAL, serial);
        seq_end_write(seq);
    }

    /// Process `pid`'s handle table is gone: drop its region.
    pub fn proc_gone(&mut self, pid: u32) {
        for e in self.lost_floors.iter_mut().filter(|(p, _)| *p == pid) {
            *e = (0, 0);
        }
        if let Some(i) = self.dir_find(pid) {
            let d = View::dir_slot(i);
            let r = self.v.ld32(d + D_REGION) as usize;
            self.v.a32(d + D_PID).store(PID_TOMB, Ordering::Release);
            if r < REGIONS {
                // The next owner gets a new generation, so stale entries never match.
                self.free_region(r);
            }
        }
    }

    pub fn stats(&self) -> (u32, u32, u32, u64) {
        (
            self.v.ld32(W_LIVE),
            self.v.ld32(W_TOMB),
            self.v.ld32(W_RESETS),
            self.v.ld64(W_PUBLISHED),
        )
    }
}

// The C header (engine/server/vmmate_server.h) has the same layouts.
const _: () =
    assert!(core::mem::size_of::<KeyIn>() == 80 && core::mem::offset_of!(KeyIn, namelen) == 48);
const _: () =
    assert!(core::mem::size_of::<ValueIn>() == 32 && core::mem::size_of::<ChildIn>() == 16);
