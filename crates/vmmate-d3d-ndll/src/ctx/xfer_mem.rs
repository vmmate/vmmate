//! Guest memory of the transfer methods (A' item 9). The provider never allocates guest memory: the
//! i686 DLL reserves two guest-visible regions at the probe, the dynamic pool (DYNAMIC buffers
//! mapped in place, com.rs DynMem) and the readback region (what Map of every other resource
//! returns), and this module carves them first fit. A dynamic region is a [Mapping] the executor
//! reads at its host address; dropping it (the recorder retires it after its fence) frees the range.

use std::sync::Mutex;

use crate::dynpool::{How, Pool, PoolBuf, WaitWhy, stats};
use crate::guest::{Fault, Guest};
use crate::recorder::{Mapping, Recorder};

/// A guest-visible region: guest addresses base..base + len, at host address host (equal to base
/// in the engine, where guest memory is host memory below 4 GiB).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub base: u32,
    pub len: u32,
    pub host: usize,
}

impl Region {
    /// The region at guest address base, at the same host address (the engine).
    pub fn guest(base: u32, len: u32) -> Region {
        Region {
            base,
            len,
            host: base as usize,
        }
    }

    pub fn contains(&self, addr: u32, len: u32) -> bool {
        addr >= self.base
            && u64::from(addr) + u64::from(len) <= u64::from(self.base) + u64::from(self.len)
    }
}

/// Guest access through the regions' host addresses, for an operation that runs with no calling
/// guest (a deferred context's Map replayed by ExecuteCommandList): only inside the regions.
pub struct Regions(pub [Region; 2]);

impl Regions {
    fn at(&self, addr: u32, len: usize, write: bool) -> Result<*mut u8, Fault> {
        let fault = Fault { addr, write };
        let n = u32::try_from(len).map_err(|_| fault)?;
        self.0
            .iter()
            .find(|r| r.len != 0 && r.contains(addr, n))
            .map(|r| (r.host + (addr - r.base) as usize) as *mut u8)
            .ok_or(fault)
    }
}

impl Guest for Regions {
    fn read(&self, src: u32, dst: &mut [u8]) -> Result<(), Fault> {
        let p = self.at(src, dst.len(), false)?;
        // SAFETY: inside an attached region, committed read/write memory (Xfer::attach's contract).
        unsafe { std::ptr::copy_nonoverlapping(p, dst.as_mut_ptr(), dst.len()) };
        Ok(())
    }

    fn write(&self, dst: u32, src: &[u8]) -> Result<(), Fault> {
        let p = self.at(dst, src.len(), true)?;
        // SAFETY: as in read.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), p, src.len()) };
        Ok(())
    }
}

struct Heap {
    region: Region,
    /// Devices attached to it (the probe hands every device of a process the same regions).
    refs: u32,
    /// Live [dyn_alloc] ranges: their [Mapping]s free after the GPU's fence, possibly after the
    /// last detach, so the heap stays until they are back (a device attached meanwhile shares it).
    mappings: u32,
    /// Free (offset, len) ranges, sorted by offset and coalesced.
    free: Vec<(u32, u32)>,
}

/// Every attached region of the process (one lock: frees come from whichever thread drops a
/// retired [Mapping]).
static HEAPS: Mutex<Vec<Heap>> = Mutex::new(Vec::new());

