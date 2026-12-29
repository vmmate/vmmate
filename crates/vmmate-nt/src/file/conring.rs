// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! CON1 (docs/designs/con1-console-ring.md; K4.5 step 2 revised): console writes through a
//! per-console shared ring that conhost's own ntdll drains, instead of one wineserver request and
//! one conhost fetch per write.
//!
//! **The objects** (CON2, docs/designs/con2-shm.md). The wineserver makes two shared-memory objects
//! at start when the switch is on ([`vmm_conring_init`], [`crate::shmobj`]): nobody can resize them
//! and no path names them; every process maps the descriptors the server sends it
//! ([`vmm_conring_map`]). The header object, read-only outside the server, holds:
//! - a routing table written by the server only (per-entry sequence lock): an object identity (as
//!   the handle mirror shows it) to its kind: a screen buffer (its console's slot, the slot's
//!   generation, conhost's id of the buffer), a console output object (acts on the caller's
//!   console's active buffer), a console (slot, generation, active buffer id), a console server
//!   object (conhost's handle: slot, generation); and one word per K2 region, the process's console;
//! - each slot's server line (magic, generation, console, closed, barrier, ready).
//!
//! The data object, read-write for every process, holds [`SLOTS`] console slots: a control page
//! (the writers' line, conhost's line) and a [`CAP`]-byte data area.
//!
//! **Writers** ([`vmm_conring_write`], at K4.2's flagged console write): copy the data to a bounce
//! buffer (a bad pointer faults before anything is reserved), reserve with one compare-and-swap on
//! the slot's `reserve` word (generation in its top 16 bits; the tail padding in the same step, so
//! an entry never wraps), claim the entry header by a compare-and-swap of its tag (RESERVED with the
//! length), copy, and commit by a compare-and-swap RESERVED → COMMITTED. When conhost said it
//! sleeps, the writer that takes its flag wakes it with a 0-byte write through the request path,
//! before it lets signals in again.
//!
//! **Conhost** ([`vmm_conhost_next`], the unix side of its `get_next_console_request`): every entry
//! committed when a request arrives from the server is handed to conhost before that request (held
//! meanwhile), as if fetched, so a write that returned before a query, a mode change, a read or a
//! close is rendered before it. Entries go in position order among the committed ones; an
//! uncommitted one (its writer is copying: its call has not returned) is passed over, and
//! `drained` (what writers may reuse) advances over the consumed prefix only.
//!
//! **A tag** is `(position + 1) << 16 | length << 2 | state`: a header whose tag does not name its
//! own position (an earlier lap, never written, garbage) is never trusted. An impossible `reserve`
//! or length poisons the slot (every writer back to the request path). The server never reads ring
//! data.
//!
//! Switch `VMMATE_CON_RING=1` in every process and the wineserver; kill
//! `VMMATE_NT_OFF=console_ring`. Needs K4.2 (`console_batch`) and K4.5 (`console_mode`: a ring
//! write's IOSB uses the handle's options K4.5 learnt).

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering, fence};

#[cfg(test)]
mod tests;

/// Mapping granule (Apple Silicon pages are 16 KiB).
pub const PAGE: usize = 16 * 1024;
/// Data bytes of a console's ring.
pub const CAP: usize = 256 * 1024;
pub const SLOT_SIZE: usize = PAGE + CAP;
pub const SLOTS: usize = 64;
/// Entries are this aligned, so a padding header always fits the tail.
pub const ALIGN: usize = 32;
pub const ENTRY_HDR: usize = 16;
/// Longest write one entry takes (longer ones take the request path, synchronously).
pub const MAX_DATA: usize = 8 * 1024;

const FILE_MAGIC: u64 = u64::from_le_bytes(*b"VMMCRNG1");
const ROUTE_OFF: usize = PAGE;
pub const ROUTE_N: usize = 1024;
const ROUTE_ENTRY: usize = 32;
const ROUTE_WINDOW: usize = 16;
const REGION_OFF: usize = ROUTE_OFF + ROUTE_N * ROUTE_ENTRY;
const REGIONS: usize = crate::obj::layout::REGIONS;
/// The slots' server lines (CON2: in the header object, read-only for every client).
const SRV_OFF: usize = (REGION_OFF + REGIONS * 8 + PAGE - 1) & !(PAGE - 1);
const SRV_LINE: usize = 128;
/// The header object (CON2): written by the server only.
pub const HDR_SIZE: usize = (SRV_OFF + SLOTS * SRV_LINE + PAGE - 1) & !(PAGE - 1);
/// The data object: per slot its writers' and conhost's lines and its data area.
pub const DATA_SIZE: usize = SLOTS * SLOT_SIZE;

// a slot's lines (128-byte cache lines apart): the server's line (S_*, in the header object since
// CON2), the writers' line and conhost's line (W_*, C_*, the slot's control page in the data object)
const S_MAGIC: usize = 0;
const S_GEN: usize = 4;
const S_CONSOLE: usize = 8;
const S_SERVER: usize = 16;
const S_CLOSED: usize = 24;
/// requests the server queued for conhost whose callers do not wait for them (INIT_OUTPUT,
/// ACTIVATE, CLOSE_OUTPUT, an overlapped write...) and conhost has not reported yet: while there
/// is one, writes take the synchronous request path, behind it
const S_BARRIER: usize = 28;
/// conhost drains the ring: the server set it at a fetch of conhost's hook that found its queue empty,
/// so no write the server completed at once (K4.2) is still queued ahead of ring entries. Writers use
/// the ring only from then on (a conhost without the switch never drains it)
const S_READY: usize = 32;
const W_RESERVE: usize = 128;
/// writers between their generation check and their commit (the server reformats a slot only
/// when it is 0, so a stalled writer never lands in another console)
const W_INFLIGHT: usize = 136;
const C_DRAINED: usize = 256;
const C_SLEEPING: usize = 264;
const C_POISON: usize = 268;
const SLOT_LIVE: u32 = 0x4352_4e47;

/// Routing kinds.
pub mod kind {
    pub const BUFFER: u32 = 1;
    pub const OUTPUT: u32 = 2;
    pub const CONSOLE: u32 = 3;
    pub const SERVER: u32 = 4;
}

/// Entry states (a tag's low two bits).
const ST_DONE: u64 = 0;
const ST_RESERVED: u64 = 1;
const ST_COMMITTED: u64 = 2;
/// padding to the end of the data area
const ST_PAD: u64 = 3;

const POS_MASK: u64 = (1 << 48) - 1;
const LEN_MASK: u64 = 0x3fff;
const _: () = assert!(MAX_DATA as u64 <= LEN_MASK && CAP.is_multiple_of(ALIGN));

const FILE_DEVICE_CONSOLE: u32 = 0x50;
/// Wine's `IOCTL_CONDRV_WRITE_CONSOLE` / `IOCTL_CONDRV_WRITE_FILE` (include/wine/condrv.h:
/// CTL_CODE(FILE_DEVICE_CONSOLE, 30 / 31, METHOD_BUFFERED, FILE_WRITE_ACCESS)).
pub const WRITE_CONSOLE: u32 = FILE_DEVICE_CONSOLE << 16 | 2 << 14 | 30 << 2;
pub const WRITE_FILE: u32 = FILE_DEVICE_CONSOLE << 16 | 2 << 14 | 31 << 2;

#[inline]
fn tag(pos: u64, st: u64, len: u64) -> u64 {
    (pos + 1) << 16 | (len & LEN_MASK) << 2 | st
}

#[inline]
fn tag_pos(t: u64) -> Option<u64> {
    (t >> 16).checked_sub(1)
}

#[inline]
fn tag_len(t: u64) -> usize {
    ((t >> 2) & LEN_MASK) as usize
}

#[inline]
fn round(n: usize) -> usize {
    (n + ALIGN - 1) & !(ALIGN - 1)
}

#[inline]
fn off_of(pos: u64) -> usize {
    (pos % CAP as u64) as usize
}

/// A slot: its server line, its control page and its data area (a test buffer or the mapped
/// objects).
#[derive(Clone, Copy)]
pub struct Ring {
    /// the server's line (read-only in clients)
    srv: *mut u8,
    /// the control page (writers' and conhost's lines), the data area after it
    hdr: *mut u8,
}

// SAFETY: every shared field is accessed through atomics or under the module's per-field rules.
unsafe impl Send for Ring {}
// SAFETY: as above.
unsafe impl Sync for Ring {}

/// Why a write did not go to the ring.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Refused {
    /// not live, closed, poisoned, another generation: the request path as before
    Gone,
    /// no room (conhost is behind by the whole ring): the synchronous request path
    Full,
    /// the entry header was not free (a hostile writer): the synchronous request path
    Abandoned,
}

