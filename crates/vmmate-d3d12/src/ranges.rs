//! Address ranges to objects: GPU virtual addresses to resources and descriptor handles to
//! heaps. A D3D12 app hands back raw numbers (a VBV's `BufferLocation`, a table's GPU handle, a
//! CPU descriptor handle plus an offset), which are looked up here and never dereferenced.

use std::collections::BTreeMap;

/// Disjoint `[start, start + len)` ranges, each owned by a `K`.
#[derive(Debug, Clone)]
pub struct RangeMap<K> {
    map: BTreeMap<u64, (u64, K)>,
}

impl<K> Default for RangeMap<K> {
    fn default() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }
}

impl<K: Clone> RangeMap<K> {
    /// Adds a range (false when it is empty or overlaps one already there).
    pub fn insert(&mut self, start: u64, len: u64, key: K) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if len == 0 {
            return false;
        }
        if let Some((&s, &(l, _))) = self.map.range(..end).next_back()
            && s + l > start
        {
            return false;
        }
        self.map.insert(start, (len, key));
        true
    }

    pub fn remove(&mut self, start: u64) -> Option<K> {
        self.map.remove(&start).map(|(_, k)| k)
    }

    /// The owner of `addr` and the offset into its range.
    pub fn lookup(&self, addr: u64) -> Option<(&K, u64)> {
        let (&s, (l, k)) = self.map.range(..=addr).next_back()?;
        (addr - s < *l).then_some((k, addr - s))
    }

    /// The range starting at `start`: (length, owner).
    pub fn get(&self, start: u64) -> Option<(u64, &K)> {
        self.map.get(&start).map(|(l, k)| (*l, k))
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// (start, length, owner) by address.
    pub fn iter(&self) -> impl Iterator<Item = (u64, u64, &K)> + '_ {
        self.map.iter().map(|(&s, (l, k))| (s, *l, k))
    }
}

/// A bump allocator of GPU virtual addresses with reuse of freed ranges' space never needed:
/// 2^47 bytes of address space at 64 KiB granularity outlast any process.
#[derive(Debug, Clone)]
pub struct VaSpace<K> {
    next: u64,
    pub ranges: RangeMap<K>,
}

/// D3D12's resource placement alignment (64 KiB); VAs start above 4 GiB so a truncated
/// 32-bit VA never aliases a real one.
pub const VA_ALIGN: u64 = 64 << 10;
pub const VA_BASE: u64 = 1 << 32;

impl<K: Clone> Default for VaSpace<K> {
    fn default() -> Self {
        Self {
            next: VA_BASE,
            ranges: RangeMap::default(),
        }
    }
}

impl<K: Clone> VaSpace<K> {
    /// A new range of `len` bytes (at least 1) owned by `key`; its base address.
    pub fn alloc(&mut self, len: u64, key: K) -> Option<u64> {
        let len = len.max(1);
        let base = self.next;
        let span = len.checked_add(VA_ALIGN - 1)? & !(VA_ALIGN - 1);
        self.next = base.checked_add(span)?;
        self.ranges.insert(base, len, key).then_some(base)
    }

    pub fn free(&mut self, base: u64) -> Option<K> {
        self.ranges.remove(base)
    }

    pub fn lookup(&self, va: u64) -> Option<(&K, u64)> {
        self.ranges.lookup(va)
    }
}

/// The columns `[off, off + n)` of a buffer `width` bytes wide as a D3D11 box's left and
/// right: None when the range is empty, leaves the buffer or does not fit 32 bits (D3D11 boxes
/// are 32-bit; buffers and offsets of 4 GiB or more are refused here, not truncated).
pub fn buffer_box(off: u64, n: u64, width: u64) -> Option<(u32, u32)> {
    let end = off.checked_add(n)?;
    if n == 0 || end > width {
        return None;
    }
    Some((u32::try_from(off).ok()?, u32::try_from(end).ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        let mut m = RangeMap::default();
        assert!(m.insert(100, 10, 'a'));
        assert!(m.insert(110, 5, 'b'));
        assert!(!m.insert(105, 2, 'c'));
        assert!(!m.insert(90, 11, 'c'));
        assert!(!m.insert(0, 0, 'c'));
        assert_eq!(m.lookup(109), Some((&'a', 9)));
        assert_eq!(m.lookup(110), Some((&'b', 0)));
        assert_eq!(m.lookup(115), None);
        assert_eq!(m.lookup(99), None);
        assert_eq!(m.remove(100), Some('a'));
        assert_eq!(m.lookup(100), None);
    }

    #[test]
    fn va_space() {
        let mut v = VaSpace::default();
        let a = v.alloc(100, 1u32).unwrap();
        let b = v.alloc(VA_ALIGN + 1, 2).unwrap();
        let c = v.alloc(0, 3).unwrap();
        assert_eq!(a, VA_BASE);
        assert_eq!(b, VA_BASE + VA_ALIGN);
        assert_eq!(c, VA_BASE + 3 * VA_ALIGN);
        assert_eq!(v.lookup(a + 99), Some((&1, 99)));
        assert_eq!(v.lookup(a + 100), None);
        assert_eq!(v.lookup(b + VA_ALIGN), Some((&2, VA_ALIGN)));
        assert_eq!(v.free(b), Some(2));
        assert_eq!(v.lookup(b), None);
    }

    #[test]
    fn buffer_boxes_never_truncate() {
        assert_eq!(buffer_box(16, 32, 64), Some((16, 48)));
        assert_eq!(buffer_box(0, 64, 64), Some((0, 64)));
        assert_eq!(buffer_box(0, 0, 64), None);
        assert_eq!(buffer_box(48, 32, 64), None);
        assert_eq!(buffer_box(u64::MAX, 2, u64::MAX), None);
        // 4 GiB and past: refused, never wrapped to a small offset
        let w = 8u64 << 30;
        assert_eq!(buffer_box(1 << 32, 16, w), None);
        assert_eq!(buffer_box((1 << 32) - 8, 16, w), None);
        assert_eq!(buffer_box((1 << 32) - 16, 16, w), None);
        assert_eq!(
            buffer_box((1 << 32) - 17, 16, w),
            Some((u32::MAX - 16, u32::MAX))
        );
    }
}