fn heaps() -> std::sync::MutexGuard<'static, Vec<Heap>> {
    HEAPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Registers region for one more device (true for an empty one, and for the same region again:
/// every device of a process shares its probe's regions and their allocator; false when it
/// overlaps a different one).
pub fn attach(region: Region) -> bool {
    if region.len == 0 {
        return true;
    }
    let mut h = heaps();
    if let Some(x) = h.iter_mut().find(|x| x.region == region) {
        x.refs += 1;
        return true;
    }
    let end = |r: &Region| u64::from(r.base) + u64::from(r.len);
    if h.iter()
        .any(|x| u64::from(x.region.base) < end(&region) && u64::from(region.base) < end(&x.region))
    {
        return false;
    }
    h.push(Heap {
        region,
        refs: 1,
        mappings: 0,
        free: vec![(0, region.len)],
    });
    true
}

/// One device that attached region is gone. The heap goes with the last one once no [Mapping]
/// into it is live; until then the late frees go back to it.
pub fn detach(region: Region) {
    if region.len == 0 {
        return;
    }
    let mut h = heaps();
    if let Some(i) = h.iter().position(|x| x.region == region && x.refs > 0) {
        h[i].refs -= 1;
        if h[i].refs == 0 && h[i].mappings == 0 {
            h.remove(i);
        }
    }
}

/// len bytes of the region at base, the host address aligned to align (a power of two; the guest
/// address too where guest memory is host memory, as in the engine). The executor reads a dynamic
/// range at its host address, which BufferMemory requires aligned.
pub fn alloc(base: u32, len: u32, align: u32) -> Option<u32> {
    take(base, len, align, false)
}

/// [alloc], counting a [dyn_alloc] range as a live mapping in the same hold of the lock.
fn take(base: u32, len: u32, align: u32, mapping: bool) -> Option<u32> {
    if len == 0 {
        return None;
    }
    let mut hs = heaps();
    let h = hs
        .iter_mut()
        .find(|x| x.region.base == base && x.refs > 0)?;
    let (rb, host) = (h.region.base, h.region.host);
    for i in 0..h.free.len() {
        let (off, n) = h.free[i];
        let Some(at) = host
            .checked_add(off as usize)
            .and_then(|a| a.checked_next_multiple_of(align as usize))
            .and_then(|a| u32::try_from(a - host).ok())
        else {
            continue;
        };
        let Some(end) = at.checked_add(len) else {
            continue;
        };
        if end > off + n {
            continue;
        }
        h.free.remove(i);
        if end < off + n {
            h.free.insert(i, (end, off + n - end));
        }
        if at > off {
            h.free.insert(i, (off, at - off));
        }
        h.mappings += u32::from(mapping);
        return Some(rb + at);
    }
    None
}

/// Gives back len bytes at guest address addr (ignored outside every attached region).
pub fn free(addr: u32, len: u32) {
    let mut hs = heaps();
    let Some(h) = hs.iter_mut().find(|x| x.region.contains(addr, len)) else {
        return;
    };
    let off = addr - h.region.base;
    let i = h.free.partition_point(|&(o, _)| o < off);
    let overlaps = (i > 0 && h.free[i - 1].0 + h.free[i - 1].1 > off)
        || h.free.get(i).is_some_and(|&(o, _)| o < off + len);
    debug_assert!(
        !overlaps,
        "free of {addr:#x}+{len:#x} overlaps a free range"
    );
    if overlaps {
        return;
    }
    h.free.insert(i, (off, len));
    if i + 1 < h.free.len() && h.free[i].0 + h.free[i].1 == h.free[i + 1].0 {
        h.free[i].1 += h.free[i + 1].1;
        h.free.remove(i + 1);
    }
    if i > 0 && h.free[i - 1].0 + h.free[i - 1].1 == h.free[i].0 {
        h.free[i - 1].1 += h.free[i].1;
        h.free.remove(i);
    }
}

/// Free bytes of the region at base (tests).
pub fn free_bytes(base: u32) -> u64 {
    heaps()
        .iter()
        .find(|x| x.region.base == base)
        .map_or(0, |h| h.free.iter().map(|&(_, n)| u64::from(n)).sum())
}

/// [Mapping]'s free for [dyn_alloc]'s ranges: the host address back to its guest range (the
/// heap's last live mapping after its last detach takes the heap with it).
unsafe fn free_mapping(p: *mut u8, len: usize) {
    let p = p as usize;
    let mut hs = heaps();
    let Some(i) = hs.iter().position(|h| {
        let r = h.region;
        p >= r.host && p - r.host < r.len as usize
    }) else {
        return;
    };
    let addr = hs[i].region.base + (p - hs[i].region.host) as u32;
    hs[i].mappings = hs[i].mappings.saturating_sub(1);
    if hs[i].refs == 0 && hs[i].mappings == 0 {
        hs.remove(i);
        return;
    }
    drop(hs);
    if let Ok(n) = u32::try_from(len) {
        free(addr, n);
    }
}

/// A zeroed range of len bytes of the dynamic pool region, aligned to the BufferMemory page, as a
/// [Mapping] at its host address (dropping it frees the range). None: the region is full.
pub fn dyn_alloc(region: Region, len: usize) -> Option<Mapping> {
    let n = u32::try_from(len).ok()?;
    let addr = take(region.base, n, crate::dynpool::PAGE as u32, true)?;
    let host = (region.host + (addr - region.base) as usize) as *mut u8;
    // SAFETY: Xfer::attach's contract: the region is committed read/write memory at region.host
    // for the life of the process; [addr, addr + n) lies inside it and is no one else's.
    unsafe {
        std::ptr::write_bytes(host, 0, len);
        Some(Mapping::from_raw(host, len, free_mapping))
    }
}

/// The guest address of host pointer p inside region (a dynamic buffer's mapped region).
pub fn guest_of(region: Region, p: *mut u8) -> Option<u32> {
    let off = (p as usize).checked_sub(region.host)?;
    (off < region.len as usize).then(|| region.base + off as u32)
}

/// Versions a dynamic buffer cycles through before a WRITE_DISCARD waits for the GPU.
pub const DYN_VERSIONS: usize = 8;
/// Smallest dynamic buffer mapped in place (com.rs DYN_MIN): smaller ones go inline at Unmap.
pub const DYN_MIN: u32 = 16 << 10;

/// A DYNAMIC buffer the app writes in place (com.rs DynMem): regions of the guest dynamic pool the
/// executor reads directly. WRITE_DISCARD moves to a region no queued GPU work reads; NO_OVERWRITE
/// keeps the current one. With VMMATE_D3D_DYNPOOL the regions come from the device's [Pool].
pub struct DynMem {
    id: u32,
    len: usize,
    versions: Vec<(Mapping, u64)>,
    cur: Option<usize>,
    sent: Option<usize>,
    pooled: Option<PoolBuf>,
    /// B5: the version a WRITE_DISCARD decided to wait for (index, fence, why), taken by the
    /// retried call so it maps the region the i686 front's wait would have.
    waiting: Option<(usize, u64, WaitWhy)>,
}

impl std::fmt::Debug for DynMem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynMem")
            .field("id", &self.id)
            .field("len", &self.len)
            .field("versions", &self.versions.len())
            .field("cur", &self.cur)
            .field("pooled", &self.pooled.is_some())
            .finish()
    }
}