/// An entry ready for conhost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub pos: u64,
    pub code: u32,
    pub output: u32,
    pub len: u32,
}

impl Ring {
    /// A slot in one buffer (tests): the server line is the control page's first line, which the
    /// writers' and conhost's lines leave unused.
    ///
    /// # Safety
    /// `hdr` points to [`SLOT_SIZE`] bytes, 8-aligned, valid for the Ring's life.
    pub unsafe fn at(hdr: *mut u8) -> Ring {
        Ring { srv: hdr, hdr }
    }

    /// # Safety
    /// `srv` points to [`SRV_LINE`] bytes and `hdr` to [`SLOT_SIZE`] bytes, 8-aligned, valid for
    /// the Ring's life.
    pub unsafe fn split(srv: *mut u8, hdr: *mut u8) -> Ring {
        Ring { srv, hdr }
    }

    fn s32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= SRV_LINE);
        // SAFETY: server line offsets are constants inside the line, 4-aligned.
        unsafe { &*(self.srv.add(off) as *const AtomicU32) }
    }

    fn s64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= SRV_LINE);
        // SAFETY: as s32, 8-aligned.
        unsafe { &*(self.srv.add(off) as *const AtomicU64) }
    }

    fn a32(&self, off: usize) -> &AtomicU32 {
        // SAFETY: header offsets are constants inside the first page, 4-aligned.
        unsafe { &*(self.hdr.add(off) as *const AtomicU32) }
    }

    fn a64(&self, off: usize) -> &AtomicU64 {
        // SAFETY: as a32, 8-aligned.
        unsafe { &*(self.hdr.add(off) as *const AtomicU64) }
    }

    fn data(&self) -> *mut u8 {
        // SAFETY: the data area follows the header page inside the slot.
        unsafe { self.hdr.add(PAGE) }
    }

    /// The tag of the entry header at data offset `off` (32-aligned, below CAP).
    fn etag(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off.is_multiple_of(ALIGN) && off < CAP);
        // SAFETY: a 32-aligned offset below CAP leaves 32 bytes inside the data area.
        unsafe { &*(self.data().add(off) as *const AtomicU64) }
    }

    /// code | output << 32, written by the entry's writer before it commits.
    fn emeta(&self, off: usize) -> &AtomicU64 {
        // SAFETY: as etag, the next word.
        unsafe { &*(self.data().add(off + 8) as *const AtomicU64) }
    }

    // ------------------------------------------------------------------ server

    /// Server: format a free slot for a console of generation `generation` (the magic last).
    /// Positions restart at 0, so every old tag is cleared. False: a writer of an earlier
    /// generation is still inside its write (the reservation word now refuses it): use another
    /// slot.
    pub fn format(&self, generation: u32, console: u64, server: u64) -> bool {
        self.s32(S_MAGIC).store(0, Ordering::SeqCst);
        // the store-then-load pairing with a writer's `inflight` increment then reserve: it sees
        // this generation and fails, or the server sees it inside
        self.a64(W_RESERVE)
            .store(((generation & 0xffff) as u64) << 48, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if self.a32(W_INFLIGHT).load(Ordering::SeqCst) != 0 {
            return false;
        }
        self.s32(S_GEN).store(generation, Ordering::Relaxed);
        self.s64(S_CONSOLE).store(console, Ordering::Relaxed);
        self.s64(S_SERVER).store(server, Ordering::Relaxed);
        self.s32(S_CLOSED).store(0, Ordering::Relaxed);
        self.s32(S_BARRIER).store(0, Ordering::Relaxed);
        self.s32(S_READY).store(0, Ordering::Relaxed);
        self.a64(C_DRAINED).store(0, Ordering::Relaxed);
        self.a32(C_SLEEPING).store(0, Ordering::Relaxed);
        self.a32(C_POISON).store(0, Ordering::Relaxed);
        for off in (0..CAP).step_by(ALIGN) {
            self.etag(off).store(0, Ordering::Relaxed);
        }
        self.s32(S_MAGIC).store(SLOT_LIVE, Ordering::Release);
        true
    }

    /// Server: conhost disconnected (writers take the request path, which fails as before).
    pub fn close(&self) {
        self.s32(S_CLOSED).store(1, Ordering::SeqCst);
    }

    /// Server: the console server object is gone; the slot may be formatted again.
    pub fn free(&self) {
        self.s32(S_CLOSED).store(1, Ordering::SeqCst);
        self.s32(S_MAGIC).store(0, Ordering::SeqCst);
    }

    pub fn is_free(&self) -> bool {
        self.s32(S_MAGIC).load(Ordering::Acquire) != SLOT_LIVE
    }

    /// Server: one more (`delta` 1) or one fewer (-1) unreported request no caller waits for.
    pub fn barrier_add(&self, delta: i32) {
        let b = self.s32(S_BARRIER);
        if delta > 0 {
            b.fetch_add(1, Ordering::SeqCst);
        } else {
            let mut v = b.load(Ordering::Relaxed);
            while v != 0 {
                match b.compare_exchange_weak(v, v - 1, Ordering::SeqCst, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(now) => v = now,
                }
            }
        }
    }

    pub fn barrier(&self) -> u32 {
        self.s32(S_BARRIER).load(Ordering::Acquire)
    }

    /// Server: conhost's hook fetched with the server's queue empty (see [`S_READY`]).
    pub fn set_ready(&self) {
        self.s32(S_READY).store(1, Ordering::SeqCst);
    }

    pub fn ready(&self) -> bool {
        self.s32(S_READY).load(Ordering::Acquire) != 0
    }

    pub fn closed(&self) -> bool {
        self.s32(S_CLOSED).load(Ordering::Acquire) != 0
    }

    pub fn console(&self) -> u64 {
        self.s64(S_CONSOLE).load(Ordering::Relaxed)
    }

    /// Formatted for generation `generation` (conhost keeps draining a closed slot).
    pub fn live(&self, generation: u32) -> bool {
        self.s32(S_MAGIC).load(Ordering::Acquire) == SLOT_LIVE
            && self.s32(S_GEN).load(Ordering::Acquire) == generation
    }

    /// Live for generation `generation`, not closed, not poisoned: conhost's hook may serve it.
    pub fn open(&self, generation: u32) -> bool {
        self.live(generation)
            && self.s32(S_CLOSED).load(Ordering::Acquire) == 0
            && self.a32(C_POISON).load(Ordering::Acquire) == 0
    }

    /// Open and ready: writers may use it.
    pub fn usable(&self, generation: u32) -> bool {
        self.open(generation) && self.ready()
    }

    /// Server: live for `generation` and not closed, from the server's own words only (CON2: the
    /// header object; a word any process may write, like `poison`, never steers the server's
    /// ordering decisions: queuing a write the usual way is always safe).
    pub fn serving(&self, generation: u32) -> bool {
        self.live(generation) && self.s32(S_CLOSED).load(Ordering::Acquire) == 0
    }

    // ------------------------------------------------------------------ writer

    /// Claims the header at `pos` (every header word of free space is 0: `format` and
    /// `advance` clear them).
    fn claim(&self, pos: u64, st: u64, len: u64) -> bool {
        self.etag(off_of(pos))
            .compare_exchange(0, tag(pos, st, len), Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }

    /// Writer: append one write. `data` is the caller's own copy (it cannot fault). Ok(true): in
    /// the ring, and this writer took conhost's sleeping flag: it must ring the doorbell.
    pub fn write(
        &self,
        generation: u32,
        code: u32,
        output: u32,
        data: &[u8],
    ) -> Result<bool, Refused> {
        self.write_held(generation, code, output, data, core::ptr::null_mut())
    }

    /// [`Ring::write`], noting in `held` (null: nowhere) while this thread is counted in the
    /// slot's `inflight`.
    fn write_held(
        &self,
        generation: u32,
        code: u32,
        output: u32,
        data: &[u8],
        held: *mut Held,
    ) -> Result<bool, Refused> {
        let inflight = self.a32(W_INFLIGHT);
        inflight.fetch_add(1, Ordering::SeqCst);
        note_inflight(held, inflight);
        // the store-then-load pairing with the server's `format`: a full fence, not only the RMW
        fence(Ordering::SeqCst);
        let r = self.write_inside(generation, code, output, data);
        note_inflight(held, core::ptr::null());
        inflight.fetch_sub(1, Ordering::Release);
        r
    }

    /// The doorbell failed (the handle closed meanwhile, the console going): conhost may still
    /// sleep, so the next writer rings (a spurious bell to an awake conhost is harmless).
    fn rearm(&self, generation: u32) {
        if self.open(generation) {
            let _ =
                self.a32(C_SLEEPING)
                    .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    fn write_inside(
        &self,
        generation: u32,
        code: u32,
        output: u32,
        data: &[u8],
    ) -> Result<bool, Refused> {
        if data.len() > MAX_DATA || !self.usable(generation) {
            return Err(Refused::Gone);
        }
        let size = round(ENTRY_HDR + data.len()) as u64;
        let g = ((generation & 0xffff) as u64) << 48;
        let res = self.a64(W_RESERVE);
        let mut r = res.load(Ordering::Acquire);
        let (pos, pad) = loop {
            if r & !POS_MASK != g {
                return Err(Refused::Gone);
            }
            let p = r & POS_MASK;
            let drained = self.a64(C_DRAINED).load(Ordering::Acquire);
            if !(p | drained).is_multiple_of(ALIGN as u64) {
                self.poison();
                return Err(Refused::Gone);
            }
            let tail = (CAP - off_of(p)) as u64;
            let pad = if size <= tail { 0 } else { tail };
            if p < drained || p + pad + size - drained > CAP as u64 {
                return Err(Refused::Full);
            }
            match res.compare_exchange_weak(
                r,
                g | (p + pad + size),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break (p + pad, pad),
                Err(now) => r = now,
            }
        };
        if pad != 0 && !self.claim(pos - pad, ST_PAD, 0) {
            return Err(Refused::Abandoned);
        }
        let len = data.len() as u64;
        if !self.claim(pos, ST_RESERVED, len) {
            return Err(Refused::Abandoned);
        }
        let off = off_of(pos);
        self.emeta(off)
            .store(code as u64 | (output as u64) << 32, Ordering::Relaxed);
        // SAFETY: [off + 16, off + size) lies in the data area (size <= tail) and is this
        // reservation's alone; `data` is the caller's own buffer.
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.data().add(off + ENTRY_HDR),
                data.len(),
            )
        };
        if self
            .etag(off)
            .compare_exchange(
                tag(pos, ST_RESERVED, len),
                tag(pos, ST_COMMITTED, len),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return Err(Refused::Abandoned);
        }
        // the store-then-load pairing with conhost's `sleep`: it sees this commit, or this writer
        // sees its flag
        fence(Ordering::SeqCst);
        let s = self.a32(C_SLEEPING);
        Ok(s.load(Ordering::Relaxed) == 1
            && s.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok())
    }

    // ------------------------------------------------------------------ conhost

    fn reserved(&self) -> Option<u64> {
        let r = self.a64(W_RESERVE).load(Ordering::Acquire);
        let g = ((self.s32(S_GEN).load(Ordering::Acquire) & 0xffff) as u64) << 48;
        (r & !POS_MASK == g).then_some(r & POS_MASK)
    }

    fn poison(&self) {
        self.a32(C_POISON).store(1, Ordering::SeqCst);
    }

    pub fn poisoned(&self) -> bool {
        self.a32(C_POISON).load(Ordering::Acquire) != 0
    }

    /// The entry size a valid tag at data offset `off` covers.
    fn size_of(t: u64, off: usize) -> usize {
        if t & 3 == ST_PAD {
            CAP - off
        } else {
            round(ENTRY_HDR + tag_len(t))
        }
    }

    /// Conhost: the first committed entry from `drained` on, passing over uncommitted ones, and
    /// the position of the first entry that keeps `drained` back (uncommitted or unwritten).
    pub fn first(&self) -> (Option<Entry>, Option<u64>) {
        if self.poisoned() {
            return (None, None);
        }
        let Some(end) = self.reserved() else {
            self.poison();
            return (None, None);
        };
        let mut p = self.a64(C_DRAINED).load(Ordering::Relaxed);
        if end < p || end - p > CAP as u64 || !(end | p).is_multiple_of(ALIGN as u64) {
            self.poison();
            return (None, None);
        }
        let mut blocked = None;
        while p < end {
            let off = off_of(p);
            let t = self.etag(off).load(Ordering::Acquire);
            if tag_pos(t) != Some(p) {
                // not claimed yet (its writer is between reserve and claim, or died there): its
                // length is unknown, so look for the next header that names its own position (the
                // reservation's header words are 0 until claimed, see `advance`)
                blocked = blocked.or(Some(p));
                let mut q = p + ALIGN as u64;
                while q < end && tag_pos(self.etag(off_of(q)).load(Ordering::Acquire)) != Some(q) {
                    q += ALIGN as u64;
                }
                p = q;
                continue;
            }
            let size = Self::size_of(t, off);
            if size > CAP - off || (t & 3 != ST_PAD && tag_len(t) > MAX_DATA) {
                self.poison();
                return (None, None);
            }
            match t & 3 {
                ST_COMMITTED => {
                    let meta = self.emeta(off).load(Ordering::Relaxed);
                    if !matches!(meta as u32, WRITE_CONSOLE | WRITE_FILE) {
                        // only writes go through the ring: anything else is forged
                        self.poison();
                        return (None, None);
                    }
                    return (
                        Some(Entry {
                            pos: p,
                            code: meta as u32,
                            output: (meta >> 32) as u32,
                            len: tag_len(t) as u32,
                        }),
                        blocked,
                    );
                }
                ST_RESERVED => blocked = blocked.or(Some(p)),
                _ => {}
            }
            p += size as u64;
        }
        (None, blocked)
    }

    /// Conhost: copy entry `e`'s data to `out` (`e.len` bytes at most).
    pub fn read(&self, e: &Entry, out: &mut [u8]) {
        let n = (e.len as usize).min(out.len());
        // SAFETY: `first` checked [off + 16, off + 16 + len) lies inside the data area.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.data().add(off_of(e.pos) + ENTRY_HDR),
                out.as_mut_ptr(),
                n,
            )
        };
    }

    /// Conhost: entry `e` was handed over; `drained` passes every consumed entry at its front.
    pub fn consume(&self, e: &Entry) {
        self.etag(off_of(e.pos))
            .store(tag(e.pos, ST_DONE, e.len as u64), Ordering::Release);
        self.advance();
    }

    fn advance(&self) {
        let Some(end) = self.reserved() else { return };
        let d = self.a64(C_DRAINED);
        let mut p = d.load(Ordering::Relaxed);
        if end < p || end - p > CAP as u64 || !(end | p).is_multiple_of(ALIGN as u64) {
            self.poison();
            return;
        }
        while p < end {
            let off = off_of(p);
            let t = self.etag(off).load(Ordering::Acquire);
            if tag_pos(t) != Some(p) || !matches!(t & 3, ST_DONE | ST_PAD) {
                break;
            }
            let size = Self::size_of(t, off);
            if size > CAP - off {
                self.poison();
                return;
            }
            // free space has every header word 0, so a reservation nobody has claimed yet reads
            // as nothing to `first`'s scan and `claim` finds its header free
            for o in (off..off + size).step_by(ALIGN) {
                self.etag(o).store(0, Ordering::Relaxed);
            }
            p += size as u64;
        }
        d.store(p, Ordering::Release);
    }

    /// Conhost: about to wait for the server. False: an entry is committed (or a writer took the
    /// flag meanwhile): do not wait, look again.
    pub fn sleep(&self) -> bool {
        let s = self.a32(C_SLEEPING);
        s.store(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if self.first().0.is_some() {
            let _ = s.compare_exchange(1, 0, Ordering::AcqRel, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Conhost: awake (writers need not ring).
    pub fn wake(&self) {
        let s = self.a32(C_SLEEPING);
        if s.load(Ordering::Relaxed) != 0 {
            s.store(0, Ordering::Release);
        }
    }

    pub fn sleeping(&self) -> bool {
        self.a32(C_SLEEPING).load(Ordering::Acquire) != 0
    }

    /// Conhost: the reservation end (0 when the word is another generation's).
    pub fn end(&self) -> u64 {
        self.reserved().unwrap_or(0)
    }

    pub fn drained(&self) -> u64 {
        self.a64(C_DRAINED).load(Ordering::Acquire)
    }
}

// ---------------------------------------------------------------------- the file

/// The mapped objects (server or client): the header object and the slots.
#[derive(Clone, Copy)]
pub struct Map {
    base: *mut u8,
    slots: *mut u8,
}

// SAFETY: the mapping lives for the process; fields follow the per-field rules above.
unsafe impl Send for Map {}
// SAFETY: as above.
unsafe impl Sync for Map {}

/// A routing entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub kind: u32,
    pub slot: u32,
    pub generation: u32,
    /// conhost's id of a screen buffer; a console's active buffer id
    pub id: u32,
}

impl Map {
    /// # Safety
    /// `hdr` points to [`HDR_SIZE`] bytes and `slots` to [`DATA_SIZE`] bytes, page-aligned, valid
    /// for the Map's life.
    pub unsafe fn split(hdr: *mut u8, slots: *mut u8) -> Map {
        Map { base: hdr, slots }
    }

    fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= HDR_SIZE);
        // SAFETY: constant or bounded offsets inside the mapping.
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= HDR_SIZE);
        // SAFETY: as a32.
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    pub fn ring(&self, slot: usize) -> Option<Ring> {
        // SAFETY: slot < SLOTS: its server line lies inside the header object, its control page
        // and data area inside the slots.
        (slot < SLOTS).then(|| unsafe {
            Ring::split(
                self.base.add(SRV_OFF + slot * SRV_LINE),
                self.slots.add(slot * SLOT_SIZE),
            )
        })
    }

    pub fn format(&self, server_start: u64, pid: u32) {
        self.a64(8).store(server_start, Ordering::Relaxed);
        self.a32(16).store(pid, Ordering::Relaxed);
        self.a64(0).store(FILE_MAGIC, Ordering::Release);
    }

    pub fn valid(&self, server_start: u64) -> bool {
        self.a64(0).load(Ordering::Acquire) == FILE_MAGIC
            && self.a64(8).load(Ordering::Relaxed) == server_start
    }

    fn route_at(i: usize) -> usize {
        ROUTE_OFF + (i % ROUTE_N) * ROUTE_ENTRY
    }

    fn home(obj: u64) -> usize {
        (obj.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as usize
    }

    /// Server: object `obj`'s route (None: removed; the entry keeps a tombstone). False: no room
    /// (writes on the object take the request path).
    pub fn route_set(&self, obj: u64, r: Option<Route>) -> bool {
        if obj <= 1 {
            return false;
        }
        let h = Self::home(obj);
        let (mut found, mut free) = (None, None);
        for p in 0..ROUTE_WINDOW {
            let e = Self::route_at(h + p);
            let o = self.a64(e + 8).load(Ordering::Relaxed);
            if o == obj {
                found = Some(e);
                break;
            }
            if o <= 1 && free.is_none() {
                free = Some(e);
            }
            if o == 0 {
                break;
            }
        }
        let e = match (found, r) {
            (Some(e), _) => e,
            (None, Some(_)) => match free {
                Some(e) => e,
                None => return false,
            },
            (None, None) => return true,
        };
        let seq = self.a32(e);
        let s = seq.load(Ordering::Relaxed) | 1;
        seq.store(s, Ordering::Relaxed);
        fence(Ordering::Release);
        let v = r.unwrap_or(Route {
            kind: 0,
            slot: 0,
            generation: 0,
            id: 0,
        });
        self.a64(e + 8)
            .store(if r.is_some() { obj } else { 1 }, Ordering::Relaxed);
        self.a32(e + 4)
            .store(v.kind | v.slot << 8, Ordering::Relaxed);
        self.a32(e + 16).store(v.generation, Ordering::Relaxed);
        self.a32(e + 20).store(v.id, Ordering::Relaxed);
        seq.store(s.wrapping_add(1), Ordering::Release);
        true
    }

    /// Client: object `obj`'s route (None also while its entry is being written).
    pub fn route(&self, obj: u64) -> Option<Route> {
        if obj <= 1 {
            return None;
        }
        let h = Self::home(obj);
        for p in 0..ROUTE_WINDOW {
            let e = Self::route_at(h + p);
            let s1 = self.a32(e).load(Ordering::Acquire);
            let o = self.a64(e + 8).load(Ordering::Relaxed);
            let ks = self.a32(e + 4).load(Ordering::Relaxed);
            let generation = self.a32(e + 16).load(Ordering::Relaxed);
            let id = self.a32(e + 20).load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let s2 = self.a32(e).load(Ordering::Relaxed);
            if s1 != s2 || s1 & 1 != 0 {
                return None;
            }
            if o == obj {
                let slot = ks >> 8;
                return (slot < SLOTS as u32).then_some(Route {
                    kind: ks & 0xff,
                    slot,
                    generation,
                    id,
                });
            }
            if o == 0 {
                return None;
            }
        }
        None
    }

    pub fn proc_set(&self, region: usize, console: u64) {
        if region < REGIONS {
            self.a64(REGION_OFF + region * 8)
                .store(console, Ordering::SeqCst);
        }
    }

    pub fn proc_console(&self, region: usize) -> Option<u64> {
        if region >= REGIONS {
            return None;
        }
        let c = self.a64(REGION_OFF + region * 8).load(Ordering::SeqCst);
        (c > 1).then_some(c)
    }

    /// Writer: where a write on the object with identity `obj` goes (`region`: the caller's K2
    /// region, for a console output object): (slot, generation, conhost output id).
    pub fn resolve(&self, obj: u64, region: Option<usize>) -> Option<(usize, u32, u32)> {
        let r = self.route(obj)?;
        match r.kind {
            kind::BUFFER => Some((r.slot as usize, r.generation, r.id)),
            kind::OUTPUT => {
                let c = self.route(self.proc_console(region?)?)?;
                (c.kind == kind::CONSOLE && c.id != 0).then_some((
                    c.slot as usize,
                    c.generation,
                    c.id,
                ))
            }
            _ => None,
        }
    }
}

fn unsafe_zeroed() -> libc::sigset_t {
    // SAFETY: sigset_t is plain data; all-zero is a valid (empty) set.
    unsafe { core::mem::zeroed() }
}

/// What a ring write holds, kept in its caller's frame (ntdll's `struct vmm_conring_held`) for
/// [`vmm_conring_fault`] after a fault longjmps out of the write. Written with volatile stores:
/// its only reader runs after the longjmp.
#[repr(C)]
pub struct Held {
    /// The caller's signal mask, while `masked` is 1.
    pub old: libc::sigset_t,
    pub masked: u32,
    /// The `inflight` word this thread is counted in, during `Ring::write`.
    pub inflight: *const AtomicU32,
}

impl Default for Held {
    fn default() -> Held {
        Held {
            old: unsafe_zeroed(),
            masked: 0,
            inflight: core::ptr::null(),
        }
    }
}

fn note_inflight(held: *mut Held, inflight: *const AtomicU32) {
    if !held.is_null() {
        // SAFETY: `held` is the caller's live Held.
        unsafe { core::ptr::write_volatile(&raw mut (*held).inflight, inflight) };
    }
}

/// Blocks Wine's asynchronous signals (suspend, terminate, interrupt) until [`restore_signals`],
/// saving the caller's mask in `held`, so a thread is not parked or ended holding an unclaimed or
/// uncommitted entry or conhost's sleeping flag (only SIGKILL or SIGSTOP can; conhost then passes
/// over it, see `Ring::first`). The faults (SEGV, BUS, ILL, FPE, TRAP) stay deliverable.
///
/// # Safety
/// `held` is valid.
unsafe fn block_signals(held: *mut Held) {
    let mut set: libc::sigset_t = unsafe_zeroed();
    // SAFETY: plain libc calls; `held` is valid (caller contract).
    unsafe {
        libc::sigfillset(&mut set);
        for sig in [
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGTRAP,
        ] {
            libc::sigdelset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &raw mut (*held).old);
        core::ptr::write_volatile(&raw mut (*held).masked, 1);
    }
}

/// Puts back the mask [`block_signals`] saved in `held` (nothing when none is held).
///
/// # Safety
/// `held` is valid.
unsafe fn restore_signals(held: *mut Held) {
    // SAFETY: `held` is valid (caller contract).
    unsafe {
        if core::ptr::read_volatile(&raw const (*held).masked) == 0 {
            return;
        }
        let old = core::ptr::read_volatile(&raw const (*held).old);
        core::ptr::write_volatile(&raw mut (*held).masked, 0);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
    }
}

fn ident(obj: u64) -> u64 {
    obj & crate::obj::layout::OBJ_MASK
}

// ---------------------------------------------------------------------- wineserver side

static SERVER: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static SERVER_SLOTS: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
/// Per slot: the console server identity it serves (the wineserver is single-threaded).
static SLOT_OWNER: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static NEXT_GEN: AtomicU32 = AtomicU32::new(1);

fn server() -> Option<Map> {
    let p = SERVER.load(Ordering::Acquire);
    // SAFETY: both set once (slots first) from mappings of HDR_SIZE and DATA_SIZE bytes that are
    // never unmapped.
    (!p.is_null()).then(|| unsafe { Map::split(p, SERVER_SLOTS.load(Ordering::Acquire)) })
}

/// The switch as the wineserver decides it (its environment carries the processes' switches).
pub fn server_wants(c: &crate::config::Config) -> bool {
    use crate::family::Family::File;
    c.con_ring
        && c.routes_to_rust(b"console_ring", File)
        && c.routes_to_rust(b"console_batch", File)
        && c.routes_to_rust(b"console_mode", File)
}

/// The ring's two objects, made and formatted ([`crate::shmobj`]): the header object (its kept
/// descriptor read-only) and the data object. None on any failure.
pub fn server_create(server_start: u64, pid: u32) -> Option<(Map, i32, i32)> {
    let hdr = crate::shmobj::create(HDR_SIZE, true)?;
    let Some(data) = crate::shmobj::create(DATA_SIZE, false) else {
        // SAFETY: the object this function made and mapped.
        unsafe {
            libc::munmap(hdr.base.cast(), hdr.len);
            libc::close(hdr.fd);
        }
        return None;
    };
    // SAFETY: fresh mappings of HDR_SIZE and DATA_SIZE bytes.
    let m = unsafe { Map::split(hdr.base, data.base) };
    m.format(server_start, pid);
    Some((m, hdr.fd, data.fd))
}

/// wineserver, at start (before its socket takes a client): make the ring's objects, which it
/// hands to each client by request (`vmm_shared_fds`, [`crate::shmobj::vmm_shared_fd`]). 0: off or
/// failed (every write takes the request path).
///
/// # Safety
/// Called once at start from wineserver.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_conring_init(_dir_fd: i32, server_start: u64) -> i32 {
    if !server_wants(crate::config()) {
        return 0;
    }
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() as u32 };
    let Some((m, hdr_fd, data_fd)) = server_create(server_start, pid) else {
        return 0;
    };
    SERVER_SLOTS.store(m.slots, Ordering::Release);
    SERVER.store(m.base, Ordering::Release);
    crate::shmobj::publish(crate::shmobj::tag::CONRING_HDR, hdr_fd);
    crate::shmobj::publish(crate::shmobj::tag::CONRING_DATA, data_fd);
    1
}

