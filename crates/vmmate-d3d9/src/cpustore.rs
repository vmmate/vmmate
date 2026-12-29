//! The CPU copy of a D3D9 texture or surface: every subresource in one allocation, faces
//! then levels in order with no gap between levels and each face starting on 16 bytes,
//! as D3D9 lays out lockable textures
//! (a level's LockRect pointer follows the previous level's last row; apps derive level
//! pointers from level 0; d3d9-tables-o.md OM-2).
//!
//! The allocation is made (zeroed) on the first access to any subresource; `release` gives
//! it back (d3d9-tables-o.md OM-5).

/// Alignment of each face (array layer) in the allocation.
pub const FACE_ALIGN: usize = 16;

/// The app's own memory a store adopts ([`CpuStore::adopt`], D3D9Ex system-memory resources
/// on app memory). The app may write it at any time, so the owner (the face) keeps it as a
/// pointer and builds a slice only for the duration of each access.
pub trait AppMemory: Send + std::fmt::Debug {
    fn bytes(&self) -> &[u8];
    fn bytes_mut(&mut self) -> &mut [u8];
}

/// Where a store's own allocation comes from (D9N W1): `len` zeroed bytes, or None (out of
/// memory). Unset: the heap. The native provider installs its guest arena, so lock pointers are
/// guest addresses below 4 GiB; the memory goes back when the box drops.
pub static STORE_ALLOC: std::sync::OnceLock<StoreAlloc> = std::sync::OnceLock::new();

/// [STORE_ALLOC]'s allocator.
pub type StoreAlloc = fn(usize) -> Option<Box<dyn AppMemory>>;

#[derive(Debug)]
enum Buf {
    Heap(Box<[u8]>),
    Alloc(Box<dyn AppMemory>),
}

impl Buf {
    fn zeroed(len: usize) -> Option<Buf> {
        match STORE_ALLOC.get() {
            Some(f) if len > 0 => f(len).filter(|m| m.bytes().len() == len).map(Buf::Alloc),
            _ => Some(Buf::Heap(vec![0u8; len].into_boxed_slice())),
        }
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Buf::Heap(b) => b,
            Buf::Alloc(m) => m.bytes(),
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        match self {
            Buf::Heap(b) => b,
            Buf::Alloc(m) => m.bytes_mut(),
        }
    }
}

/// A Direct3D 9 buffer's CPU copy (D9N W3a): len zeroed bytes from [STORE_ALLOC] (the heap when
/// unset), as a slice that never moves, so a Lock pointer into it stays valid.
#[derive(Debug)]
pub struct CpuBytes(Buf);

impl CpuBytes {
    /// None: out of memory.
    pub fn zeroed(len: usize) -> Option<CpuBytes> {
        Buf::zeroed(len).map(CpuBytes)
    }

    /// No bytes (an in-place buffer keeps its contents elsewhere).
    pub fn empty() -> CpuBytes {
        CpuBytes(Buf::Heap(Box::default()))
    }
}

impl std::ops::Deref for CpuBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        self.0.bytes()
    }
}

impl std::ops::DerefMut for CpuBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.0.bytes_mut()
    }
}

/// Subresource contents of one image.
#[derive(Debug, Default)]
pub struct CpuStore {
    offsets: Vec<usize>,
    sizes: Vec<usize>,
    total: usize,
    buf: Option<Buf>,
    /// The app's own memory in place of `buf` ([`CpuStore::adopt`]): never zeroed, never
    /// released.
    app: Option<Box<dyn AppMemory>>,
    /// The subresource's CPU contents are current (accessed and not released since).
    present: Vec<bool>,
    /// The subresource was handed to the GPU at least once (`release`).
    filled: Vec<bool>,
}

impl CpuStore {
    /// A store for subresources of `sizes` bytes (index = face * levels + level).
    pub fn new(sizes: Vec<usize>, levels: usize) -> CpuStore {
        let mut offsets = Vec::with_capacity(sizes.len());
        let mut total = 0usize;
        for (i, &s) in sizes.iter().enumerate() {
            if i > 0 && levels > 0 && i % levels == 0 {
                total = total.next_multiple_of(FACE_ALIGN);
            }
            offsets.push(total);
            total = total.saturating_add(s);
        }
        let n = sizes.len();
        CpuStore {
            offsets,
            sizes,
            total,
            buf: None,
            app: None,
            present: vec![false; n],
            filled: vec![false; n],
        }
    }

