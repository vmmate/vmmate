// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Chunked arrays of zero-initialised records in anonymous memory (no malloc): objects, handle
//! slots and thread wait blocks. A chunk is mapped on first use and never unmapped, so a
//! record's address stays valid for the life of the process (wakers may touch a thread block
//! after its thread returned; that is harmless by design, see `wait.rs`).

use core::sync::atomic::{AtomicPtr, Ordering};

pub struct Slab<T, const PER: usize, const CHUNKS: usize> {
    chunks: [AtomicPtr<T>; CHUNKS],
}

impl<T, const PER: usize, const CHUNKS: usize> Slab<T, PER, CHUNKS> {
    pub const CAPACITY: usize = PER * CHUNKS;

    pub const fn new() -> Self {
        Slab {
            chunks: [const { AtomicPtr::new(core::ptr::null_mut()) }; CHUNKS],
        }
    }

    /// Record `i` if its chunk is mapped.
    #[inline]
    pub fn get(&self, i: usize) -> Option<&T> {
        if i >= Self::CAPACITY {
            return None;
        }
        let p = self.chunks[i / PER].load(Ordering::Acquire);
        if p.is_null() {
            return None;
        }
        // SAFETY: a mapped chunk of PER zero-initialised records (T is valid all-zero, see
        // `ensure`), never unmapped.
        Some(unsafe { &*p.add(i % PER) })
    }

    /// Maps record `i`'s chunk if needed. `T` must be valid when all-zero.
    pub fn ensure(&self, i: usize) -> bool {
        if i >= Self::CAPACITY {
            return false;
        }
        let slot = &self.chunks[i / PER];
        if !slot.load(Ordering::Acquire).is_null() {
            return true;
        }
        let size = core::mem::size_of::<T>() * PER;
        // SAFETY: anonymous private mapping; zero-filled by the kernel.
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return false;
        }
        if slot
            .compare_exchange(
                core::ptr::null_mut(),
                p.cast(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            // SAFETY: our own unused mapping.
            unsafe { libc::munmap(p, size) };
        }
        true
    }
}

impl<T, const PER: usize, const CHUNKS: usize> Default for Slab<T, PER, CHUNKS> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_map_on_demand() {
        static S: Slab<u64, 16, 4> = Slab::new();
        assert!(S.get(0).is_none());
        assert!(S.ensure(17));
        assert!(S.get(17).is_some() && S.get(31).is_some());
        assert!(S.get(0).is_none() && S.get(32).is_none());
        assert_eq!(*S.get(20).unwrap(), 0);
        assert!(!S.ensure(64));
    }
}