/// Server: conhost attached to (`on`) or disconnected from console `console` through its console
/// server object `srv` (tested over a map).
pub fn server_console(
    m: &Map,
    owners: &[AtomicU64; SLOTS],
    generation: &AtomicU32,
    console: u64,
    srv: u64,
    on: bool,
) {
    let (console, srv) = (ident(console), ident(srv));
    if console <= 1 || srv <= 1 {
        return;
    }
    let found = (0..SLOTS).find(|&s| owners[s].load(Ordering::Relaxed) == srv);
    if !on {
        // writers back to the request path; the slot stays until the server object goes, so
        // conhost can still hand over what was committed
        if let Some(r) = found.and_then(|s| m.ring(s)) {
            r.close();
            m.route_set(r.console(), None);
        }
        return;
    }
    if found.is_some() {
        return;
    }
    let g = generation.fetch_add(1, Ordering::Relaxed);
    let Some((s, r)) = (0..SLOTS)
        .filter(|&s| owners[s].load(Ordering::Relaxed) == 0)
        .filter_map(|s| Some((s, m.ring(s)?)))
        .find(|(_, r)| r.format(g, console, srv))
    else {
        return;
    };
    owners[s].store(srv, Ordering::Relaxed);
    let route = |k| {
        Some(Route {
            kind: k,
            slot: s as u32,
            generation: g,
            id: 0,
        })
    };
    if !m.route_set(srv, route(kind::SERVER)) || !m.route_set(console, route(kind::CONSOLE)) {
        m.route_set(srv, None);
        m.route_set(console, None);
        r.free();
        owners[s].store(0, Ordering::Relaxed);
    }
}