/// Whether a wait for fence f is over: it completed, or the device was removed and it may never.
fn over(r: &mut Recorder, f: u64) -> bool {
    r.poll_completed(f) || r.gpu_removed()
}

impl DynMem {
    /// Buffer id of len bytes (a BufferMemory page multiple); its regions come from pool if given.
    pub fn new(id: u32, len: usize, pool: Option<&mut Pool>) -> DynMem {
        DynMem {
            id,
            len,
            versions: Vec::new(),
            cur: None,
            sent: None,
            pooled: pool.map(|p| PoolBuf::new(p, id, len)),
            waiting: None,
        }
    }

    /// Mapped in place at least once (the first map copies the buffer's contents).
    pub fn started(&self) -> bool {
        match &self.pooled {
            Some(pb) => pb.started(),
            None => self.cur.is_some(),
        }
    }

    /// Decide (B5): Err(fence) when a WRITE_DISCARD must wait for the GPU (every version busy at
    /// the cap). The fence is submitted first (poll_completed, as the i686 wait submits), so the
    /// wait stub's wait completes, and the version is remembered for the retry. The pooled path's
    /// budget wait (Pool::acquire) has no such query: it still blocks (a W4 gap).
    pub fn decide(&mut self, r: &mut Recorder, discard: bool) -> Result<(), u64> {
        let Some(cur) = self.cur else { return Ok(()) };
        if !discard || self.pooled.is_some() {
            return Ok(());
        }
        if let Some((_, f, _)) = self.waiting {
            return if over(r, f) { Ok(()) } else { Err(f) };
        }
        self.versions[cur].1 = r.work_fence();
        let done = r.completed_fence();
        if self.versions.len() < DYN_VERSIONS
            || (0..self.versions.len()).any(|i| i != cur && self.versions[i].1 <= done)
        {
            return Ok(());
        }
        let Some((i, f)) = (0..self.versions.len())
            .filter(|&i| i != cur)
            .map(|i| (i, self.versions[i].1))
            .min_by_key(|&(_, f)| f)
        else {
            return Ok(());
        };
        let why = if f > r.submitted_fence() {
            WaitWhy::Unsubmitted
        } else {
            WaitWhy::Submitted
        };
        self.waiting = Some((i, f, why));
        if over(r, f) { Ok(()) } else { Err(f) }
    }

