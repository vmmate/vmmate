//! Hazards by memory range (block ER2, docs/designs/gpu-hazard-ranges.md): which bytes a
//! resource occupies, so footprints of placed (aliasing) resources and of descriptor heaps can
//! be compared byte range by byte range instead of being opaque.
//!
//! - [`Ranges`]: per key (a placement heap) a set of disjoint byte ranges, capped (past the cap
//!   it only grows: more overlaps, never fewer).
//! - [`Mem`]: the memory of one texture or buffer as the executor knows it: its own (by
//!   identity), bytes of a placement heap, or a placement sparse texture's tiles.
//! - [`Named`]: a counted set of [`Mem`]s (what a descriptor heap's records name), answering
//!   whether any of them may share a byte with a given one.
//!
//! Every answer errs towards "shares": a missed overlap would let reordered work see memory in
//! another order than the stream's.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

/// Ranges one [`Ranges`] keeps one by one; past it a key collapses to one span.
pub const MAX_RANGES: usize = 256;

/// Disjoint, sorted, half-open byte ranges per key, merged on insert.
#[derive(Clone, Debug)]
pub struct Ranges<K: Ord + Copy> {
    map: BTreeMap<K, Vec<(u64, u64)>>,
    n: usize,
    /// Even collapsed keys passed the cap: everything overlaps.
    full: bool,
}

impl<K: Ord + Copy> Default for Ranges<K> {
    fn default() -> Self {
        Ranges {
            map: BTreeMap::new(),
            n: 0,
            full: false,
        }
    }
}

impl<K: Ord + Copy> Ranges<K> {
    /// Adds `start..end` of key `k` (an empty range counts as one byte).
    pub fn insert(&mut self, k: K, start: u64, end: u64) {
        if self.full {
            return;
        }
        let end = end.max(start.saturating_add(1));
        let v = self.map.entry(k).or_default();
        // the first range ending at or after start, then every one starting at or before end
        let i = v.partition_point(|r| r.1 < start);
        let mut j = i;
        let (mut s, mut e) = (start, end);
        while j < v.len() && v[j].0 <= e {
            s = s.min(v[j].0);
            e = e.max(v[j].1);
            j += 1;
        }
        v.splice(i..j, [(s, e)]);
        self.n = self.n + 1 - (j - i);
        if self.n > MAX_RANGES {
            let (lo, hi) = (v[0].0, v[v.len() - 1].1);
            self.n -= v.len() - 1;
            *v = vec![(lo, hi)];
            self.full = self.n > MAX_RANGES;
        }
    }

    /// Whether `start..end` of key `k` overlaps a range (an empty range counts as one byte).
    pub fn overlaps(&self, k: K, start: u64, end: u64) -> bool {
        if self.full {
            return true;
        }
        let end = end.max(start.saturating_add(1));
        let Some(v) = self.map.get(&k) else {
            return false;
        };
        let i = v.partition_point(|r| r.1 <= start);
        i < v.len() && v[i].0 < end
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0 && !self.full
    }

    /// Ranges kept one by one.
    pub fn len(&self) -> usize {
        self.n
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.n = 0;
        self.full = false;
    }
}

/// The memory of a texture or buffer (`K`: a placement heap's identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mem<K> {
    /// Memory of its own: only this identity (the root texture or the buffer) reaches it.
    Own(usize),
    /// Bytes `start..end` of placement heap `heap`, which other placed resources may share.
    Placed { heap: K, start: u64, end: u64 },
    /// A placement sparse texture: its tiles may map any byte of a placement heap.
    Sparse,
}

impl<K: PartialEq> Mem<K> {
    /// Whether two memories may share a byte.
    pub fn hits(&self, o: &Mem<K>) -> bool {
        match (self, o) {
            (Mem::Own(a), Mem::Own(b)) => a == b,
            (
                Mem::Placed {
                    heap: h,
                    start: s,
                    end: e,
                },
                Mem::Placed {
                    heap: g,
                    start: t,
                    end: f,
                },
            ) => h == g && s < f && t < e,
            (Mem::Sparse, Mem::Placed { .. } | Mem::Sparse) | (Mem::Placed { .. }, Mem::Sparse) => {
                true
            }
            _ => false,
        }
    }
}

/// A counted set of memories (each added once per reference, removed as often).
#[derive(Clone, Debug)]
pub struct Named<K: Ord + Copy> {
    own: BTreeMap<usize, u32>,
    /// (heap, start, end) -> count.
    placed: BTreeMap<(K, u64, u64), u32>,
    /// The longest placed range ever added per heap (bounds the overlap scan).
    longest: BTreeMap<K, u64>,
    sparse: u32,
}

impl<K: Ord + Copy> Default for Named<K> {
    fn default() -> Self {
        Named {
            own: BTreeMap::new(),
            placed: BTreeMap::new(),
            longest: BTreeMap::new(),
            sparse: 0,
        }
    }
}

fn dec<T: Ord>(m: &mut BTreeMap<T, u32>, key: T) {
    if let Some(n) = m.get_mut(&key) {
        *n -= 1;
        if *n == 0 {
            m.remove(&key);
        }
    }
}

impl<K: Ord + Copy> Named<K> {
    pub fn add(&mut self, m: Mem<K>) {
        match m {
            Mem::Own(id) => *self.own.entry(id).or_default() += 1,
            Mem::Placed { heap, start, end } => {
                *self.placed.entry((heap, start, end)).or_default() += 1;
                let l = self.longest.entry(heap).or_default();
                *l = (*l).max(end.saturating_sub(start));
            }
            Mem::Sparse => self.sparse += 1,
        }
    }

    /// Removes one reference [`Named::add`] added (one never added: nothing).
    pub fn remove(&mut self, m: Mem<K>) {
        match m {
            Mem::Own(id) => dec(&mut self.own, id),
            Mem::Placed { heap, start, end } => dec(&mut self.placed, (heap, start, end)),
            Mem::Sparse => self.sparse = self.sparse.saturating_sub(1),
        }
    }

    /// Whether a member may share a byte with `m`.
    pub fn names(&self, m: &Mem<K>) -> bool {
        match *m {
            Mem::Own(id) => self.own.contains_key(&id),
            Mem::Sparse => self.sparse > 0 || !self.placed.is_empty(),
            Mem::Placed { heap, start, end } => {
                if self.sparse > 0 {
                    return true;
                }
                let Some(&longest) = self.longest.get(&heap) else {
                    return false;
                };
                // only members starting in [start - longest, end) can reach start..end
                let lo = (heap, start.saturating_sub(longest), 0);
                let hi = (heap, end, 0);
                self.placed
                    .range(lo..hi)
                    .any(|(&(_, s, e), _)| s < end && start < e)
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.own.is_empty() && self.placed.is_empty() && self.sparse == 0
    }
}

#[cfg(test)]
mod tests;