    pub fn len(&self) -> usize {
        self.sizes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    /// The store is the application's memory ([`CpuStore::adopt`]).
    pub fn is_app_memory(&self) -> bool {
        self.app.is_some()
    }

    /// The allocation exists.
    pub fn is_allocated(&self) -> bool {
        self.buf.is_some() || self.app.is_some()
    }

    /// Bytes of the whole store (every subresource, face alignment included).
    pub fn byte_len(&self) -> usize {
        self.total
    }

    /// D3D9Ex system-memory resources on the app's memory (`pSharedHandle`, one
    /// subresource): `mem` holds the contents from now on, as they are (not zeroed), and
    /// lock pointers point into it. The store must not be touched after the resource's final
    /// Release (the app may free the memory then). False (nothing changes) when the store has several
    /// subresources or `mem` is not exactly its size.
    pub fn adopt(&mut self, mem: Box<dyn AppMemory>) -> bool {
        if self.sizes.len() != 1 || mem.bytes().len() != self.total {
            return false;
        }
        self.buf = None;
        self.app = Some(mem);
        self.present.fill(true);
        true
    }

    fn bytes(&self) -> Option<&[u8]> {
        match &self.app {
            Some(a) => Some(a.bytes()),
            None => self.buf.as_ref().map(Buf::bytes),
        }
    }

    fn bytes_mut(&mut self) -> Option<&mut [u8]> {
        match &mut self.app {
            Some(a) => Some(a.bytes_mut()),
            None => self.buf.as_mut().map(Buf::bytes_mut),
        }
    }

    /// The allocation's base (None until the first access): lock pointers derive from it,
    /// since apps write later levels through level 0's pointer.
    pub fn base_ptr(&mut self) -> Option<*mut u8> {
        self.bytes_mut().map(|b| b.as_mut_ptr())
    }

    /// Byte offset of `sub` from the start of the allocation.
    pub fn offset(&self, sub: usize) -> Option<usize> {
        self.offsets.get(sub).copied()
    }

    /// The current contents of `sub` (None: not accessed, or released to the GPU).
    pub fn get(&self, sub: usize) -> Option<&[u8]> {
        if !*self.present.get(sub)? {
            return None;
        }
        let (o, n) = (self.offsets[sub], self.sizes[sub]);
        self.bytes().and_then(|b| b.get(o..o + n))
    }

    /// The contents of `sub`, allocating the store (zeroed) on first use. The second
    /// value is true when `sub` was not current before (zeros, or stale after a release:
    /// the caller reads it back when the GPU copy is newer).
    pub fn get_mut(&mut self, sub: usize) -> Option<(&mut [u8], bool)> {
        let fresh = !*self.present.get(sub)?;
        if self.buf.is_none() && self.app.is_none() {
            self.buf = Some(Buf::zeroed(self.total)?);
        }
        self.present[sub] = true;
        let (o, n) = (self.offsets[sub], self.sizes[sub]);
        let b = self.bytes_mut()?.get_mut(o..o + n)?;
        Some((b, fresh))
    }

    /// Replaces the contents of `sub` (`data` must be its size).
    pub fn put(&mut self, sub: usize, data: &[u8]) -> bool {
        if self.sizes.get(sub) != Some(&data.len()) {
            return false;
        }
        match self.get_mut(sub) {
            Some((b, _)) => {
                b.copy_from_slice(data);
                true
            }
            None => false,
        }
    }

    /// `sub` was handed to the GPU at least once ([`CpuStore::release`]).
    pub fn handed_over(&self, sub: usize) -> bool {
        self.filled.get(sub).copied().unwrap_or(false)
    }

    /// `sub` was handed to the GPU, which now holds its contents. The allocation goes
    /// when no subresource is current and every one `required` names was filled (an
    /// autogen texture's generated levels never are: they are not required).
    pub fn release(&mut self, sub: usize, required: impl Fn(usize) -> bool) {
        // the app's memory stays the contents
        if self.app.is_some() {
            return;
        }
        let Some(p) = self.present.get_mut(sub) else {
            return;
        };
        *p = false;
        self.filled[sub] = true;
        let all_filled = (0..self.filled.len())
            .filter(|&i| required(i))
            .all(|i| self.filled[i]);
        if all_filled && !self.present.iter().any(|&p| p) {
            self.buf = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SERVED: AtomicUsize = AtomicUsize::new(0);

    std::thread_local! {
        /// Set only around the refusal case, so the process-wide hook refuses on that test's
        /// thread alone (every other test in the binary gets zeroed test memory from it).
        static REFUSE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    #[derive(Debug)]
    struct Mem(Vec<u8>);

    impl AppMemory for Mem {
        fn bytes(&self) -> &[u8] {
            &self.0
        }
        fn bytes_mut(&mut self) -> &mut [u8] {
            &mut self.0
        }
    }

    fn test_alloc(len: usize) -> Option<Box<dyn AppMemory>> {
        if REFUSE.with(|r| r.get()) {
            return None;
        }
        SERVED.fetch_add(1, Ordering::Relaxed);
        Some(Box::new(Mem(vec![0; len])))
    }

    /// D9N W1: with an allocator installed the store's memory comes from it, zeroed; a refusal
    /// leaves the store unallocated and the access fails instead of aborting.
    #[test]
    fn an_installed_allocator_serves_the_store() {
        let _ = STORE_ALLOC.set(test_alloc);
        let before = SERVED.load(Ordering::Relaxed);
        let mut s = CpuStore::new(vec![64, 16], 2);
        let (b, fresh) = s.get_mut(1).unwrap();
        assert!(fresh && b.iter().all(|&x| x == 0) && b.len() == 16);
        b[0] = 5;
        assert_eq!(s.get(1).unwrap()[0], 5);
        assert!(SERVED.load(Ordering::Relaxed) > before);
        REFUSE.with(|r| r.set(true));
        let mut f = CpuStore::new(vec![7777], 1);
        assert!(f.get_mut(0).is_none());
        assert!(!f.is_allocated());
        assert!(!f.put(0, &[0; 7777]));
        REFUSE.with(|r| r.set(false));
    }

    #[test]
    fn subresources_are_contiguous() {
        // 257x257 A8R8G8B8 chain: pitch 1028, rows 257 >> level
        let sizes: Vec<usize> = (0..9)
            .map(|l| 1028usize.div_ceil(1 << l).next_multiple_of(4) * (257 >> l))
            .collect();
        let mut s = CpuStore::new(sizes.clone(), sizes.len());
        let base = s.get_mut(0).unwrap().0.as_ptr() as usize;
        let mut off = 0;
        for (l, n) in sizes.iter().enumerate() {
            let p = s.get_mut(l).unwrap().0.as_ptr() as usize;
            assert_eq!(p - base, off, "level {l}");
            off += n;
        }
        assert_eq!(s.offset(3), Some(sizes[..3].iter().sum()));
    }

    /// Cube faces start on 16 bytes (d3d9-tables-o.md OM-3: a 257 chain ends with a
    /// 4-byte 1x1 level).
    #[test]
    fn faces_are_aligned() {
        let s = CpuStore::new(vec![12, 4, 12, 4], 2);
        assert_eq!(
            (0..4).map(|i| s.offset(i).unwrap()).collect::<Vec<_>>(),
            [0, 12, 16, 28]
        );
    }

    #[test]
    fn released_once_all_filled() {
        let mut s = CpuStore::new(vec![16, 4, 1], 3);
        assert!(s.get(0).is_none());
        let (b, fresh) = s.get_mut(0).unwrap();
        assert!(fresh);
        b[0] = 7;
        assert_eq!(s.get(0).unwrap()[0], 7);
        let (_, fresh) = s.get_mut(0).unwrap();
        assert!(!fresh);
        s.release(0, |_| true);
        // levels 1 and 2 not filled yet: the allocation stays (stable pointers)
        assert!(s.is_allocated());
        assert!(s.get(0).is_none());
        s.get_mut(1).unwrap();
        s.release(1, |_| true);
        assert!(s.is_allocated());
        s.get_mut(2).unwrap();
        s.release(2, |_| true);
        assert!(!s.is_allocated());
        // a later access allocates again
        let (b, fresh) = s.get_mut(1).unwrap();
        assert!(fresh && b.iter().all(|&x| x == 0));
    }

    #[test]
    fn not_required_levels_do_not_hold_the_copy() {
        // an autogen texture: only level 0 is the app's
        let mut s = CpuStore::new(vec![64, 16, 4], 3);
        s.get_mut(0).unwrap();
        s.release(0, |i| i == 0);
        assert!(!s.is_allocated());
    }

    #[test]
    fn adopted_app_memory_is_the_contents() {
        #[derive(Debug)]
        struct Mem(Box<[u8]>);
        impl AppMemory for Mem {
            fn bytes(&self) -> &[u8] {
                &self.0
            }
            fn bytes_mut(&mut self) -> &mut [u8] {
                &mut self.0
            }
        }
        let mem = |n: usize, v: u8| Box::new(Mem(vec![v; n].into_boxed_slice()));
        // several subresources, or a size that is not the store's: refused
        assert!(!CpuStore::new(vec![16, 4], 2).adopt(mem(20, 0)));
        let mut s = CpuStore::new(vec![16], 1);
        assert!(!s.adopt(mem(15, 0)));
        assert!(!s.is_allocated());
        let app = mem(16, 9);
        let base = app.0.as_ptr() as usize;
        assert!(s.adopt(app));
        assert_eq!(s.byte_len(), 16);
        // current at once, not zeroed, the lock pointer is the app's
        assert_eq!(s.get(0), Some(&[9u8; 16][..]));
        assert_eq!(s.base_ptr().map(|p| p as usize), Some(base));
        let (b, fresh) = s.get_mut(0).unwrap();
        assert!(!fresh);
        b[3] = 1;
        // a release (an upload) keeps it
        s.release(0, |_| true);
        assert!(s.is_allocated());
        assert_eq!(s.get(0).unwrap()[3], 1);
        assert!(s.put(0, &[7; 16]));
        assert_eq!(s.get(0), Some(&[7u8; 16][..]));
        assert_eq!(s.base_ptr().map(|p| p as usize), Some(base));
    }

    #[test]
    fn put_checks_the_size() {
        let mut s = CpuStore::new(vec![4, 2], 2);
        assert!(!s.put(0, &[1, 2]));
        assert!(s.put(1, &[1, 2]));
        assert_eq!(s.get(1), Some(&[1u8, 2][..]));
        assert!(s.is_allocated());
        assert!(s.get(0).is_none(), "level 0 was never written");
    }
}