/// Server: console server object `srv` is destroyed: its slot is free again.
pub fn server_gone(m: &Map, owners: &[AtomicU64; SLOTS], srv: u64) {
    let srv = ident(srv);
    if srv <= 1 {
        return;
    }
    if let Some(s) = (0..SLOTS).find(|&s| owners[s].load(Ordering::Relaxed) == srv) {
        if let Some(r) = m.ring(s) {
            if m.route(r.console()).is_some_and(|c| c.slot == s as u32) {
                m.route_set(r.console(), None);
            }
            m.route_set(srv, None);
            r.free();
        }
        owners[s].store(0, Ordering::Relaxed);
    }
}

/// Server: console `console`'s active screen buffer is conhost's buffer `id` (0: none).
pub fn server_active(m: &Map, console: u64, id: u32) {
    if let Some(r) = m.route(ident(console)).filter(|r| r.kind == kind::CONSOLE) {
        m.route_set(ident(console), Some(Route { id, ..r }));
    }
}

/// Server: screen buffer `obj` (conhost's id `id`) of console `console` exists or goes.
pub fn server_buffer(m: &Map, obj: u64, console: u64, id: u32, live: bool) {
    let r = live
        .then(|| m.route(ident(console)).filter(|r| r.kind == kind::CONSOLE))
        .flatten()
        .map(|c| Route {
            kind: kind::BUFFER,
            slot: c.slot,
            generation: c.generation,
            id,
        });
    m.route_set(ident(obj), r);
}

