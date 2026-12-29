//! A small free list of render targets, reused by exact size and format across renders on one
//! device (a UI redraws the same effect graph every frame: the passes ask for the same
//! intermediates each time). Bounded by count and bytes; the oldest entries go first.

use std::collections::VecDeque;

/// Width, height, DXGI format.
pub type Key = (u32, u32, i32);

pub struct Pool<T> {
    free: VecDeque<(Key, u64, T)>,
    bytes: u64,
    max_items: usize,
    max_bytes: u64,
    /// Lookups served from / missed by the free list (trace and tests).
    pub hits: u64,
    pub misses: u64,
}

impl<T> Pool<T> {
    pub fn new(max_items: usize, max_bytes: u64) -> Self {
        Pool {
            free: VecDeque::new(),
            bytes: 0,
            max_items,
            max_bytes,
            hits: 0,
            misses: 0,
        }
    }

    /// A free entry of exactly `key` (the most recently returned one), or None.
    pub fn take(&mut self, key: Key) -> Option<T> {
        match self.free.iter().rposition(|(k, _, _)| *k == key) {
            Some(i) => {
                let (_, b, t) = self.free.remove(i)?;
                self.bytes -= b;
                self.hits += 1;
                Some(t)
            }
            None => {
                self.misses += 1;
                None
            }
        }
    }

    /// Return an entry of `bytes` bytes; evicts the oldest past the limits (an entry larger
    /// than the byte limit is dropped).
    pub fn put(&mut self, key: Key, bytes: u64, t: T) {
        if bytes > self.max_bytes || self.max_items == 0 {
            return;
        }
        self.free.push_back((key, bytes, t));
        self.bytes += bytes;
        while self.free.len() > self.max_items || self.bytes > self.max_bytes {
            match self.free.pop_front() {
                Some((_, b, _)) => self.bytes -= b,
                None => break,
            }
        }
    }

    pub fn len(&self) -> usize {
        self.free.len()
    }

    pub fn is_empty(&self) -> bool {
        self.free.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_by_exact_key_and_stays_bounded() {
        let mut p = Pool::new(3, 1000);
        assert_eq!(p.take((4, 4, 10)), None);
        p.put((4, 4, 10), 100, "a");
        p.put((4, 4, 10), 100, "b");
        p.put((8, 4, 10), 200, "c");
        assert_eq!(p.take((4, 4, 2)), None);
        // most recent of the size first
        assert_eq!(p.take((4, 4, 10)), Some("b"));
        assert_eq!(p.bytes(), 300);
        p.put((1, 1, 10), 100, "d");
        p.put((2, 2, 10), 100, "e");
        // over three entries: "a" (oldest) went
        assert_eq!(p.len(), 3);
        assert_eq!(p.take((4, 4, 10)), None);
        // past the limits: oldest ("c") out until both fit
        p.put((9, 9, 10), 700, "f");
        assert_eq!(p.bytes(), 900);
        assert_eq!(p.take((8, 4, 10)), None);
        assert_eq!(p.take((9, 9, 10)), Some("f"));
        // larger than the limit: not kept
        p.put((99, 99, 10), 5000, "g");
        assert_eq!(p.take((99, 99, 10)), None);
        assert_eq!((p.hits, p.misses), (2, 5));
    }
}
