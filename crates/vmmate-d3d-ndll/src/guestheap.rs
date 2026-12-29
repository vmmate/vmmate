//! D9N W1 (docs/designs/d3d9-wow64-native.md §4 item 8): the guest arena. Natively, the CPU
//! copies of Direct3D 9 resources (CpuStore levels, Buffer9 copies, the in-place dynamic buffers
//! DYN_ALLOC serves) must be guest-visible and below 4 GiB, so they live in guest memory the i686 side
//! allocates on request: a HOST [ALLOC] query (VirtualAlloc of [Need::bytes]) whose answer is the base.
//!
//! - Allocations below [BIG] come from [CHUNK]-sized regions under a TLSF allocator (Masmano et al.,
//!   ECRTS 2004: two-level segregated lists, O(1) alloc and free, immediate coalescing). Its block
//!   records live here, out of band: the app can write any guest byte, so nothing the allocator trusts
//!   is stored in guest memory.
//! - Allocations of [BIG] or more get a region of their own, released as soon as they are freed. At
//!   most one answered big region waits unused: adding the next releases it (its call failed or
//!   asked for another size).
//! - A chunk that becomes wholly free is kept while it is the only idle one ([KEEP_IDLE]); a further
//!   one is released. Released bases go out through [GuestHeap::take_releases] as TEARDOWN entries of
//!   kind FREE (the wake stub VirtualFrees them on the Wine thread).
//!
//! The heap never blocks and never calls the guest: when it cannot serve a request it says what to
//! ask for ([Need]), the provider tails the HOST query, and the re-issued call adds the answered region
//! ([GuestHeap::add]) and allocates again. Memory is not zeroed here: [GuestHeap::alloc_dirty] says
//! how many of a block's leading bytes may hold old bytes (they were handed out before; row 439 N3),
//! and the caller zeroes those. Each block keeps that dirty prefix, so a chunk's untouched tail stays
//! known zero when freed blocks coalesce into it. Fresh regions are VirtualAlloc's zero pages and are never cleared twice. Pure u32
//! arithmetic on guest addresses, all checked, so it runs and is tested the same on every host.
//!
//! [ALLOC]: vmmate_d3d_w64abi::host_query::ALLOC

use std::collections::{BTreeMap, HashMap};

/// Granule: every block size and address is a multiple of 16 bytes (CpuStore faces start on 16).
pub const GRAN: u32 = 16;
/// The region size asked for when the TLSF part runs out.
pub const CHUNK: u32 = 4 << 20;
/// Allocations of this size or more get a region of their own.
pub const BIG: u32 = 1 << 20;
/// VirtualAlloc's granularity: every region base and length is a multiple of it.
pub const REGION_ALIGN: u32 = 64 << 10;
/// The largest alignment [GuestHeap::alloc] serves (a region base is aligned to it).
pub const MAX_ALIGN: u32 = REGION_ALIGN;
/// Wholly free chunks kept for reuse; one more is released.
pub const KEEP_IDLE: u32 = 1;
/// Unused big regions [GuestHeap::unpark] keeps.
pub const BIG_SPARES: usize = 2;

const SL_BITS: u32 = 4;
const SL: usize = 1 << SL_BITS;
const FL: usize = 32;
const NIL: u32 = u32::MAX;

/// A region the heap needs before it can serve the request: VirtualAlloc of `bytes` (a multiple of
/// [REGION_ALIGN]); `big` says it is for one allocation of [BIG] or more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Need {
    pub bytes: u32,
    pub big: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocErr {
    /// Ask for this region, add it, and allocate again.
    Need(Need),
    /// No region can serve it: an alignment that is not a power of two or above [MAX_ALIGN], or a
    /// size beyond the 32-bit space. The caller answers out of memory.
    Invalid,
}

/// Why an answered region was refused (the provider answers out of memory, as a failed query).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegionErr {
    /// Base 0: the query failed.
    Failed,
    /// Base or length not a multiple of [REGION_ALIGN], or a length that does not match the need.
    Unaligned,
    /// The region leaves the 32-bit space.
    Wraps,
    /// The region overlaps one the heap holds.
    Overlaps,
}