/// Server: the slot serving console `console` now, by its CONSOLE route (gone at disconnect, so a
/// closed slot of an earlier console at the same address is never found), with its generation.
fn slot_of_console(m: &Map, console: u64) -> Option<(Ring, u32, usize)> {
    let r = m
        .route(ident(console))
        .filter(|r| r.kind == kind::CONSOLE)?;
    let ring = m
        .ring(r.slot as usize)
        .filter(|x| x.serving(r.generation))?;
    Some((ring, r.generation, r.slot as usize))
}

/// Server: a request no caller waits for was queued for conhost on console `console`: its token
/// (0: no ring) for [`server_unbarrier`] when conhost reports it or it is cancelled.
pub fn server_barrier(m: &Map, console: u64) -> u64 {
    match slot_of_console(m, console) {
        Some((r, g, s)) => {
            r.barrier_add(1);
            (s as u64 + 1) << 32 | g as u64
        }
        None => 0,
    }
}

/// Server: the request of token `token` was reported or cancelled (nothing when its slot serves
/// another generation by now).
pub fn server_unbarrier(m: &Map, token: u64) {
    let (s, g) = ((token >> 32) as usize, token as u32);
    if let Some(r) = s
        .checked_sub(1)
        .and_then(|s| m.ring(s))
        .filter(|r| r.live(g))
    {
        r.barrier_add(-1);
    }
}

/// wineserver: see [`server_barrier`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_barrier(console: u64) -> u64 {
    server().map_or(0, |m| server_barrier(&m, console))
}

/// wineserver: see [`server_unbarrier`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_unbarrier(token: u64) {
    if let Some(m) = server() {
        server_unbarrier(&m, token);
    }
}

/// Server: conhost's hook fetched from console `console` and found the queue empty. True: a slot.
pub fn server_ready(m: &Map, console: u64) -> bool {
    match slot_of_console(m, console) {
        Some((r, _, _)) => {
            r.set_ready();
            true
        }
        None => false,
    }
}

/// wineserver: see [`server_ready`] (a get_next_console_request with VMM_REQ_NOWAIT, read 0, that
/// answers STATUS_PENDING).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_ready(console: u64) -> i32 {
    server().is_some_and(|m| server_ready(&m, console)) as i32
}

/// Server: console `console` has a ring writers use. A data write the server would complete at once
/// (K4.2) is then queued the usual way, so no ring write can overtake it, whatever the writer's own
/// switches (plan review F4).
pub fn server_has(m: &Map, console: u64) -> bool {
    slot_of_console(m, console).is_some_and(|(r, _, _)| r.ready())
}

/// wineserver: see [`server_has`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_has(console: u64) -> i32 {
    server().is_some_and(|m| server_has(&m, console)) as i32
}

/// wineserver: see [`server_console`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_console(console: u64, server_obj: u64, on: i32) {
    if let Some(m) = server() {
        server_console(&m, &SLOT_OWNER, &NEXT_GEN, console, server_obj, on != 0);
    }
}

/// wineserver: see [`server_gone`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_server_gone(server_obj: u64) {
    if let Some(m) = server() {
        server_gone(&m, &SLOT_OWNER, server_obj);
    }
}

/// wineserver: see [`server_active`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_active(console: u64, id: u32) {
    if let Some(m) = server() {
        server_active(&m, console, id);
    }
}

/// wineserver: see [`server_buffer`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_buffer(obj: u64, console: u64, id: u32, live: i32) {
    if let Some(m) = server() {
        server_buffer(&m, obj, console, id, live != 0);
    }
}

