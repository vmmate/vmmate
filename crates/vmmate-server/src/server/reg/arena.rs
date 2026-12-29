// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The key arena in chunks of 64 slots, each chunk behind its own `Arc` (registry.md section
//! 5.2): a background save's snapshot is a clone of the chunk list (one reference count per 64
//! keys: ~800 for a 50,000-key registry, sequential, instead of one scattered count per key),
//! and a write during the save copies its chunk once (64 slot pointers) and then its key, as a
//! persistent vector path-copies one leaf. Reads index two levels; the chunk list is small
//! (8 bytes per 64 keys) and stays in L1.

use super::Key;
use std::sync::Arc;

const SHIFT: u32 = 6;
pub const CHUNK: usize = 1 << SHIFT;
const MASK: usize = CHUNK - 1;

type Slot = Option<Arc<Key>>;

/// 64 slots = 512 bytes = four 128-byte cache lines.
#[derive(Clone)]
struct Chunk([Slot; CHUNK]);

impl Chunk {
    fn empty() -> Arc<Chunk> {
        Arc::new(Chunk(std::array::from_fn(|_| None)))
    }
}

#[derive(Clone, Default)]
pub struct Arena {
    chunks: Vec<Arc<Chunk>>,
    len: usize,
}

static NONE: Slot = None;

impl Arena {
    pub fn new() -> Arena {
        Arena::default()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    #[cfg_attr(
        not(test),
        allow(dead_code, reason = "clippy len_without_is_empty wants it next to len")
    )]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn get(&self, i: usize) -> Option<&Slot> {
        if i < self.len {
            Some(&self.chunks[i >> SHIFT].0[i & MASK])
        } else {
            None
        }
    }

    /// The slot for writing: its chunk is copied first if a snapshot shares it.
    #[inline]
    pub fn slot_mut(&mut self, i: usize) -> &mut Slot {
        assert!(i < self.len, "arena index {i} out of range {}", self.len);
        &mut Arc::make_mut(&mut self.chunks[i >> SHIFT]).0[i & MASK]
    }

    pub fn push(&mut self, s: Slot) {
        if self.len & MASK == 0 {
            self.chunks.push(Chunk::empty());
        }
        let i = self.len;
        self.len += 1;
        *self.slot_mut(i) = s;
    }

    pub fn reserve_exact(&mut self, n: usize) {
        let want = (self.len + n).div_ceil(CHUNK);
        self.chunks
            .reserve_exact(want.saturating_sub(self.chunks.len()));
    }

    /// Room for `n` more keys in the chunk list, or an error instead of an abort (a hive file
    /// load sizes it from the file); the chunks themselves are allocated as keys are pushed.
    pub fn try_reserve(&mut self, n: usize) -> Result<(), std::collections::TryReserveError> {
        let want = self.len.saturating_add(n).div_ceil(CHUNK);
        self.chunks
            .try_reserve(want.saturating_sub(self.chunks.len()))
    }

    pub fn iter(&self) -> impl Iterator<Item = &Slot> + '_ {
        self.chunks.iter().flat_map(|c| c.0.iter()).take(self.len)
    }

    /// Chunks this arena shares with another clone (host tests).
    #[cfg(test)]
    pub fn shared_chunks(&self) -> usize {
        self.chunks
            .iter()
            .filter(|c| Arc::strong_count(c) > 1)
            .count()
    }
}

impl std::ops::Index<usize> for Arena {
    type Output = Slot;
    #[inline]
    fn index(&self, i: usize) -> &Slot {
        self.get(i).unwrap_or(&NONE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(serial: u64) -> Slot {
        Some(Arc::new(Key::new(vec![b'k' as u16].into(), 0, serial)))
    }

    #[test]
    fn push_across_chunk_edges_and_index() {
        let mut a = Arena::new();
        for i in 0..200u64 {
            a.push(key(i));
        }
        assert_eq!(a.len(), 200);
        assert_eq!(a.chunks.len(), 4);
        for i in 0..200 {
            assert_eq!(a[i].as_ref().unwrap().serial, i as u64);
        }
        assert!(a.get(200).is_none());
        assert!(a[1000].is_none(), "out of range reads as an empty slot");
        assert_eq!(a.iter().count(), 200);
        assert_eq!(
            a.iter().flatten().map(|k| k.serial).sum::<u64>(),
            199 * 200 / 2
        );
    }

    #[test]
    fn a_clone_shares_chunks_and_a_write_copies_only_its_chunk() {
        let mut a = Arena::new();
        for i in 0..256u64 {
            a.push(key(i));
        }
        let snap = a.clone();
        assert_eq!(a.shared_chunks(), 4);
        // a write: its chunk is copied, the others stay shared
        Arc::make_mut(a.slot_mut(70).as_mut().unwrap()).serial = 9999;
        assert_eq!(a.shared_chunks(), 3);
        assert_eq!(
            snap[70].as_ref().unwrap().serial,
            70,
            "the snapshot keeps the old key"
        );
        assert_eq!(a[70].as_ref().unwrap().serial, 9999);
        // the copied chunk's other keys are still shared with the snapshot (not copied)
        assert!(Arc::ptr_eq(
            a[71].as_ref().unwrap(),
            snap[71].as_ref().unwrap()
        ));
        // free and reuse a slot
        *a.slot_mut(3) = None;
        assert!(snap[3].is_some());
        *a.slot_mut(3) = key(5000);
        assert_eq!(snap[3].as_ref().unwrap().serial, 3);
        // pushes after the snapshot never show in it
        a.push(key(256));
        assert_eq!(snap.len(), 256);
        drop(snap);
        assert_eq!(a.shared_chunks(), 0);
    }

    #[test]
    fn reserve_and_iter_of_empty() {
        let mut a = Arena::new();
        assert!(a.is_empty());
        a.reserve_exact(1000);
        assert_eq!(a.iter().count(), 0);
        a.push(None);
        assert_eq!(a.iter().count(), 1);
    }
}