#[derive(Clone, Copy, Debug)]
struct Blk {
    addr: u32,
    size: u32,
    free: bool,
    /// The leading bytes that may have been handed out since the region arrived (the rest are the
    /// region's zero pages).
    dirty: u32,
    prev_phys: u32,
    next_phys: u32,
    prev_free: u32,
    next_free: u32,
}

/// Counters for the D9N stats line (`d9_arena_kb=`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Bytes of every region held (chunks and big regions).
    pub committed: u64,
    /// Bytes handed out and not yet freed (granule-rounded; big allocations count their region).
    pub in_use: u64,
    /// Regions asked for so far (`d9_alloc_q=`).
    pub grows: u64,
}

#[derive(Debug)]
pub struct GuestHeap {
    blocks: Vec<Blk>,
    spare: Vec<u32>,
    heads: [[u32; SL]; FL],
    fl_map: u32,
    sl_map: [u16; FL],
    used: HashMap<u32, u32>,
    regions: BTreeMap<u32, u32>,
    big_spare: Vec<(u32, u32)>,
    big_used: HashMap<u32, u32>,
    idle: u32,
    releases: Vec<u32>,
    stats: HeapStats,
}

impl Default for GuestHeap {
    fn default() -> Self {
        GuestHeap {
            blocks: Vec::new(),
            spare: Vec::new(),
            heads: [[NIL; SL]; FL],
            fl_map: 0,
            sl_map: [0; FL],
            used: HashMap::new(),
            regions: BTreeMap::new(),
            big_spare: Vec::new(),
            big_used: HashMap::new(),
            idle: 0,
            releases: Vec::new(),
            stats: HeapStats::default(),
        }
    }
}

/// The TLSF class of a block of `size` bytes (a nonzero granule multiple).
fn class(size: u32) -> (usize, usize) {
    let units = size / GRAN;
    let fl = 31 - units.leading_zeros();
    let s = if fl >= SL_BITS {
        units >> (fl - SL_BITS)
    } else {
        units << (SL_BITS - fl)
    };
    (fl as usize, s as usize & (SL - 1))
}

/// The first class whose every block holds `size` bytes.
fn search_class(size: u32) -> (usize, usize) {
    let units = size / GRAN;
    let fl = 31 - units.leading_zeros();
    if fl < SL_BITS {
        return class(size);
    }
    let up = units.saturating_add((1 << (fl - SL_BITS)) - 1);
    class(up.saturating_mul(GRAN).min(u32::MAX / GRAN * GRAN))
}

impl GuestHeap {
    pub fn stats(&self) -> HeapStats {
        self.stats
    }