/// From K4.5's publish of a console output object (file/console.rs).
pub fn server_output(obj: u64, live: bool) {
    if let Some(m) = server() {
        m.route_set(
            ident(obj),
            live.then_some(Route {
                kind: kind::OUTPUT,
                slot: 0,
                generation: 0,
                id: 0,
            }),
        );
    }
}

/// From K4.5's per-process console word (file/console.rs).
pub fn server_proc(region: usize, console: u64) {
    if let Some(m) = server() {
        m.proc_set(region, ident(console));
    }
}

// ---------------------------------------------------------------------- writers

static CLIENT: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());
static CLIENT_SLOTS: AtomicPtr<u8> = AtomicPtr::new(core::ptr::null_mut());

fn client() -> Option<Map> {
    let p = CLIENT.load(Ordering::Acquire);
    // SAFETY: both set once (slots first) from mappings of HDR_SIZE and DATA_SIZE bytes that are
    // never unmapped.
    (!p.is_null()).then(|| unsafe { Map::split(p, CLIENT_SLOTS.load(Ordering::Acquire)) })
}

/// This process uses the ring (the file features: the switch, K4.2 and K4.5 on).
fn on() -> bool {
    super::vmm_nt_file_features() & super::FILE_CONSOLE_RING != 0
}

/// Maps the descriptors the server sent: the header object read-only (its descriptor cannot
/// give a writable mapping), the data object read-write. Closes both in every case. None: a
/// descriptor missing, too small, unsealed (Linux), or another server's objects.
///
/// # Safety
/// `hdr_fd` and `data_fd` are -1 or descriptors this process owns (they are closed).
pub unsafe fn client_map(hdr_fd: i32, data_fd: i32, server_start: u64) -> Option<Map> {
    // SAFETY: the caller's descriptors, closed by map_fd.
    let (h, d) = unsafe {
        (
            crate::shmobj::map_fd(hdr_fd, HDR_SIZE, false),
            crate::shmobj::map_fd(data_fd, DATA_SIZE, true),
        )
    };
    // SAFETY: mappings of HDR_SIZE and DATA_SIZE bytes made just above.
    let m = h.zip(d).map(|(h, d)| unsafe { Map::split(h, d) });
    if let Some(m) = m.filter(|m| m.valid(server_start)) {
        return Some(m);
    }
    // SAFETY: unmapping what this function mapped.
    unsafe {
        if let Some(h) = h {
            libc::munmap(h.cast(), HDR_SIZE);
        }
        if let Some(d) = d {
            libc::munmap(d.cast(), DATA_SIZE);
        }
    }
    None
}

/// ntdll, at process start after K2's mirror: map the ring's objects from the descriptors the
/// server sent for request `vmm_shared_fds` (-1: not sent). Closes both. 1: mapped.
///
/// # Safety
/// `hdr_fd` and `data_fd` are -1 or descriptors this process owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_conring_map(hdr_fd: i32, data_fd: i32, server_start: u64) -> i32 {
    if !on() || !CLIENT.load(Ordering::Acquire).is_null() {
        // SAFETY: the caller's descriptors.
        unsafe {
            for fd in [hdr_fd, data_fd] {
                if fd >= 0 {
                    libc::close(fd);
                }
            }
        }
        return 0;
    }
    // SAFETY: the caller's descriptors.
    let Some(m) = (unsafe { client_map(hdr_fd, data_fd, server_start) }) else {
        return 0;
    };
    CLIENT_SLOTS.store(m.slots, Ordering::Release);
    CLIENT.store(m.base, Ordering::Release);
    1
}

/// ntdll: whether to ask the server for the ring's objects at start (needs `console_batch` in
/// `VMMATE_NT_ON=file_inproc` as well as `server_wants`). Configuration only:
/// [`crate::shmobj::fetch_once`] calls this from inside `vmm_nt_obj_init` before `obj::FEATURES`
/// is stored, so reading the file features here would see no mirror and turn K4 and CON1 off.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conring_wanted() -> i32 {
    let c = crate::config();
    (server_wants(c) && c.file_inproc(b"console_batch")) as i32
}

/// FILE_SYNCHRONOUS_IO_ALERT | FILE_SYNCHRONOUS_IO_NONALERT: the handle's caller waits for its I/O.
const FILE_SYNCHRONOUS_IO: u32 = 0x10 | 0x20;

/// Writer outcomes for ntdll.
pub const W_NONE: i32 = 0;
pub const W_DONE: i32 = 1;
pub const W_SYNC: i32 = 2;
/// [`write_one`] only: done, and the doorbell is this writer's to ring ([`write_handle`] rings it).
pub const W_DONE_BELL: i32 = 3;

/// Decides one flagged console write over the map (pure but for the counters; tested). `obj`:
/// the handle's object identity; `options`: the handle's learnt IOSB options; `data` None: too
/// long for an entry.
pub fn write_one(
    m: &Map,
    obj: u64,
    region: Option<usize>,
    options: Option<u32>,
    code: u32,
    data: Option<&[u8]>,
) -> i32 {
    write_one_held(m, obj, region, options, code, data, core::ptr::null_mut())
}

fn write_one_held(
    m: &Map,
    obj: u64,
    region: Option<usize>,
    options: Option<u32>,
    code: u32,
    data: Option<&[u8]>,
    held: *mut Held,
) -> i32 {
    let Some((slot, generation, output)) = m.resolve(ident(obj), region) else {
        return W_NONE;
    };
    let Some(ring) = m.ring(slot).filter(|r| r.usable(generation)) else {
        return W_NONE;
    };
    // the console uses the ring: whatever cannot go there must wait for conhost (a write the
    // server completes at once could be overtaken by this writer's next ring write)
    // an overlapped handle's write returns STATUS_PENDING and completes later: the request path
    if options.is_some_and(|o| o & FILE_SYNCHRONOUS_IO == 0) {
        return W_NONE;
    }
    let (Some(data), Some(_), 0) = (data, options, ring.barrier()) else {
        super::bump(super::ctr::CONRING_SYNC);
        return W_SYNC;
    };
    if code != WRITE_CONSOLE && code != WRITE_FILE {
        return W_NONE;
    }
    match ring.write_held(generation, code, output, data, held) {
        Ok(bell) => {
            super::bump(super::ctr::CONRING_WRITE);
            if bell {
                super::bump(super::ctr::CONRING_BELL);
                W_DONE_BELL
            } else {
                W_DONE
            }
        }
        Err(Refused::Gone) => W_NONE,
        Err(_) => {
            super::bump(super::ctr::CONRING_SYNC);
            W_SYNC
        }
    }
}

/// FILE_WRITE_DATA: what the server's `write` handler and the ioctl handler (WRITE_CONSOLE /
/// WRITE_FILE carry FILE_WRITE_ACCESS) ask of the handle.
const FILE_WRITE_DATA: u32 = 2;

/// The glue's doorbell: a 0-byte flagged WRITE_FILE on `handle` through the request path (its
/// status; 0 = conhost was woken).
pub type Bell = unsafe extern "C" fn(handle: u32) -> u32;

/// One flagged console write on a handle granting `access` (a handle without
/// FILE_WRITE_DATA goes to the server, which refuses it as before), the rest as [`write_one`].
/// Signals are blocked from reserve to commit and while `bell` rings the doorbell (a
/// thread ended between taking conhost's sleeping flag and the doorbell left conhost asleep with
/// the flag down); a failed bell puts the flag back up. W_DONE_BELL is never returned. `held`
/// notes what the write holds while it holds it ([`vmm_conring_fault`]).
///
/// # Safety
/// `held` is valid.
#[allow(
    clippy::too_many_arguments,
    reason = "the FFI entry's inputs, split out so the crate tests can make them"
)]
pub unsafe fn write_handle(
    m: &Map,
    obj: u64,
    access: u32,
    region: Option<usize>,
    options: Option<u32>,
    code: u32,
    data: Option<&[u8]>,
    bell: &mut dyn FnMut() -> u32,
    held: *mut Held,
) -> i32 {
    if access & FILE_WRITE_DATA == 0 {
        return W_NONE;
    }
    // SAFETY: caller contract.
    unsafe { block_signals(held) };
    let mut r = write_one_held(m, obj, region, options, code, data, held);
    if r == W_DONE_BELL {
        if bell() != 0
            && let Some((slot, generation, _)) = m.resolve(ident(obj), region)
            && let Some(ring) = m.ring(slot)
        {
            ring.rearm(generation);
        }
        r = W_DONE;
    }
    // SAFETY: caller contract.
    unsafe { restore_signals(held) };
    r
}

