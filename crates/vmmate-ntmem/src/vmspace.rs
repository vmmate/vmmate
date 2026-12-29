// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! The process's address-space map: every view (Wine's `struct file_view`: a reservation,
//! an allocation, a mapped section or image, a placeholder) as a non-overlapping interval
//! `[base, base + size)` with its view flags (`VPROT_*` view bits and `SEC_*`), in base
//! order. docs/designs/rust-vm.md, section 3.
//!
//! A two-level sorted array (a B+-tree of height 2): a directory of chunks, each holding up
//! to [`CAP`] views in base order, with the first base of every chunk in a separate key array
//! so that a lookup is two binary searches over contiguous memory. An insert or removal moves
//! at most one chunk's views (2 KiB); a full chunk splits in two; an emptied chunk leaves
//! the directory; a chunk that falls under a quarter merges with its right neighbour when both
//! fit in half a chunk. 10^5 views take ~4 MiB and stay at two binary searches per lookup.
//!
//! No allocator: chunks come from anonymous mappings (blocks of [`BLOCK_CHUNKS`] chunks,
//! reused through a free list), the directory from a mapping that doubles when full. So every
//! operation is safe to call from Wine's signal handlers.
//!
//! Concurrency: writers are serialized by the caller (Wine's virtual mutex today; the Rust
//! VM's own lock later). [`Space::generation`] is bumped before and after each change (odd while
//! a change is in progress) so that lock-free readers can validate what they read (seqlock).
//! For those readers ([`Space::find_racy`], called from signal handlers) nothing the map ever
//! pointed to is unmapped: an outgrown directory stays mapped (its successor is twice as large,
//! so the total is bounded by twice the live directory) and chunks go to a free list.

use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering, fence};

/// One view.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct View {
    pub base: usize,
    pub size: usize,
    /// `VPROT_*` view bits | `SEC_*` (Wine's `file_view.protect`).
    pub prot: u32,
    /// The caller's handle for the view (ntdll's `struct file_view *`), returned by the lookups so
    /// that `find_view` needs no second map (patch arm64ec/0094); 0 when unused.
    pub cookie: usize,
}

impl View {
    #[inline]
    pub fn end(&self) -> usize {
        self.base + self.size
    }
}

/// Views per chunk.
pub const CAP: usize = 64;
/// Chunks per anonymous mapping.
const BLOCK_CHUNKS: usize = 64;

#[repr(C)]
struct Chunk {
    len: usize,
    v: [View; CAP],
}

fn anon(size: usize) -> *mut u8 {
    // SAFETY: plain anonymous mapping, checked.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        ptr::null_mut()
    } else {
        p.cast()
    }
}

/// Why a change was refused (the map is unchanged).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The new view overlaps an existing one.
    Overlap,
    /// No view starts at that base.
    NotFound,
    /// Out of memory for the map itself.
    NoMemory,
    /// A lock-free read overlapped a change (`find_racy`): the answer is unknown.
    Busy,
}

pub struct Space {
    /// Chunk pointers in base order.
    dir: *mut *mut Chunk,
    /// First base of each chunk (`keys[i] == (*dir[i]).v[0].base`).
    keys: *mut usize,
    /// Chunks in use / directory capacity.
    n: usize,
    cap: usize,
    /// Free chunks (linked through their `len` field).
    free: *mut Chunk,
    /// Unused chunks of the newest block.
    bump: *mut Chunk,
    bump_left: usize,
    count: usize,
    seq: AtomicU64,
    /// The current directory as one consistent triple, and the chunk count, for lock-free readers.
    hdr: AtomicPtr<DirHdr>,
    n_pub: AtomicUsize,
}

/// A directory generation (never freed).
#[repr(C)]
struct DirHdr {
    dir: *mut *mut Chunk,
    keys: *mut usize,
    cap: usize,
}

// SAFETY: raw pointers are only written under the caller's lock (module docs).
unsafe impl Sync for Space {}
// SAFETY: Space has no thread affinity: it owns its chunk mappings and moving it moves that ownership; mutation needs &mut (the caller's lock).
unsafe impl Send for Space {}

impl Default for Space {
    fn default() -> Self {
        Self::new()
    }
}

