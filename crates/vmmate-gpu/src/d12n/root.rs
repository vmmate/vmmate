//! Root records and the `VmmHeaps` record (plan §5.5, §13.2 M6).
//!
//! The root record (`[[buffer(0)]]`, vmmate-dxil `msl/root.rs`) lives in a scratch copy per
//! bind point (graphics, compute). Root-argument records patch the scratch copy; at the next draw
//! or dispatch a dirty record is written once into the allocator's data pages and bound with one
//! `setAddress`; unchanged root state writes and binds nothing. Root constants are 4-byte values,
//! root views a u64 Metal address, tables a u32 heap index in an 8-byte slot.
//!
//! `VmmHeaps` (`[[buffer(1)]]`) is 24 bytes per (resource heap, sampler heap) pair and is
//! written once per pair and heap version into the data pages, then reused (the cache lives with
//! the pages and is cleared when the allocator resets them). Static samplers need no binding: they
//! are `constexpr sampler`s in root mode (M6).

use std::collections::HashMap;

use super::reg::{Heap12, RootSig12, RootSlot};

/// GPU-visible memory an allocator hands out for records (Alloc12's 64 KiB data pages; plain
/// memory in tests). New pages join the device residency set in the Metal implementation.
pub(crate) trait DataPages {
    /// Copies `bytes` to memory aligned to `align` and returns its GPU address; None when the
    /// allocator cannot grow.
    fn write(&mut self, bytes: &[u8], align: u64) -> Option<u64>;
}

/// Why a root-argument record was refused (a malformed or mismatched list).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootFault {
    /// No root signature set yet.
    NoSig,
    /// The parameter index is past the signature, or of another kind.
    Param(u32),
    /// Root constants past the parameter's count.
    Range(u32),
}

/// The smallest record written: a shader that declares the root buffer always reads valid memory.
const MIN_RECORD: usize = 16;

/// One bind point's root record (see the module docs).
#[derive(Default)]
pub(crate) struct RootRec {
    sig: Option<u32>,
    params: Vec<RootSlot>,
    bytes: Vec<u8>,
    dirty: bool,
}

impl RootRec {
    /// `Set*RootSignature`: a different signature clears every root argument (D3D12 rule); the
    /// same one again keeps them.
    pub(crate) fn set_sig(&mut self, id: u32, sig: &RootSig12) {
        if self.sig == Some(id) {
            return;
        }
        self.sig = Some(id);
        self.params.clone_from(&sig.params);
        self.bytes.clear();
        self.bytes.resize((sig.len as usize).max(MIN_RECORD), 0);
        self.dirty = true;
    }

    pub(crate) fn sig(&self) -> Option<u32> {
        self.sig
    }

    /// Whether `sig` has the bound signature's layout (a PSO made with an equal root signature).
    pub(crate) fn matches(&self, sig: &RootSig12) -> bool {
        self.sig.is_some() && self.params == sig.params && self.bytes.len() >= sig.len as usize
    }

    fn slot(&self, param: u32) -> Result<RootSlot, RootFault> {
        if self.sig.is_none() {
            return Err(RootFault::NoSig);
        }
        self.params
            .get(param as usize)
            .copied()
            .ok_or(RootFault::Param(param))
    }

    fn put(&mut self, at: usize, value: &[u8], param: u32) -> Result<(), RootFault> {
        let dst = self
            .bytes
            .get_mut(at..at + value.len())
            .ok_or(RootFault::Range(param))?;
        if dst != value {
            dst.copy_from_slice(value);
            self.dirty = true;
        }
        Ok(())
    }

    /// `SetGraphicsRoot32BitConstants` / `…Constant`.
    pub(crate) fn consts(
        &mut self,
        param: u32,
        first: u32,
        values: &[u32],
    ) -> Result<(), RootFault> {
        let RootSlot::Consts { offset, num } = self.slot(param)? else {
            return Err(RootFault::Param(param));
        };
        let end = u64::from(first) + values.len() as u64;
        if end > u64::from(num) {
            return Err(RootFault::Range(param));
        }
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        self.put(offset as usize + first as usize * 4, &bytes, param)
    }

    /// A root CBV/SRV/UAV, already translated to a Metal address.
    pub(crate) fn view(&mut self, param: u32, addr: u64) -> Result<(), RootFault> {
        let RootSlot::View { offset } = self.slot(param)? else {
            return Err(RootFault::Param(param));
        };
        self.put(offset as usize, &addr.to_le_bytes(), param)
    }

    /// A descriptor table: the heap index of its first descriptor (u32 in an 8-byte slot).
    pub(crate) fn table(&mut self, param: u32, index: u32) -> Result<(), RootFault> {
        let RootSlot::Table { offset } = self.slot(param)? else {
            return Err(RootFault::Param(param));
        };
        self.put(offset as usize, &u64::from(index).to_le_bytes(), param)
    }