/// ntdll: a flagged console write (`code` WRITE_CONSOLE / WRITE_FILE; no event, APC or completion
/// context) of `len` > 0 bytes on `handle`. When conhost sleeps, `bell` wakes it before this
/// returns (None: the flag is put back up for the next writer).
/// - W_DONE (1): in the ring; set the IOSB (success, `*options`).
/// - W_SYNC (2): the console uses the ring: make this request WITHOUT VMM_REQ_NOWAIT.
/// - W_NONE (0): K4.2's path as before.
///
/// A fault inside (a bad `data` pointer, a truncated ring file) longjmps to the glue's `__TRY`,
/// which calls [`vmm_conring_fault`] with `held` and takes the request path.
///
/// # Safety
/// `data` is readable for `len` bytes (it may fault: the copy is made before anything is
/// reserved); `options` is writable; `held` is valid, zeroed by the caller.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_conring_write(
    handle: u32,
    code: u32,
    data: *const u8,
    len: u32,
    options: *mut u32,
    bell: Option<Bell>,
    held: *mut Held,
) -> i32 {
    if !on() || len == 0 || data.is_null() || held.is_null() {
        return W_NONE;
    }
    let Some(m) = client() else { return W_NONE };
    let Some(e1) = crate::obj::live(handle) else {
        return W_NONE;
    };
    // a write on anything without a ring (a file, a pipe, another console) leaves here
    let region = crate::obj::mirror::region();
    let Some((slot, generation, _)) = m.resolve(ident(e1.obj), region) else {
        return W_NONE;
    };
    if !m.ring(slot).is_some_and(|r| r.usable(generation)) {
        return W_NONE;
    }
    let opts = super::console::learnt_options(handle, e1.hgen);
    let mut bounce = core::mem::MaybeUninit::<[u8; MAX_DATA]>::uninit();
    let n = len as usize;
    if n <= MAX_DATA {
        // SAFETY: caller contract; a fault here holds nothing yet (this frame holds nothing that
        // needs dropping: the glue's __TRY longjmps over it).
        unsafe { core::ptr::copy_nonoverlapping(data, bounce.as_mut_ptr().cast::<u8>(), n) };
    }
    // the handle stayed that one, so its object (and its identity) cannot have been reused
    if crate::obj::live(handle) != Some(e1) {
        return W_NONE;
    }
    // SAFETY: the first n bytes were written above.
    let data = (n <= MAX_DATA)
        .then(|| unsafe { core::slice::from_raw_parts(bounce.as_ptr().cast::<u8>(), n) });
    let mut ring_bell = || match bell {
        // SAFETY: the glue's doorbell, on the caller's handle.
        Some(b) => unsafe { b(handle) },
        None => STATUS_NOT_RUNG,
    };
    // SAFETY: caller contract.
    let r = unsafe {
        write_handle(
            &m,
            e1.obj,
            e1.access,
            region,
            opts,
            code,
            data,
            &mut ring_bell,
            held,
        )
    };
    if r == W_DONE {
        // SAFETY: caller contract.
        unsafe { *options = opts.unwrap_or(0) };
    }
    r
}

/// No doorbell to ring (STATUS_UNSUCCESSFUL).
const STATUS_NOT_RUNG: u32 = 0xC000_0001;

/// ntdll's `__EXCEPT` around [`vmm_conring_write`]: a fault longjmped out of it, so put back what
/// it held: the caller's signal mask (first: a second fault on a truncated ring must not leave
/// signals blocked) and its count in the ring's `inflight` (else the slot is never reused).
///
/// # Safety
/// `held` is null or the one passed to the write.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_conring_fault(held: *mut Held) {
    if held.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let inflight = unsafe {
        restore_signals(held);
        let p = core::ptr::read_volatile(&raw const (*held).inflight);
        core::ptr::write_volatile(&raw mut (*held).inflight, core::ptr::null());
        p
    };
    if !inflight.is_null() {
        // SAFETY: `Ring::write` noted its slot's word in the mapping, which is never unmapped.
        unsafe { &*inflight }.fetch_sub(1, Ordering::Release);
    }
}

// ---------------------------------------------------------------------- conhost

/// One `get_next_console_request` of conhost (read = 0) as ntdll's glue passes it.
#[repr(C)]
pub struct ConReq {
    pub handle: u32,
    pub signal: i32,
    /// the status of the item conhost handled last (its report)
    pub status: u32,
    pub in_size: u32,
    pub in_ptr: *const u8,
    /// conhost's reply buffer
    pub reply: *mut u8,
    pub reply_cap: u32,
    // the reply
    pub code: u32,
    pub output: u32,
    pub out_size: u32,
    pub reply_size: u32,
    pub error: u32,
}

/// The glue's server call for `c`: `plain` 1 = a fetch only (status 0, no data, `c.signal`);
/// 0 = conhost's call as it made it (its report); both tell the server this conhost drains the
/// ring; 2 = conhost's call as made, without that (no ring serves it yet). Fills the reply fields of `c` (reply data in
/// `c.reply`); returns the status.
pub type ConFwd = unsafe extern "C" fn(ctx: *mut libc::c_void, c: *mut ConReq, plain: i32) -> u32;

const STATUS_PENDING: u32 = 0x103;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Prev {
    /// nothing outstanding at the server (start, after PENDING or an overflow)
    None,
    /// conhost is handling a request the server handed out: its report must reach the server
    Server,
    /// conhost handled a ring entry: nothing to report
    Ring,
}

/// A server reply held back while committed ring entries go first.
pub struct Stash {
    pub held: bool,
    pub error: u32,
    pub code: u32,
    pub output: u32,
    pub out_size: u32,
    pub len: usize,
    /// ring entries before this position go first (those reserved later are concurrent with the
    /// held reply and wait for it, so a writer that keeps writing cannot starve it)
    pub until: u64,
    buf: *mut u8,
    cap: usize,
}

impl Stash {
    pub const fn new() -> Stash {
        Stash {
            held: false,
            error: 0,
            code: 0,
            output: 0,
            out_size: 0,
            len: 0,
            until: 0,
            buf: core::ptr::null_mut(),
            cap: 0,
        }
    }

    fn room(&mut self, n: usize) -> bool {
        if n <= self.cap {
            return true;
        }
        let want = n.next_power_of_two().max(64 * 1024);
        // SAFETY: an anonymous private mapping; the old one holds nothing needed.
        unsafe {
            let p = libc::mmap(
                core::ptr::null_mut(),
                want,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            );
            if p == libc::MAP_FAILED {
                return false;
            }
            if !self.buf.is_null() {
                libc::munmap(self.buf.cast(), self.cap);
            }
            self.buf = p.cast();
            self.cap = want;
        }
        true
    }

    /// Holds the server's reply in `c` (a request, or an error with no data). False: no memory.
    fn hold(&mut self, c: &ConReq, until: u64) -> bool {
        let n = if c.error == 0 {
            c.reply_size as usize
        } else {
            0
        };
        if !self.room(n) {
            return false;
        }
        if n != 0 {
            // SAFETY: the server wrote reply_size bytes to the reply buffer; the stash holds n.
            unsafe { core::ptr::copy_nonoverlapping(c.reply, self.buf, n) };
        }
        self.held = true;
        self.error = c.error;
        self.code = c.code;
        self.output = c.output;
        self.out_size = c.out_size;
        self.len = n;
        self.until = until;
        true
    }

    /// Gives the held reply to conhost through `c` (BUFFER_OVERFLOW, still held, when its buffer
    /// is too small). True: given.
    fn give(&mut self, c: &mut ConReq) -> bool {
        if self.len > c.reply_cap as usize {
            c.error = STATUS_BUFFER_OVERFLOW;
            c.out_size = self.len as u32;
            c.reply_size = 0;
            return false;
        }
        if self.len != 0 {
            // SAFETY: the stash holds len bytes; the reply buffer reply_cap >= len.
            unsafe { core::ptr::copy_nonoverlapping(self.buf, c.reply, self.len) };
        }
        c.error = self.error;
        c.code = self.code;
        c.output = self.output;
        c.out_size = self.out_size;
        c.reply_size = self.len as u32;
        self.held = false;
        true
    }
}

impl Default for Stash {
    fn default() -> Stash {
        Stash::new()
    }
}

/// Conhost's state: one console per conhost; its calls are serialised by conhost's
/// `console_section` (a lock guards against anything else).
pub struct Host {
    pub handle: u32,
    pub slot: usize,
    pub generation: u32,
    pub prev: Prev,
    pub stash: Stash,
    pub last_signal: i32,
    /// the entry keeping `drained` back and when it was first seen (ns)
    pub blocked: Option<(u64, u64)>,
}

impl Host {
    pub const fn new() -> Host {
        Host {
            handle: 0,
            slot: usize::MAX,
            generation: 0,
            prev: Prev::None,
            stash: Stash::new(),
            last_signal: 0,
            blocked: None,
        }
    }
}

