//! D3D12 GPU VA → (buffer, offset) (plan §5.4 "VA map", §13.2 M2, §13.1 H4, L4, L6).
//!
//! Placements may overlap: placed resources alias inside one heap. A lookup returns the newest
//! live placement covering the address. The map keeps disjoint segments, each with the stack of
//! placements covering it (oldest first), so a lookup is one `BTreeMap` search and an insert or
//! removal touches only the segments its range covers. Committed buffers have disjoint VAs (the
//! front's VA allocator), so in practice a segment holds one placement.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// Placements one address may have stacked (aliases of aliases); an insert past it is refused.
pub(crate) const MAX_LAYERS: usize = 64;

/// One placement of a key's range.
struct Layer<T> {
    key: u32,
    seq: u64,
    start: u64,
    target: Arc<T>,
    offset: u64,
}

impl<T> Clone for Layer<T> {
    fn clone(&self) -> Self {
        Layer {
            key: self.key,
            seq: self.seq,
            start: self.start,
            target: self.target.clone(),
            offset: self.offset,
        }
    }
}

struct Seg<T> {
    end: u64,
    /// Placements covering the segment, oldest first.
    layers: Vec<Layer<T>>,
}

#[derive(Clone, Copy)]
struct Placement {
    start: u64,
    end: u64,
    seq: u64,
}

/// See the module docs. Keys are executor buffer ids: one placement per buffer.
pub(crate) struct VaMap<T> {
    segs: BTreeMap<u64, Seg<T>>,
    keys: HashMap<u32, Placement>,
    seq: u64,
}

impl<T> Default for VaMap<T> {
    fn default() -> Self {
        VaMap {
            segs: BTreeMap::new(),
            keys: HashMap::new(),
            seq: 0,
        }
    }
}

impl<T> VaMap<T> {
    /// Places `key` at `[start, start + len)`, reading `target` from `offset`; replaces the key's
    /// earlier placement and becomes the newest. False (and no change) for an empty or wrapping range.
    pub(crate) fn insert(
        &mut self,
        key: u32,
        start: u64,
        len: u64,
        target: Arc<T>,
        offset: u64,
    ) -> bool {
        let Some(end) = start.checked_add(len) else {
            return false;
        };
        if len == 0 || self.too_deep(key, start, end) {
            return false;
        }
        self.remove(key);
        self.seq += 1;
        let layer = Layer {
            key,
            seq: self.seq,
            start,
            target,
            offset,
        };
        self.split_at(start);
        self.split_at(end);
        let mut gaps = Vec::new();
        let mut cur = start;
        for (&s, seg) in self.segs.range_mut(start..end) {
            if s > cur {
                gaps.push((cur, s));
            }
            seg.layers.push(layer.clone());
            cur = seg.end;
        }
        if cur < end {
            gaps.push((cur, end));
        }
        for (a, b) in gaps {
            self.segs.insert(
                a,
                Seg {
                    end: b,
                    layers: vec![layer.clone()],
                },
            );
        }
        self.keys.insert(
            key,
            Placement {
                start,
                end,
                seq: self.seq,
            },
        );
        true
    }

    /// Removes `key`'s placement if it still reads `target` (a re-created key keeps its new one).
    pub(crate) fn remove_target(&mut self, key: u32, target: &Arc<T>) -> bool {
        let Some(p) = self.keys.get(&key).copied() else {
            return false;
        };
        let same = self
            .segs
            .range(p.start..p.end)
            .flat_map(|(_, s)| &s.layers)
            .any(|l| l.key == key && Arc::ptr_eq(&l.target, target));
        same && self.remove(key).is_some()
    }