    /// The region after the wait for region i's fence f: i itself, or a new one while the GPU may
    /// still read i (com.rs DynMem::map).
    fn waited(
        &mut self,
        r: &Recorder,
        i: usize,
        f: u64,
        why: WaitWhy,
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<(usize, How)> {
        if r.completed_fence() >= f
            || !crate::recorder::grow_after_timeout(r, self.versions.len(), self.len)
        {
            return Some((i, How::Wait(why)));
        }
        self.versions.push((alloc(self.len)?, 0));
        crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
        Some((self.versions.len() - 1, How::Grow))
    }

    /// The region to map (com.rs DynMem::map): discard picks one the GPU is done with; the first
    /// map gets one holding initial. Runs after [DynMem::decide].
    pub fn map(
        &mut self,
        r: &mut Recorder,
        pool: Option<&mut Pool>,
        discard: bool,
        initial: &[u8],
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<*mut u8> {
        let t0 = stats::on().then(std::time::Instant::now);
        let (id, len) = (self.id, self.len);
        let took = |how: How| {
            if let Some(t0) = t0 {
                stats::discard(id, len, how, t0.elapsed());
            }
        };
        if let Some(pb) = &mut self.pooled {
            let first = !pb.started();
            let (p, how) = pb.map(pool?, r, discard, initial, alloc)?;
            if let Some(how) = how
                && !first
            {
                took(how);
            }
            return Some(p);
        }
        let Some(cur) = self.cur else {
            let m = alloc(self.len)?;
            crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
            let n = initial.len().min(self.len);
            // SAFETY: a fresh mapping of len bytes; initial is ours.
            unsafe { std::ptr::copy_nonoverlapping(initial.as_ptr(), m.as_ptr(), n) };
            self.versions.push((m, 0));
            self.cur = Some(0);
            return Some(self.versions[0].0.as_ptr());
        };
        if !discard {
            return Some(self.versions[cur].0.as_ptr());
        }
        let (next, how) = match self.waiting.take() {
            Some((i, f, why)) => self.waited(r, i, f, why, alloc)?,
            None => {
                self.versions[cur].1 = r.work_fence();
                let done = r.completed_fence();
                match (0..self.versions.len()).find(|&i| i != cur && self.versions[i].1 <= done) {
                    Some(i) => (i, How::Reuse),
                    None if self.versions.len() < DYN_VERSIONS => {
                        self.versions.push((alloc(self.len)?, 0));
                        crate::retire2::add(crate::retire2::Kind::Dyn, self.len);
                        (self.versions.len() - 1, How::Grow)
                    }
                    None => {
                        // decide() did not run: com.rs's blocking wait
                        let (i, f) = (0..self.versions.len())
                            .filter(|&i| i != cur)
                            .map(|i| (i, self.versions[i].1))
                            .min_by_key(|&(_, f)| f)?;
                        r.wait_dyn_for(f, crate::bstats::col::FW_MAPDYN_NS);
                        self.waited(r, i, f, WaitWhy::Submitted, alloc)?
                    }
                }
            }
        };
        took(how);
        self.cur = Some(next);
        Some(self.versions[next].0.as_ptr())
    }

    /// After Unmap: tells the executor when the buffer moved to another region.
    pub fn unmap(&mut self, r: &mut Recorder, pool: Option<&mut Pool>) {
        if let Some(pb) = &mut self.pooled {
            if let Some(pool) = pool {
                pb.unmap(pool, r);
            }
            return;
        }
        if let Some(cur) = self.cur
            && self.sent != Some(cur)
        {
            r.buffer_memory(self.id, &self.versions[cur].0);
            self.sent = Some(cur);
        }
    }

    /// The buffer's destruction is recorded: its regions are freed once the GPU is done (com.rs
    /// DynMem's Drop).
    pub fn retire(&mut self, r: &mut Recorder, pool: Option<&mut Pool>) {
        for (m, _) in std::mem::take(&mut self.versions) {
            crate::retire2::sub(crate::retire2::Kind::Dyn, m.len());
            r.retire_memory(m);
        }
        self.cur = None;
        self.sent = None;
        if let (Some(pb), Some(pool)) = (&mut self.pooled, pool) {
            pb.retire(pool, r);
        }
    }

    /// The region mapped now (tests).
    #[cfg(test)]
    pub fn current(&self) -> Option<*mut u8> {
        self.cur.map(|c| self.versions[c].0.as_ptr())
    }
}