    /// Writes the record if it changed since the last flush: `Ok(Some(addr))` to bind,
    /// `Ok(None)` when nothing changed (or no signature is set), `Err(())` when out of pages.
    pub(crate) fn flush(&mut self, pages: &mut impl DataPages) -> Result<Option<u64>, ()> {
        if !self.dirty || self.sig.is_none() {
            return Ok(None);
        }
        let addr = pages.write(&self.bytes, 16).ok_or(())?;
        self.dirty = false;
        Ok(Some(addr))
    }

    /// The record's current bytes.
    #[cfg(test)]
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// One heap of a pair: (id, version, address, record count).
type HeapKey = (u32, u64, u64, u32);
type HeapsKey = (HeapKey, HeapKey);

/// An allocator's data pages and the records cached in them.
pub(crate) struct RecordPages<P: DataPages> {
    pub(crate) pages: P,
    heaps: HashMap<HeapsKey, u64>,
}

impl<P: DataPages> RecordPages<P> {
    pub(crate) fn new(pages: P) -> Self {
        RecordPages {
            pages,
            heaps: HashMap::new(),
        }
    }

    /// The `VmmHeaps` record for a heap pair (None heaps point at the zeroed dummy with one null
    /// record), written on first use of the pair and version. None when out of pages.
    pub(crate) fn heaps_record(
        &mut self,
        res: Option<(u32, &Heap12)>,
        smp: Option<(u32, &Heap12)>,
        dummy: u64,
    ) -> Option<u64> {
        let one = |h: Option<(u32, &Heap12)>| {
            h.map_or((0, 0, 0, 0), |(id, h)| (id, h.version, h.addr, h.count))
        };
        let key = (one(res), one(smp));
        if let Some(&addr) = self.heaps.get(&key) {
            return Some(addr);
        }
        let (ra, rc) = res.map_or((dummy, 1), |(_, h)| (h.addr, h.count.max(1)));
        let (sa, sc) = smp.map_or((dummy, 1), |(_, h)| (h.addr, h.count.max(1)));
        let mut rec = [0u8; 24];
        rec[0..8].copy_from_slice(&ra.to_le_bytes());
        rec[8..16].copy_from_slice(&sa.to_le_bytes());
        rec[16..20].copy_from_slice(&rc.to_le_bytes());
        rec[20..24].copy_from_slice(&sc.to_le_bytes());
        let addr = self.pages.write(&rec, 8)?;
        self.heaps.insert(key, addr);
        Some(addr)
    }

    /// The allocator reset its pages: cached records are gone.
    pub(crate) fn reset(&mut self) {
        self.heaps.clear();
    }
}

/// Plain-memory data pages for tests: 64 KiB pages at fake GPU addresses.
#[cfg(test)]
pub(crate) struct VecPages {
    pub base: u64,
    pub pages: Vec<Vec<u8>>,
    /// Pages the allocator may grow to (None = unbounded).
    pub max_pages: Option<usize>,
    pub writes: usize,
}

#[cfg(test)]
impl VecPages {
    pub(crate) const PAGE: usize = 64 << 10;

    pub(crate) fn new(base: u64) -> Self {
        VecPages {
            base,
            pages: Vec::new(),
            max_pages: None,
            writes: 0,
        }
    }