    /// Removes `key`'s placement; the placements under it show through again. Returns the
    /// target it read (None: `key` had no placement).
    pub(crate) fn remove(&mut self, key: u32) -> Option<Arc<T>> {
        let p = self.keys.remove(&key)?;
        let mut empty = Vec::new();
        let mut target = None;
        for (&s, seg) in self.segs.range_mut(p.start..p.end) {
            seg.layers.retain(|l| {
                let mine = l.key == key && l.seq == p.seq;
                if mine && target.is_none() {
                    target = Some(l.target.clone());
                }
                !mine
            });
            if seg.layers.is_empty() {
                empty.push(s);
            }
        }
        for s in empty {
            self.segs.remove(&s);
        }
        self.merge(p.start, p.end);
        target
    }

    /// Points `key`'s placement at a new target (a `BufferMemory` switch, H4), keeping its age,
    /// if it still reads `from` (an earlier incarnation's placement is left for its reap).
    pub(crate) fn retarget(&mut self, key: u32, from: &Arc<T>, target: Arc<T>) -> bool {
        let Some(p) = self.keys.get(&key).copied() else {
            return false;
        };
        let mut hit = false;
        for (_, seg) in self.segs.range_mut(p.start..p.end) {
            for l in seg
                .layers
                .iter_mut()
                .filter(|l| l.key == key && l.seq == p.seq && Arc::ptr_eq(&l.target, from))
            {
                l.target = target.clone();
                hit = true;
            }
        }
        hit
    }

    /// The newest placement covering `va` and the offset of `va` in its target.
    pub(crate) fn lookup(&self, va: u64) -> Option<(&Arc<T>, u64)> {
        let (_, seg) = self.segs.range(..=va).next_back()?;
        if seg.end <= va {
            return None;
        }
        let l = seg.layers.last()?;
        Some((&l.target, l.offset.checked_add(va - l.start)?))
    }