impl Default for Host {
    fn default() -> Host {
        Host::new()
    }
}

/// An entry uncommitted this long is counted as stuck (`conring-stuck`).
pub const STUCK_NS: u64 = 1_000_000_000;
/// Conhost looks at the ring this long before it sleeps, so a writer in a burst needs no doorbell
/// (plan review F6).
pub const POLL_NS: u64 = 50_000;

fn now_ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Hands entry `e` to conhost through `c`. False: its buffer is too small (BUFFER_OVERFLOW with
/// the size needed, as the server answers; the entry stays).
fn serve(ring: &Ring, e: &Entry, c: &mut ConReq) -> bool {
    if e.len > c.reply_cap {
        c.error = STATUS_BUFFER_OVERFLOW;
        c.out_size = e.len;
        c.reply_size = 0;
        return false;
    }
    if e.len != 0 {
        // SAFETY: the glue's reply buffer holds reply_cap >= len bytes.
        ring.read(e, unsafe {
            core::slice::from_raw_parts_mut(c.reply, e.len as usize)
        });
    }
    c.error = 0;
    c.code = e.code;
    c.output = e.output;
    c.out_size = 0;
    c.reply_size = e.len;
    ring.consume(e);
    super::bump(super::ctr::CONRING_SERVED);
    true
}

/// The ring's next committed entry. Counts once an entry that keeps `drained` back over
/// [`STUCK_NS`] (its writer stopped or died between reserve and commit: the ring then fills and
/// writers fall back to the request path; nothing is lost or reordered).
fn next_entry(h: &mut Host, ring: &Ring, now: u64) -> Option<Entry> {
    let (e, blocked) = ring.first();
    match (blocked, h.blocked) {
        (Some(p), Some((q, t0))) if p == q => {
            if t0 != u64::MAX && now.saturating_sub(t0) >= STUCK_NS {
                super::bump(super::ctr::CONRING_STUCK);
                h.blocked = Some((p, u64::MAX));
            }
        }
        (Some(p), _) => h.blocked = Some((p, now)),
        (None, _) => h.blocked = None,
    }
    e
}

/// One conhost call (tested with a fake server). `c`'s reply fields are the answer.
///
/// # Safety
/// `c` and its buffers are valid; `fwd` makes the server call for `c`.
pub unsafe fn host_call(
    h: &mut Host,
    ring: &Ring,
    c: &mut ConReq,
    fwd: ConFwd,
    ctx: *mut libc::c_void,
    now: u64,
) {
    ring.wake();
    let mut prev = h.prev;
    loop {
        // entries first unless conhost's report or a changed input signal must reach the server
        if prev != Prev::Server
            && (c.signal == h.last_signal || h.stash.held)
            && let Some(e) = next_entry(h, ring, now)
            && (!h.stash.held || e.pos < h.stash.until)
        {
            h.prev = if serve(ring, &e, c) { Prev::Ring } else { prev };
            return;
        }
        if h.stash.held {
            h.prev = if !h.stash.give(c) {
                prev
            } else if c.error == 0 {
                Prev::Server
            } else {
                Prev::None
            };
            return;
        }
        h.last_signal = c.signal;
        // SAFETY: caller contract.
        let st = unsafe { fwd(ctx, c, (prev != Prev::Server) as i32) };
        c.error = st;
        prev = Prev::None;
        match st {
            STATUS_PENDING => {
                if poll(ring) || next_entry(h, ring, now).is_some() || !ring.sleep() {
                    continue;
                }
                super::bump(super::ctr::CONRING_SLEEP);
                h.prev = Prev::None;
                return;
            }
            STATUS_BUFFER_OVERFLOW => {
                h.prev = Prev::None;
                return;
            }
            _ => {
                // a request, or the console gone: what was committed by now goes first
                if ring.first().0.is_some() && h.stash.hold(c, ring.end()) {
                    super::bump(super::ctr::CONRING_STASH);
                    continue;
                }
                h.prev = if st == 0 { Prev::Server } else { Prev::None };
                return;
            }
        }
    }
}

/// Conhost: true when an entry is committed within [`POLL_NS`] (spinning, then yielding).
fn poll(ring: &Ring) -> bool {
    let start = now_ns();
    let mut spins = 0u32;
    loop {
        if ring.first().0.is_some() {
            return true;
        }
        if spins < 64 {
            core::hint::spin_loop();
        } else {
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            if now_ns().saturating_sub(start) >= POLL_NS {
                return false;
            }
        }
        spins += 1;
    }
}

/// ntdll, in conhost: a get_next_console_request with read = 1 (not the hook's) set the server's
/// input signal to `signal`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_conhost_signal(signal: i32) {
    if !on() {
        return;
    }
    host_locked(|h| h.last_signal = signal);
}

/// Runs `f` on conhost's state under HOST_LOCK, kill-safe (`signals::Held`): a conhost thread
/// ended or suspended while holding it would leave every later console request spinning. Waiting
/// threads hold `Held` only across each compare-exchange attempt and drop it before spinning or
/// yielding, so `SIGQUIT` is never deferred forever if the lock holder died inside a server call.
fn host_locked<R>(f: impl FnOnce(&mut Host) -> R) -> R {
    let mut tries = 0u32;
    let held = loop {
        let held = crate::sync::signals::Held::new();
        if HOST_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            break held;
        }
        drop(held);
        core::hint::spin_loop();
        tries = tries.saturating_add(1);
        if tries >= 64 {
            // SAFETY: plain libc call; Held was dropped above.
            unsafe { libc::sched_yield() };
        }
    };
    // SAFETY: under HOST_LOCK.
    let r = f(unsafe { &mut *HOST.0.get() });
    HOST_LOCK.store(false, Ordering::Release);
    drop(held);
    r
}

struct HostCell(core::cell::UnsafeCell<Host>);
// SAFETY: accessed only under HOST_LOCK.
unsafe impl Sync for HostCell {}
static HOST: HostCell = HostCell(core::cell::UnsafeCell::new(Host::new()));
static HOST_LOCK: AtomicBool = AtomicBool::new(false);

/// Picks the slot conhost's server handle serves (None: no ring for it).
fn host_slot(m: &Map, h: &mut Host, handle: u32, signal: i32) -> Option<Ring> {
    if h.handle == handle
        && let Some(r) = m.ring(h.slot).filter(|r| r.live(h.generation))
    {
        return Some(r);
    }
    if h.stash.held || h.prev == Prev::Server {
        // mid-conversation with the server: finish it its way
        return None;
    }
    let e = crate::obj::live(handle)?;
    let r = m.route(ident(e.obj)).filter(|r| r.kind == kind::SERVER)?;
    let ring = m.ring(r.slot as usize).filter(|x| x.open(r.generation))?;
    *h = Host {
        handle,
        slot: r.slot as usize,
        generation: r.generation,
        prev: Prev::None,
        last_signal: signal,
        blocked: None,
        stash: core::mem::take(&mut h.stash),
    };
    Some(ring)
}

/// ntdll, in conhost: its `get_next_console_request` (read = 0). 1: handled, `c`'s reply fields
/// are the answer (made through `fwd` as before when no ring serves the console yet); 0: the switch
/// is off or no ring file is mapped (the glue makes the call as before; nothing was
/// sent).
///
/// # Safety
/// `c` is valid with its buffers; `fwd` makes the server call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_conhost_next(
    c: *mut ConReq,
    fwd: ConFwd,
    ctx: *mut libc::c_void,
) -> i32 {
    if !on() || c.is_null() {
        return 0;
    }
    let Some(m) = client() else { return 0 };
    // SAFETY: caller contract.
    let c = unsafe { &mut *c };
    host_locked(|h| match host_slot(&m, h, c.handle, c.signal) {
        Some(ring) => {
            // SAFETY: caller contract.
            unsafe { host_call(h, &ring, c, fwd, ctx, now_ns()) };
        }
        None if h.stash.held => {
            // the slot went with a server request held: it still goes to conhost (a buffer too
            // small for it gets BUFFER_OVERFLOW and the request stays held)
            if h.stash.give(c) {
                h.prev = if c.error == 0 {
                    Prev::Server
                } else {
                    Prev::None
                };
            }
        }
        None => {
            // the call as made (after a ring item conhost's report reaches a server that is not
            // busy, which ignores it), and what it leaves outstanding, so a Host made later
            // forwards conhost's report of a server request
            // SAFETY: caller contract.
            let st = unsafe { fwd(ctx, c, 2) };
            c.error = st;
            h.prev = if st == 0 { Prev::Server } else { Prev::None };
        }
    });
    1
}