    /// `len` bytes at GPU address `addr`.
    pub(crate) fn read(&self, addr: u64, len: usize) -> &[u8] {
        let rel = (addr - self.base) as usize;
        let (page, off) = (rel / Self::PAGE, rel % Self::PAGE);
        &self.pages[page][off..off + len]
    }
}

#[cfg(test)]
impl DataPages for VecPages {
    fn write(&mut self, bytes: &[u8], align: u64) -> Option<u64> {
        assert!(bytes.len() <= Self::PAGE);
        let align = align.max(1) as usize;
        let fits = |p: &Vec<u8>| p.len().next_multiple_of(align) + bytes.len() <= Self::PAGE;
        if !self.pages.last().is_some_and(fits) {
            if self.max_pages.is_some_and(|m| self.pages.len() >= m) {
                return None;
            }
            self.pages.push(Vec::with_capacity(Self::PAGE));
        }
        let idx = self.pages.len() - 1;
        let page = &mut self.pages[idx];
        let off = page.len().next_multiple_of(align);
        page.resize(off, 0);
        page.extend_from_slice(bytes);
        self.writes += 1;
        Some(self.base + (idx * Self::PAGE + off) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig() -> RootSig12 {
        RootSig12 {
            len: 32,
            params: vec![
                RootSlot::Consts { offset: 0, num: 3 },
                RootSlot::View { offset: 16 },
                RootSlot::Table { offset: 24 },
            ],
        }
    }

    #[test]
    fn patch_and_write_only_when_dirty() {
        let mut pages = VecPages::new(0x1_0000_0000);
        let mut r = RootRec::default();
        assert_eq!(r.consts(0, 0, &[1]), Err(RootFault::NoSig));
        assert_eq!(
            r.flush(&mut pages),
            Ok(None),
            "no signature: nothing to bind"
        );
        r.set_sig(5, &sig());
        r.consts(0, 1, &[0xaabb_ccdd, 7]).unwrap();
        r.view(1, 0x1234_5678_9abc).unwrap();
        r.table(2, 42).unwrap();
        let a = r.flush(&mut pages).unwrap().unwrap();
        let rec = pages.read(a, 32).to_vec();
        assert_eq!(&rec[0..4], &[0; 4]);
        assert_eq!(&rec[4..8], &0xaabb_ccddu32.to_le_bytes());
        assert_eq!(&rec[8..12], &7u32.to_le_bytes());
        assert_eq!(&rec[16..24], &0x1234_5678_9abcu64.to_le_bytes());
        assert_eq!(&rec[24..32], &42u64.to_le_bytes());
        assert_eq!(r.flush(&mut pages), Ok(None), "clean: no write");
        r.table(2, 42).unwrap();
        assert_eq!(r.flush(&mut pages), Ok(None), "same value: still clean");
        r.consts(0, 0, &[9]).unwrap();
        let b = r.flush(&mut pages).unwrap().unwrap();
        assert_ne!(
            a, b,
            "a changed record goes to new memory (the GPU may still read the old one)"
        );
        assert_eq!(
            &pages.read(b, 32)[16..24],
            &0x1234_5678_9abcu64.to_le_bytes(),
            "the previous record is copied"
        );
        assert_eq!(pages.writes, 2);
    }

    #[test]
    fn faults_never_panic() {
        let mut r = RootRec::default();
        r.set_sig(1, &sig());
        assert_eq!(r.consts(0, 2, &[1, 2]), Err(RootFault::Range(0)));
        assert_eq!(r.consts(0, u32::MAX, &[1]), Err(RootFault::Range(0)));
        assert_eq!(r.view(0, 1), Err(RootFault::Param(0)));
        assert_eq!(r.table(9, 1), Err(RootFault::Param(9)));
        // A signature whose offsets run past its length is refused, not indexed out of bounds.
        r.set_sig(
            2,
            &RootSig12 {
                len: 8,
                params: vec![RootSlot::View { offset: 4096 }],
            },
        );
        assert_eq!(r.view(0, 1), Err(RootFault::Range(0)));
    }

    #[test]
    fn same_sig_keeps_args_new_sig_clears() {
        let mut pages = VecPages::new(0);
        let mut r = RootRec::default();
        r.set_sig(1, &sig());
        r.table(2, 3).unwrap();
        r.flush(&mut pages).unwrap();
        r.set_sig(1, &sig());
        assert_eq!(r.flush(&mut pages), Ok(None));
        assert_eq!(&r.bytes()[24..32], &3u64.to_le_bytes());
        r.set_sig(2, &sig());
        assert_eq!(&r.bytes()[24..32], &[0; 8]);
        assert!(r.flush(&mut pages).unwrap().is_some());
    }

    #[test]
    fn heaps_record_cached_per_pair_and_version() {
        let mut rp = RecordPages::new(VecPages::new(0x100));
        let h = Heap12 {
            addr: 0xa000,
            count: 100,
            version: 1,
            mirrored: true,
        };
        let s = Heap12 {
            addr: 0xb000,
            count: 0,
            version: 1,
            mirrored: true,
        };
        let a = rp
            .heaps_record(Some((3, &h)), Some((4, &s)), 0xd00)
            .unwrap();
        assert_eq!(
            rp.heaps_record(Some((3, &h)), Some((4, &s)), 0xd00),
            Some(a)
        );
        let rec = rp.pages.read(a, 24).to_vec();
        assert_eq!(&rec[0..8], &0xa000u64.to_le_bytes());
        assert_eq!(&rec[8..16], &0xb000u64.to_le_bytes());
        assert_eq!(&rec[16..20], &100u32.to_le_bytes());
        assert_eq!(
            &rec[20..24],
            &1u32.to_le_bytes(),
            "every heap has at least one record"
        );
        let h2 = Heap12 { version: 2, ..h };
        assert_ne!(
            rp.heaps_record(Some((3, &h2)), Some((4, &s)), 0xd00),
            Some(a)
        );
        let none = rp.heaps_record(None, None, 0xd00).unwrap();
        assert_eq!(&rp.pages.read(none, 24)[0..8], &0xd00u64.to_le_bytes());
        rp.reset();
        assert_ne!(
            rp.heaps_record(Some((3, &h)), Some((4, &s)), 0xd00),
            Some(a)
        );
    }

    #[test]
    fn out_of_pages() {
        let mut pages = VecPages::new(0);
        pages.max_pages = Some(0);
        let mut r = RootRec::default();
        r.set_sig(1, &sig());
        assert_eq!(r.flush(&mut pages), Err(()));
    }
}