    /// The targets (as addresses) of every placement overlapping `[start, end)` and of `key`'s
    /// own placement: what a new placement of `key` there can change the resolution of (S3b).
    pub(crate) fn touched(&self, key: u32, start: u64, end: u64) -> Vec<usize> {
        let first = self
            .segs
            .range(..=start)
            .next_back()
            .map_or(start, |(&s, _)| s);
        let mut v: Vec<usize> = self
            .segs
            .range(first..end)
            .filter(|(_, s)| s.end > start)
            .flat_map(|(_, s)| s.layers.iter().map(|l| Arc::as_ptr(&l.target) as usize))
            .collect();
        if self.keys.contains_key(&key) {
            v.extend(
                self.segs
                    .values()
                    .flat_map(|s| s.layers.iter())
                    .filter(|l| l.key == key)
                    .map(|l| Arc::as_ptr(&l.target) as usize),
            );
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    /// Whether `[start, end)` already has [`MAX_LAYERS`] other placements stacked somewhere (nested
    /// aliases would grow the segments' layer lists quadratically).
    fn too_deep(&self, key: u32, start: u64, end: u64) -> bool {
        let first = self
            .segs
            .range(..=start)
            .next_back()
            .map_or(start, |(&s, _)| s);
        self.segs
            .range(first..end)
            .filter(|(_, s)| s.end > start)
            .any(|(_, s)| s.layers.iter().filter(|l| l.key != key).count() >= MAX_LAYERS)
    }

    /// The live placements.
    pub(crate) fn len(&self) -> usize {
        self.keys.len()
    }

    #[cfg(test)]
    fn segments(&self) -> usize {
        self.segs.len()
    }

    /// Splits the segment that strictly contains `at`.
    fn split_at(&mut self, at: u64) {
        let Some((_, seg)) = self.segs.range_mut(..at).next_back() else {
            return;
        };
        if seg.end <= at {
            return;
        }
        let tail = Seg {
            end: seg.end,
            layers: seg.layers.clone(),
        };
        seg.end = at;
        self.segs.insert(at, tail);
    }

    /// Merges touching segments with the same placements around `[lo, hi)`.
    fn merge(&mut self, lo: u64, hi: u64) {
        let first = self.segs.range(..lo).next_back().map_or(lo, |(&s, _)| s);
        let starts: Vec<u64> = self.segs.range(first..=hi).map(|(&s, _)| s).collect();
        let mut prev: Option<u64> = None;
        for s in starts {
            if let Some(p) = prev {
                let same = {
                    let (a, b) = (&self.segs[&p], &self.segs[&s]);
                    a.end == s
                        && a.layers.len() == b.layers.len()
                        && a.layers
                            .iter()
                            .zip(&b.layers)
                            .all(|(x, y)| x.key == y.key && x.seq == y.seq)
                };
                if same {
                    if let Some(seg) = self.segs.remove(&s)
                        && let Some(a) = self.segs.get_mut(&p)
                    {
                        a.end = seg.end;
                    }
                    continue;
                }
            }
            prev = Some(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(m: &VaMap<&'static str>, va: u64) -> Option<(&'static str, u64)> {
        m.lookup(va).map(|(t, o)| (**t, o))
    }

    #[test]
    fn disjoint_and_unmapped() {
        let mut m = VaMap::default();
        assert!(m.insert(1, 0x1000, 0x100, Arc::new("a"), 0));
        assert!(m.insert(2, 0x2000, 0x100, Arc::new("b"), 0x40));
        assert_eq!(at(&m, 0x1000), Some(("a", 0)));
        assert_eq!(at(&m, 0x10ff), Some(("a", 0xff)));
        assert_eq!(at(&m, 0x1100), None, "end is exclusive");
        assert_eq!(at(&m, 0xfff), None);
        assert_eq!(at(&m, 0x2010), Some(("b", 0x50)));
        assert_eq!(at(&m, 0), None);
        assert_eq!(at(&m, u64::MAX), None);
        assert!(!m.insert(3, 0x3000, 0, Arc::new("z"), 0), "empty range");
        assert!(
            !m.insert(3, u64::MAX - 4, 16, Arc::new("z"), 0),
            "wrapping range"
        );
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn overlap_newest_wins_and_removal_shows_older() {
        let mut m = VaMap::default();
        // A heap-sized placement, then two aliased placements inside it (M2).
        m.insert(1, 0x10000, 0x10000, Arc::new("heap"), 0);
        m.insert(2, 0x14000, 0x4000, Arc::new("alias1"), 0);
        m.insert(3, 0x16000, 0x4000, Arc::new("alias2"), 0);
        assert_eq!(at(&m, 0x13fff), Some(("heap", 0x3fff)));
        assert_eq!(at(&m, 0x14000), Some(("alias1", 0)));
        assert_eq!(
            at(&m, 0x16000),
            Some(("alias2", 0)),
            "newest wins where they overlap"
        );
        assert_eq!(at(&m, 0x19fff), Some(("alias2", 0x3fff)));
        assert_eq!(at(&m, 0x1a000), Some(("heap", 0xa000)));
        m.remove(3);
        assert_eq!(
            at(&m, 0x16000),
            Some(("alias1", 0x2000)),
            "the older alias shows again"
        );
        assert_eq!(at(&m, 0x18000), Some(("heap", 0x8000)));
        m.remove(2);
        assert_eq!(at(&m, 0x15000), Some(("heap", 0x5000)));
        assert_eq!(m.segments(), 1, "segments merge back");
        // Re-placing an older key makes it the newest.
        m.insert(2, 0x14000, 0x4000, Arc::new("alias1"), 0);
        m.insert(1, 0x10000, 0x10000, Arc::new("heap"), 0);
        assert_eq!(at(&m, 0x15000), Some(("heap", 0x5000)));
        m.remove(1);
        assert_eq!(at(&m, 0x15000), Some(("alias1", 0x1000)));
        assert_eq!(at(&m, 0x10000), None);
        m.remove(2);
        assert_eq!(m.segments(), 0);
        assert_eq!(m.len(), 0);
        assert!(m.remove(2).is_none());
    }

    #[test]
    fn partial_overlaps() {
        let mut m = VaMap::default();
        m.insert(1, 100, 100, Arc::new("a"), 0); // [100, 200)
        m.insert(2, 150, 100, Arc::new("b"), 0); // [150, 250)
        m.insert(3, 50, 75, Arc::new("c"), 0); // [50, 125)
        assert_eq!(at(&m, 60), Some(("c", 10)));
        assert_eq!(at(&m, 124), Some(("c", 74)));
        assert_eq!(at(&m, 125), Some(("a", 25)));
        assert_eq!(at(&m, 160), Some(("b", 10)));
        assert_eq!(at(&m, 249), Some(("b", 99)));
        m.remove(2);
        assert_eq!(at(&m, 160), Some(("a", 60)));
        assert_eq!(at(&m, 210), None);
        m.remove(3);
        assert_eq!(at(&m, 60), None);
        assert_eq!(at(&m, 110), Some(("a", 10)));
        assert_eq!(m.segments(), 1);
    }

    #[test]
    fn retarget_keeps_age() {
        let mut m = VaMap::default();
        let old = Arc::new("old");
        m.insert(1, 0, 100, old.clone(), 0);
        m.insert(2, 50, 100, Arc::new("top"), 0);
        assert!(m.retarget(1, &old, Arc::new("new")));
        assert!(
            !m.retarget(1, &old, Arc::new("stale")),
            "only the placement that still reads `from` moves"
        );
        assert_eq!(at(&m, 10), Some(("new", 10)));
        assert_eq!(
            at(&m, 60),
            Some(("top", 10)),
            "a switch does not make the placement newest"
        );
        assert!(!m.retarget(9, &old, Arc::new("x")));
        assert_eq!(
            m.remove(1).as_deref(),
            Some(&"new"),
            "removal names the target it read"
        );
        assert_eq!(m.remove(1), None);
    }

    #[test]
    fn many_disjoint() {
        let mut m = VaMap::default();
        for i in 0..10_000u32 {
            m.insert(i, u64::from(i) * 0x1000, 0x800, Arc::new(i), 0);
        }
        assert_eq!(
            m.lookup(0x0123_4000 + 0x10).map(|(t, o)| (**t, o)),
            Some((0x1234, 0x10))
        );
        assert!(m.lookup(0x5800).is_none());
        for i in (0..10_000u32).step_by(2) {
            m.remove(i);
        }
        assert_eq!(m.len(), 5_000);
        assert!(m.lookup(0x2000).is_none());
        assert_eq!(m.lookup(0x3000).map(|(t, _)| **t), Some(3));
    }
}

#[cfg(test)]
mod deep_tests {
    use super::*;

    #[test]
    fn nesting_is_capped_and_offsets_never_overflow() {
        let mut m = VaMap::default();
        for i in 0..MAX_LAYERS as u32 {
            assert!(m.insert(i, u64::from(i), 1000, Arc::new(i), 0));
        }
        assert!(
            !m.insert(999, 500, 10, Arc::new(999), 0),
            "a 65th stacked placement is refused"
        );
        assert!(
            m.insert(999, 5000, 10, Arc::new(999), 0),
            "elsewhere it fits"
        );
        assert!(
            m.insert(3, 3, 1000, Arc::new(3), 0),
            "re-placing an existing key does not count itself"
        );
        let mut m = VaMap::default();
        m.insert(1, 0x1000, 0x100, Arc::new(1), u64::MAX - 4);
        assert!(m.lookup(0x1000).is_some());
        assert!(
            m.lookup(0x1010).is_none(),
            "offset overflow reads as unmapped, never panics"
        );
        let t = Arc::new(7);
        m.insert(2, 0x9000, 16, t.clone(), 0);
        assert!(!m.remove_target(2, &Arc::new(7)), "another Arc: kept");
        assert!(m.remove_target(2, &t));
    }
}