    /// Region bases to VirtualFree (TEARDOWN entries of kind FREE), oldest first.
    pub fn take_releases(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.releases)
    }

    /// Puts back the releases [GuestHeap::take_releases] returned that did not go out, ahead of
    /// newer ones.
    pub fn put_back_releases(&mut self, mut bases: Vec<u32>) {
        bases.append(&mut self.releases);
        self.releases = bases;
    }

    /// Whether a release is owed.
    pub fn releases_due(&self) -> bool {
        !self.releases.is_empty()
    }

    /// A region the guest allocated that [GuestHeap::add] refused for its shape (not one that
    /// overlaps a held region, whose base may be a held one's): owed its VirtualFree.
    pub fn give_back(&mut self, base: u32) {
        if base != 0 && !self.regions.contains_key(&base) {
            self.releases.push(base);
        }
    }

    /// The guest address of `len` bytes aligned to `align` (a power of two up to [MAX_ALIGN]; 0
    /// and anything below [GRAN] mean [GRAN]), or what to ask for first.
    pub fn alloc(&mut self, len: u32, align: u32) -> Result<u32, AllocErr> {
        self.alloc_dirty(len, align).map(|(addr, _)| addr)
    }

    /// [GuestHeap::alloc], with how many of the block's leading bytes may hold old bytes (the
    /// caller zeroes them).
    pub fn alloc_dirty(&mut self, len: u32, align: u32) -> Result<(u32, u32), AllocErr> {
        let align = align.max(GRAN);
        if !align.is_power_of_two() || align > MAX_ALIGN {
            return Err(AllocErr::Invalid);
        }
        let size = len
            .max(1)
            .checked_next_multiple_of(GRAN)
            .ok_or(AllocErr::Invalid)?;
        if size >= BIG {
            let bytes = size
                .checked_next_multiple_of(REGION_ALIGN)
                .ok_or(AllocErr::Invalid)?;
            let Some(i) = self.big_spare.iter().position(|&(_, l)| l == bytes) else {
                return Err(AllocErr::Need(Need { bytes, big: true }));
            };
            let (base, l) = self.big_spare.swap_remove(i);
            self.big_used.insert(base, l);
            self.stats.in_use += u64::from(l);
            return Ok((base, 0));
        }
        let want = size + (align - GRAN);
        let Some(b) = self.find(want) else {
            return Err(AllocErr::Need(Need {
                bytes: CHUNK,
                big: false,
            }));
        };
        self.unlink(b);
        if self.whole(b) {
            self.idle -= 1;
        }
        let Blk { addr, .. } = self.blocks[b as usize];
        let start = addr.next_multiple_of(align);
        let gap = start - addr;
        let b = if gap > 0 {
            let rest = self.split(b, gap);
            self.link(b);
            rest
        } else {
            b
        };
        if self.blocks[b as usize].size - size >= GRAN {
            let tail = self.split(b, size);
            self.link(tail);
        }
        let k = &mut self.blocks[b as usize];
        k.free = false;
        let dirty = std::mem::replace(&mut k.dirty, k.size);
        self.stats.in_use += u64::from(k.size);
        self.used.insert(start, b);
        Ok((start, dirty))
    }

    /// Frees what [GuestHeap::alloc] returned at `addr`; false for an address it did not hand out
    /// (or one already freed).
    pub fn free(&mut self, addr: u32) -> bool {
        if let Some(l) = self.big_used.remove(&addr) {
            self.stats.in_use -= u64::from(l);
            self.release(addr);
            return true;
        }
        let Some(mut b) = self.used.remove(&addr) else {
            return false;
        };
        self.stats.in_use -= u64::from(self.blocks[b as usize].size);
        self.blocks[b as usize].free = true;
        let prev = self.blocks[b as usize].prev_phys;
        if prev != NIL && self.blocks[prev as usize].free {
            self.unlink(prev);
            self.absorb(prev, b);
            b = prev;
        }
        let next = self.blocks[b as usize].next_phys;
        if next != NIL && self.blocks[next as usize].free {
            self.unlink(next);
            self.absorb(b, next);
        }
        if self.whole(b) {
            if self.idle >= KEEP_IDLE {
                let base = self.blocks[b as usize].addr;
                self.spare.push(b);
                self.release(base);
                return true;
            }
            self.idle += 1;
        }
        self.link(b);
        true
    }

    /// Gives back a block nobody used (a re-issue's parked block): a big one waits as a spare for
    /// the next request of its size (at most [BIG_SPARES]; the oldest beyond goes back), the rest is
    /// [GuestHeap::free]. False for an address the heap did not hand out.
    pub fn unpark(&mut self, addr: u32) -> bool {
        let Some(l) = self.big_used.remove(&addr) else {
            return self.free(addr);
        };
        self.stats.in_use -= u64::from(l);
        self.big_spare.push((addr, l));
        if self.big_spare.len() > BIG_SPARES {
            let (b, _) = self.big_spare.remove(0);
            self.release(b);
        }
        true
    }

    /// Adds the region the guest answered for `need` at `base`.
    pub fn add(&mut self, base: u32, need: Need) -> Result<(), RegionErr> {
        if base == 0 {
            return Err(RegionErr::Failed);
        }
        let len = need.bytes;
        if len == 0
            || !base.is_multiple_of(REGION_ALIGN)
            || !len.is_multiple_of(REGION_ALIGN)
            || (!need.big && len != CHUNK)
            || (need.big && len < BIG)
        {
            return Err(RegionErr::Unaligned);
        }
        let end = base.checked_add(len).ok_or(RegionErr::Wraps)?;
        if let Some((&b, &l)) = self.regions.range(..end).next_back()
            && u64::from(b) + u64::from(l) > u64::from(base)
        {
            return Err(RegionErr::Overlaps);
        }
        self.regions.insert(base, len);
        self.stats.committed += u64::from(len);
        self.stats.grows += 1;
        if need.big {
            for (b, _) in std::mem::take(&mut self.big_spare) {
                self.release(b);
            }
            self.big_spare.push((base, len));
            return Ok(());
        }
        let b = self.new_block(Blk {
            addr: base,
            size: len,
            free: true,
            dirty: 0,
            prev_phys: NIL,
            next_phys: NIL,
            prev_free: NIL,
            next_free: NIL,
        });
        self.idle += 1;
        self.link(b);
        Ok(())
    }

    fn release(&mut self, base: u32) {
        if let Some(l) = self.regions.remove(&base) {
            self.stats.committed -= u64::from(l);
        }
        self.releases.push(base);
    }

    fn whole(&self, b: u32) -> bool {
        let k = self.blocks[b as usize];
        k.prev_phys == NIL && k.next_phys == NIL
    }

    fn new_block(&mut self, k: Blk) -> u32 {
        match self.spare.pop() {
            Some(i) => {
                self.blocks[i as usize] = k;
                i
            }
            None => {
                self.blocks.push(k);
                (self.blocks.len() - 1) as u32
            }
        }
    }

    /// Splits free, unlinked `b` after `at` bytes; returns the new block (the upper part, free,
    /// unlinked).
    fn split(&mut self, b: u32, at: u32) -> u32 {
        let k = self.blocks[b as usize];
        let n = self.new_block(Blk {
            addr: k.addr + at,
            size: k.size - at,
            free: true,
            dirty: k.dirty.saturating_sub(at),
            prev_phys: b,
            next_phys: k.next_phys,
            prev_free: NIL,
            next_free: NIL,
        });
        if k.next_phys != NIL {
            self.blocks[k.next_phys as usize].prev_phys = n;
        }
        let k = &mut self.blocks[b as usize];
        k.size = at;
        k.dirty = k.dirty.min(at);
        k.next_phys = n;
        n
    }

    /// Merges `n` (the next physical block of `b`, unlinked) into `b`.
    fn absorb(&mut self, b: u32, n: u32) {
        let nk = self.blocks[n as usize];
        if nk.next_phys != NIL {
            self.blocks[nk.next_phys as usize].prev_phys = b;
        }
        let k = &mut self.blocks[b as usize];
        if nk.dirty > 0 {
            k.dirty = k.size + nk.dirty;
        }
        k.size += nk.size;
        k.next_phys = nk.next_phys;
        self.spare.push(n);
    }

    fn find(&self, size: u32) -> Option<u32> {
        let (fl, sl) = search_class(size);
        let mut fl = fl;
        let mut sls = u32::from(self.sl_map[fl]) & (u32::MAX << sl);
        if sls == 0 {
            let fls = self.fl_map & u32::MAX.checked_shl(fl as u32 + 1).unwrap_or(0);
            if fls == 0 {
                return None;
            }
            fl = fls.trailing_zeros() as usize;
            sls = u32::from(self.sl_map[fl]);
        }
        let b = self.heads[fl][sls.trailing_zeros() as usize];
        (b != NIL && self.blocks[b as usize].size >= size).then_some(b)
    }

    fn link(&mut self, b: u32) {
        let (fl, sl) = class(self.blocks[b as usize].size);
        let h = self.heads[fl][sl];
        {
            let k = &mut self.blocks[b as usize];
            k.free = true;
            k.prev_free = NIL;
            k.next_free = h;
        }
        if h != NIL {
            self.blocks[h as usize].prev_free = b;
        }
        self.heads[fl][sl] = b;
        self.fl_map |= 1 << fl;
        self.sl_map[fl] |= 1 << sl;
    }

    fn unlink(&mut self, b: u32) {
        let k = self.blocks[b as usize];
        let (fl, sl) = class(k.size);
        if k.prev_free != NIL {
            self.blocks[k.prev_free as usize].next_free = k.next_free;
        } else {
            self.heads[fl][sl] = k.next_free;
        }
        if k.next_free != NIL {
            self.blocks[k.next_free as usize].prev_free = k.prev_free;
        }
        if self.heads[fl][sl] == NIL {
            self.sl_map[fl] &= !(1 << sl);
            if self.sl_map[fl] == 0 {
                self.fl_map &= !(1 << fl);
            }
        }
    }
}

#[cfg(test)]
#[path = "guestheap_tests.rs"]
mod tests;