impl Space {
    pub const fn new() -> Space {
        Space {
            dir: ptr::null_mut(),
            keys: ptr::null_mut(),
            n: 0,
            cap: 0,
            free: ptr::null_mut(),
            bump: ptr::null_mut(),
            bump_left: 0,
            count: 0,
            seq: AtomicU64::new(0),
            hdr: AtomicPtr::new(ptr::null_mut()),
            n_pub: AtomicUsize::new(0),
        }
    }

    /// Number of views.
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Change counter: odd while a change is in progress.
    pub fn generation(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    fn begin(&self) {
        self.seq.fetch_add(1, Ordering::AcqRel);
    }

    fn end(&self) {
        self.n_pub.store(self.n, Ordering::Release);
        self.seq.fetch_add(1, Ordering::Release);
    }

    #[inline]
    fn chunk(&self, i: usize) -> &Chunk {
        debug_assert!(i < self.n);
        // SAFETY: i < n, every directory entry below n is a live chunk.
        unsafe { &**self.dir.add(i) }
    }

    #[inline]
    #[allow(
        clippy::mut_from_ref,
        reason = "chunks are raw storage; writers are serialised by the caller's lock"
    )]
    fn chunk_mut(&self, i: usize) -> &mut Chunk {
        debug_assert!(i < self.n);
        // SAFETY: as above; writers are serialized by the caller.
        unsafe { &mut **self.dir.add(i) }
    }

    #[inline]
    fn key(&self, i: usize) -> usize {
        // SAFETY: i < n.
        unsafe { *self.keys.add(i) }
    }

    fn set_key(&self, i: usize) {
        // SAFETY: i < n; the chunk is not empty.
        unsafe { *self.keys.add(i) = self.chunk(i).v[0].base };
    }

    fn alloc_chunk(&mut self) -> *mut Chunk {
        if !self.free.is_null() {
            let c = self.free;
            // SAFETY: free chunks store the next free chunk in `len`.
            self.free = unsafe { (*c).len } as *mut Chunk;
            // SAFETY: `c` is the non-null head of this Space's free list, a chunk it owns; `&mut self` excludes other writers.
            unsafe { (*c).len = 0 };
            return c;
        }
        if self.bump_left == 0 {
            let b = anon(BLOCK_CHUNKS * core::mem::size_of::<Chunk>());
            if b.is_null() {
                return ptr::null_mut();
            }
            self.bump = b.cast();
            self.bump_left = BLOCK_CHUNKS;
        }
        let c = self.bump;
        // SAFETY: within the block.
        self.bump = unsafe { self.bump.add(1) };
        self.bump_left -= 1;
        c
    }

    fn free_chunk(&mut self, c: *mut Chunk) {
        // SAFETY: c is a chunk we own and no longer reference.
        unsafe { (*c).len = self.free as usize };
        self.free = c;
    }

    /// Room for one more directory entry.
    fn reserve_dir(&mut self) -> bool {
        if self.n < self.cap {
            return true;
        }
        let cap = if self.cap == 0 { 512 } else { self.cap * 2 };
        let page = 1 << 14;
        let bytes = (cap * core::mem::size_of::<usize>()).next_multiple_of(page);
        let d = anon(bytes);
        let k = anon(bytes);
        let h: *mut DirHdr = anon(page).cast();
        if d.is_null() || k.is_null() || h.is_null() {
            // SAFETY: unmapping what we just mapped.
            unsafe {
                if !d.is_null() {
                    libc::munmap(d.cast(), bytes);
                }
                if !k.is_null() {
                    libc::munmap(k.cast(), bytes);
                }
                if !h.is_null() {
                    libc::munmap(h.cast(), page);
                }
            }
            return false;
        }
        if self.n > 0 {
            // SAFETY: both old arrays hold n entries, the new ones cap > n.
            unsafe {
                ptr::copy_nonoverlapping(self.dir, d.cast(), self.n);
                ptr::copy_nonoverlapping(self.keys, k.cast(), self.n);
            }
        }
        // The old arrays stay mapped: a lock-free reader may still be reading them.
        self.dir = d.cast();
        self.keys = k.cast();
        self.cap = cap;
        // SAFETY: fresh page.
        unsafe {
            h.write(DirHdr {
                dir: self.dir,
                keys: self.keys,
                cap,
            })
        };
        self.hdr.store(h, Ordering::Release);
        true
    }

    /// Index of the last chunk whose first base is <= addr (None: addr is below every view).
    fn chunk_le(&self, addr: usize) -> Option<usize> {
        // partition point: number of keys <= addr
        let (mut lo, mut hi) = (0, self.n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.key(mid) <= addr {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo.checked_sub(1)
    }

    /// Position (chunk, index) of the last view whose base is <= addr.
    fn pos_le(&self, addr: usize) -> Option<(usize, usize)> {
        let ci = self.chunk_le(addr)?;
        let c = self.chunk(ci);
        let v = &c.v[..c.len];
        let (mut lo, mut hi) = (0, v.len());
        while lo < hi {
            let mid = (lo + hi) / 2;
            if v[mid].base <= addr {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // v[0].base == key <= addr, so lo >= 1
        Some((ci, lo - 1))
    }

    fn at(&self, (ci, i): (usize, usize)) -> View {
        self.chunk(ci).v[i]
    }

    /// The position after `p`.
    fn next_pos(&self, (ci, i): (usize, usize)) -> Option<(usize, usize)> {
        if i + 1 < self.chunk(ci).len {
            Some((ci, i + 1))
        } else if ci + 1 < self.n {
            Some((ci + 1, 0))
        } else {
            None
        }
    }

    fn first_pos(&self) -> Option<(usize, usize)> {
        (self.n > 0).then_some((0, 0))
    }

    /// The view containing `addr`.
    pub fn find(&self, addr: usize) -> Option<View> {
        let v = self.at(self.pos_le(addr)?);
        (addr < v.end()).then_some(v)
    }

    /// [`Space::find`] without the caller's lock, from a signal handler: no lock, no allocation,
    /// only reads of memory that stays mapped. `Err(Error::Busy)` when a change was in progress or happened
    /// during the read (the caller treats the answer as unknown).
    ///
    /// # Safety
    /// `this` points to a live `Space` (the process-wide one, never freed).
    pub unsafe fn find_racy(this: *const Space, addr: usize) -> Result<Option<View>, Error> {
        // SAFETY: only atomics and raw reads through pointers into never-unmapped memory.
        unsafe {
            let s1 = (*this).seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                return Err(Error::Busy);
            }
            let h = (*this).hdr.load(Ordering::Acquire);
            if h.is_null() {
                return Ok(None);
            }
            let (dir, keys, cap) = ((*h).dir, (*h).keys, (*h).cap);
            let n = (*this).n_pub.load(Ordering::Acquire).min(cap);
            let (mut lo, mut hi) = (0, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if keys.add(mid).read_volatile() <= addr {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            let mut found = None;
            if lo > 0 {
                let c = dir.add(lo - 1).read_volatile();
                if !c.is_null() {
                    let len = core::ptr::addr_of!((*c).len).read_volatile().min(CAP);
                    let v = core::ptr::addr_of!((*c).v) as *const View;
                    let (mut a, mut b) = (0, len);
                    while a < b {
                        let mid = (a + b) / 2;
                        if v.add(mid).read_volatile().base <= addr {
                            a = mid + 1;
                        } else {
                            b = mid;
                        }
                    }
                    if a > 0 {
                        let view = v.add(a - 1).read_volatile();
                        if addr >= view.base && addr - view.base < view.size {
                            found = Some(view);
                        }
                    }
                }
            }
            fence(Ordering::Acquire);
            if (*this).seq.load(Ordering::Relaxed) != s1 {
                return Err(Error::Busy);
            }
            Ok(found)
        }
    }

    /// The views around `addr` without the caller's lock (`vm.rs`'s lock-free readers): the last
    /// view whose base is <= `addr` and the first view whose base is above it. No lock, no
    /// allocation, only reads of memory that stays mapped, so a read that overlaps a change is
    /// memory-safe but may see a mix of old and new values: the caller validates the answer with a
    /// sequence counter that covers every change (`vm.rs` `Seq`). Values that break the map's
    /// invariants (a view not around `addr`, an overflowing end, overlapping neighbours) answer
    /// `Err(Error::Busy)`, so the caller's arithmetic on what it gets is always in range.
    ///
    /// # Safety
    /// `this` points to a live `Space` (the process-wide one, never freed).
    pub unsafe fn racy_around(
        this: *const Space,
        addr: usize,
    ) -> Result<(Option<View>, Option<View>), Error> {
        // SAFETY: atomics, and volatile reads through pointers into memory that is never unmapped
        // (directories and chunks are kept for the life of the process); every index is clamped to
        // the capacity of the array it reads.
        unsafe {
            let h = (*this).hdr.load(Ordering::Acquire);
            if h.is_null() {
                return Ok((None, None));
            }
            let (dir, keys, cap) = ((*h).dir, (*h).keys, (*h).cap);
            let n = (*this).n_pub.load(Ordering::Acquire).min(cap);
            let (mut lo, mut hi) = (0, n);
            while lo < hi {
                let mid = (lo + hi) / 2;
                if keys.add(mid).read_volatile() <= addr {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            // the chunk holding addr's neighbourhood: the last one starting at or below it, else the first
            let ci = lo.saturating_sub(1);
            if ci >= n {
                return Ok((None, None));
            }
            let views = |c: *mut Chunk| -> (*const View, usize) {
                if c.is_null() {
                    return (ptr::null(), 0);
                }
                let len = ptr::addr_of!((*c).len).read_volatile().min(CAP);
                (ptr::addr_of!((*c).v) as *const View, len)
            };
            let (v, len) = views(dir.add(ci).read_volatile());
            let (mut a, mut b) = (0, len);
            while a < b {
                let mid = (a + b) / 2;
                if v.add(mid).read_volatile().base <= addr {
                    a = mid + 1;
                } else {
                    b = mid;
                }
            }
            let le = if a > 0 {
                Some(v.add(a - 1).read_volatile())
            } else {
                None
            };
            let next = if a < len {
                Some(v.add(a).read_volatile())
            } else if ci + 1 < n {
                let (w, wl) = views(dir.add(ci + 1).read_volatile());
                if wl > 0 {
                    Some(w.read_volatile())
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(l) = le
                && (l.base > addr || l.size == 0 || l.base.checked_add(l.size).is_none())
            {
                return Err(Error::Busy);
            }
            if let Some(x) = next
                && (x.base <= addr
                    || x.size == 0
                    || x.base.checked_add(x.size).is_none()
                    || le.is_some_and(|l| x.base < l.end()))
            {
                return Err(Error::Busy);
            }
            Ok((le, next))
        }
    }

    /// The view containing all of `[addr, addr + size)` (Wine's `find_view`; size 0 = one byte).
    pub fn find_span(&self, addr: usize, size: usize) -> Option<View> {
        let end = addr.checked_add(size)?;
        let v = self.find(addr)?;
        (end <= v.end()).then_some(v)
    }

    /// The first view (lowest base) overlapping `[addr, addr + size)` (Wine's
    /// `find_view_range`, which returns some overlapping view; this one is the lowest).
    pub fn first_overlap(&self, addr: usize, size: usize) -> Option<View> {
        let end = addr.saturating_add(size);
        let p = match self.pos_le(addr) {
            Some(p) => {
                let v = self.at(p);
                if addr < v.end() {
                    return (size > 0).then_some(v);
                }
                self.next_pos(p)
            }
            None => self.first_pos(),
        }?;
        let v = self.at(p);
        (v.base < end).then_some(v)
    }

    /// Wine's `find_view_range`: the lowest view `v` with `v.base < addr + size` and
    /// `v.end() > addr` (the sum wraps as Wine's pointer arithmetic does; no caller wraps). Size 0
    /// keeps Wine's answer: the view strictly around `addr`, none when a view starts at `addr`.
    /// Wine's tree walk returns some view satisfying the same predicate, and exactly when one exists
    /// (the views with `end > addr` are a suffix and those with `base < addr + size` a prefix of
    /// the base order, so the matches are contiguous); this one is the first of them.
    pub fn find_range(&self, addr: usize, size: usize) -> Option<View> {
        let end = addr.wrapping_add(size);
        let p = match self.pos_le(addr) {
            Some(p) if addr < self.at(p).end() => p,
            Some(p) => self.next_pos(p)?,
            None => self.first_pos()?,
        };
        let v = self.at(p);
        (v.base < end).then_some(v)
    }

    /// The views around a free address: the end of the view below it (0 if none) and the base
    /// of the view above it (None if none). Meaningful when `addr` is in no view.
    pub fn gap(&self, addr: usize) -> (usize, Option<usize>) {
        match self.pos_le(addr) {
            Some(p) => {
                let v = self.at(p);
                let next = self.next_pos(p).map(|q| self.at(q).base);
                (v.end(), next)
            }
            None => (0, self.first_pos().map(|q| self.at(q).base)),
        }
    }

    /// The view after the one starting at `base` (or the first view at or above `addr`).
    pub fn next_after(&self, addr: usize) -> Option<View> {
        let p = match self.pos_le(addr) {
            Some(p) => self.next_pos(p),
            None => self.first_pos(),
        }?;
        Some(self.at(p))
    }

    /// Add a view. Fails without change if it overlaps another or the map is out of memory.
    pub fn insert(&mut self, view: View) -> Result<(), Error> {
        if view.size == 0 || view.base.checked_add(view.size).is_none() {
            return Err(Error::Overlap);
        }
        if self.first_overlap(view.base, view.size).is_some() {
            return Err(Error::Overlap);
        }
        if self.n == 0 {
            if !self.reserve_dir() {
                return Err(Error::NoMemory);
            }
            let c = self.alloc_chunk();
            if c.is_null() {
                return Err(Error::NoMemory);
            }
            self.begin();
            // SAFETY: fresh chunk, directory has room.
            unsafe {
                (*c).len = 1;
                (*c).v[0] = view;
                *self.dir = c;
            }
            self.n = 1;
            self.set_key(0);
            self.count = 1;
            self.end();
            return Ok(());
        }
        // target chunk: the one whose range holds the base (chunk 0 if below everything)
        let ci = self.chunk_le(view.base).unwrap_or(0);
        if self.chunk(ci).len == CAP {
            // split first (needs a directory slot and a chunk), then insert into a half
            if !self.reserve_dir() {
                return Err(Error::NoMemory);
            }
            let nc = self.alloc_chunk();
            if nc.is_null() {
                return Err(Error::NoMemory);
            }
            self.begin();
            let half = CAP / 2;
            let c = self.chunk_mut(ci);
            // SAFETY: nc is a fresh chunk; moving the upper half.
            unsafe {
                ptr::copy_nonoverlapping(c.v.as_ptr().add(half), (*nc).v.as_mut_ptr(), CAP - half);
                (*nc).len = CAP - half;
            }
            c.len = half;
            // SAFETY: room for one more entry (reserve_dir).
            unsafe {
                ptr::copy(self.dir.add(ci + 1), self.dir.add(ci + 2), self.n - ci - 1);
                ptr::copy(
                    self.keys.add(ci + 1),
                    self.keys.add(ci + 2),
                    self.n - ci - 1,
                );
                *self.dir.add(ci + 1) = nc;
            }
            self.n += 1;
            self.set_key(ci + 1);
            let ci = if view.base >= self.key(ci + 1) {
                ci + 1
            } else {
                ci
            };
            self.insert_in(ci, view);
            self.end();
            return Ok(());
        }
        self.begin();
        self.insert_in(ci, view);
        self.end();
        Ok(())
    }

    fn insert_in(&mut self, ci: usize, view: View) {
        let c = self.chunk_mut(ci);
        let at = c.v[..c.len].partition_point(|v| v.base < view.base);
        c.v.copy_within(at..c.len, at + 1);
        c.v[at] = view;
        c.len += 1;
        if at == 0 {
            self.set_key(ci);
        }
        self.count += 1;
    }

    /// Remove the view starting at `base`.
    pub fn remove(&mut self, base: usize) -> Result<View, Error> {
        let (ci, i) = self.pos_le(base).ok_or(Error::NotFound)?;
        let old = self.at((ci, i));
        if old.base != base {
            return Err(Error::NotFound);
        }
        self.begin();
        let c = self.chunk_mut(ci);
        c.v.copy_within(i + 1..c.len, i);
        c.len -= 1;
        let len = c.len;
        let cp = c as *mut Chunk;
        self.count -= 1;
        if len == 0 {
            // SAFETY: removing directory entry ci.
            unsafe {
                ptr::copy(self.dir.add(ci + 1), self.dir.add(ci), self.n - ci - 1);
                ptr::copy(self.keys.add(ci + 1), self.keys.add(ci), self.n - ci - 1);
            }
            self.n -= 1;
            self.free_chunk(cp);
        } else {
            if i == 0 {
                self.set_key(ci);
            }
            if len < CAP / 4 && ci + 1 < self.n && len + self.chunk(ci + 1).len <= CAP / 2 {
                self.merge_next(ci);
            }
        }
        self.end();
        Ok(old)
    }

    /// Move chunk ci+1's views into chunk ci and drop ci+1.
    fn merge_next(&mut self, ci: usize) {
        let nxt = self.chunk(ci + 1) as *const Chunk as *mut Chunk;
        let c = self.chunk_mut(ci);
        // SAFETY: both chunks are live; they fit in one (checked by the caller).
        unsafe {
            let m = (*nxt).len;
            ptr::copy_nonoverlapping((*nxt).v.as_ptr(), c.v.as_mut_ptr().add(c.len), m);
            c.len += m;
            ptr::copy(self.dir.add(ci + 2), self.dir.add(ci + 1), self.n - ci - 2);
            ptr::copy(
                self.keys.add(ci + 2),
                self.keys.add(ci + 1),
                self.n - ci - 2,
            );
        }
        self.n -= 1;
        self.free_chunk(nxt);
    }

    /// Change the flags of the view starting at `base`.
    pub fn set_prot(&mut self, base: usize, prot: u32) -> Result<(), Error> {
        let p = self.pos_le(base).ok_or(Error::NotFound)?;
        if self.at(p).base != base {
            return Err(Error::NotFound);
        }
        self.begin();
        self.chunk_mut(p.0).v[p.1].prot = prot;
        self.end();
        Ok(())
    }

    /// Every view in base order.
    pub fn for_each(&self, mut f: impl FnMut(&View)) {
        for ci in 0..self.n {
            let c = self.chunk(ci);
            for v in &c.v[..c.len] {
                f(v);
            }
        }
    }

    /// Internal consistency (tests, verify mode): keys match, bases strictly increase, no
    /// overlaps, counts add up.
    pub fn check(&self) -> bool {
        let mut total = 0;
        let mut prev_end = 0usize;
        let mut first = true;
        for ci in 0..self.n {
            let c = self.chunk(ci);
            if c.len == 0 || c.len > CAP || self.key(ci) != c.v[0].base {
                return false;
            }
            for v in &c.v[..c.len] {
                if v.size == 0 || (!first && v.base < prev_end) {
                    return false;
                }
                first = false;
                prev_end = v.end();
            }
            total += c.len;
        }
        total == self.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn v(base: usize, size: usize, prot: u32) -> View {
        View {
            base,
            size,
            prot,
            cookie: 0,
        }
    }

    #[test]
    fn basic() {
        let mut s = Space::new();
        assert!(s.find(0x1000).is_none());
        assert_eq!(s.gap(0x5000), (0, None));
        s.insert(v(0x10000, 0x10000, 1)).unwrap();
        s.insert(v(0x30000, 0x1000, 2)).unwrap();
        assert_eq!(s.insert(v(0x1f000, 0x2000, 0)), Err(Error::Overlap));
        assert_eq!(s.find(0x10000).unwrap().prot, 1);
        assert_eq!(s.find(0x1ffff).unwrap().prot, 1);
        assert!(s.find(0x20000).is_none());
        assert_eq!(s.gap(0x20000), (0x20000, Some(0x30000)));
        assert_eq!(s.gap(0x100), (0, Some(0x10000)));
        assert_eq!(s.gap(0x40000), (0x31000, None));
        assert!(s.find_span(0x1f000, 0x1000).is_some());
        assert!(s.find_span(0x1f000, 0x1001).is_none());
        assert_eq!(s.first_overlap(0x0, 0x10001).unwrap().base, 0x10000);
        assert_eq!(s.first_overlap(0x20000, 0x10001).unwrap().base, 0x30000);
        assert!(s.first_overlap(0x20000, 0x10000).is_none());
        assert_eq!(s.find_range(0x10000, 0), None);
        assert_eq!(s.find_range(0x10001, 0).unwrap().base, 0x10000);
        assert_eq!(s.find_range(0x0, 0x10000), None);
        assert_eq!(s.find_range(0x0, 0x10001).unwrap().base, 0x10000);
        assert_eq!(s.find_range(0x1ffff, 0x20000).unwrap().base, 0x10000);
        assert_eq!(s.find_range(0x20000, 0x10001).unwrap().base, 0x30000);
        assert_eq!(s.find_range(0x31000, 0x1000), None);
        s.set_prot(0x30000, 7).unwrap();
        assert_eq!(s.find(0x30000).unwrap().prot, 7);
        assert_eq!(s.remove(0x10000).unwrap().prot, 1);
        assert_eq!(s.remove(0x10000), Err(Error::NotFound));
        assert!(s.check());
        assert_eq!(s.len(), 1);
    }

    /// Random inserts/removes/lookups against a BTreeMap model, enough to split and merge
    /// chunks many times.
    #[test]
    #[allow(
        clippy::map_entry,
        reason = "the model is checked before and updated after the Space call"
    )]
    fn model() {
        let mut s = Space::new();
        let mut m: BTreeMap<usize, View> = BTreeMap::new();
        let mut x: u64 = 0x9e3779b97f4a7c15;
        let mut rnd = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for round in 0..200_000 {
            let slot = rnd(20_000) as usize;
            let base = 0x10000 + slot * 0x10000;
            let size = (1 + rnd(16) as usize) * 0x1000;
            match rnd(3) {
                0 | 1 if round < 120_000 => {
                    let r = s.insert(v(base, size, slot as u32));
                    if m.contains_key(&base) {
                        assert_eq!(r, Err(Error::Overlap));
                    } else {
                        r.unwrap();
                        m.insert(base, v(base, size, slot as u32));
                    }
                }
                _ => {
                    let r = s.remove(base);
                    match m.remove(&base) {
                        Some(old) => assert_eq!(r.unwrap(), old),
                        None => assert_eq!(r, Err(Error::NotFound)),
                    }
                }
            }
            let probe = 0x10000 + rnd(20_001 * 0x10000) as usize;
            let want = m
                .range(..=probe)
                .next_back()
                .map(|(_, v)| *v)
                .filter(|v| probe < v.end());
            assert_eq!(s.find(probe), want);
            let len = rnd(0x40000) as usize;
            let lowest = m
                .range(..=probe)
                .next_back()
                .into_iter()
                .chain(m.range(probe + 1..).next())
                .map(|(_, v)| *v)
                .find(|v| v.base < probe.wrapping_add(len) && v.end() > probe);
            assert_eq!(s.find_range(probe, len), lowest);
            if want.is_none() {
                let below = m
                    .range(..=probe)
                    .next_back()
                    .map(|(_, v)| v.end())
                    .unwrap_or(0);
                let above = m.range(probe + 1..).next().map(|(b, _)| *b);
                assert_eq!(s.gap(probe), (below, above));
            }
            if round % 4096 == 0 {
                assert!(s.check());
                assert_eq!(s.len(), m.len());
            }
        }
        assert!(s.check());
        let mut all = Vec::new();
        s.for_each(|v| all.push(*v));
        assert_eq!(all, m.values().copied().collect::<Vec<_>>());
        assert!(s.generation().is_multiple_of(2));
        for probe in [0usize, 0x10000, 0x23456789, 0x10000 + 7777 * 0x10000] {
            // SAFETY: `s` is a live local Space, borrowed for the whole call; no writer runs concurrently.
            assert_eq!(unsafe { Space::find_racy(&s, probe) }, Ok(s.find(probe)));
        }
        for v in &all {
            assert_eq!(
                // SAFETY: `s` is a live local Space, borrowed for the whole call; no writer runs concurrently.
                unsafe { Space::find_racy(&s, v.base + v.size - 1) },
                Ok(Some(*v))
            );
        }
    }
}
