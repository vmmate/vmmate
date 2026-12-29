//! Upload-heap logic shared by the producer (vmmate-d3d's recorder) and the consumer
//! (vmmate-gpu's executor): heap references, the heap allocator, blit alignment and the
//! plan for an update of a buffer the GPU may still read (design exec-upload-ring,
//! "Zero-copy updates").
//!
//! The contract the executor's zero-copy path (`VMMATE_EXEC_UPLOAD_ZC`) rests on, unchanged
//! since protocol 1.0: the producer rewrites a heap range only after a [`crate::Cmd::Fence`]
//! pushed after every command that references it has been signalled, and the consumer
//! signals a fence only once the GPU completed everything before it. So the GPU may read a
//! referenced range in place (a blit) until that fence, with no copy on the CPU.

use alloc::collections::VecDeque;
use core::ops::Range;

/// A validated range of the upload heap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapRef {
    pub start: usize,
    pub len: usize,
}

impl HeapRef {
    pub fn range(&self) -> Range<usize> {
        self.start..self.start + self.len
    }
}

/// `len` bytes at `offset` of a heap of `heap_len` bytes, or `None` when any part lies
/// outside it (or the numbers overflow). The consumer's only check of a heap reference.
pub fn heap_ref(offset: u64, len: u64, heap_len: usize) -> Option<HeapRef> {
    let start = usize::try_from(offset).ok()?;
    let len = usize::try_from(len).ok()?;
    let end = start.checked_add(len)?;
    (end <= heap_len).then_some(HeapRef { start, len })
}

/// Linear allocator over the upload heap, recycled by fence: positions are monotonic byte
/// counts (offset = position % capacity) and an allocation never straddles the end.
#[derive(Debug)]
pub struct HeapAlloc {
    cap: u64,
    align: u64,
    head: u64,
    tail: u64,
    /// (fence value, heap position): everything below the position is free once the fence
    /// has completed.
    marks: VecDeque<(u64, u64)>,
}

impl HeapAlloc {
    /// A heap of `cap` bytes handing out `align`-aligned offsets (a power of two).
    pub fn new(cap: u64, align: u64) -> Self {
        debug_assert!(align.is_power_of_two());
        HeapAlloc {
            cap,
            align,
            head: 0,
            tail: 0,
            marks: VecDeque::new(),
        }
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    /// The offset of `len` free bytes, or `None` when they are not free yet (or never fit).
    pub fn alloc(&mut self, len: u64) -> Option<u64> {
        let start = self.place(len)?;
        self.head = start + len;
        Some(start % self.cap)
    }

    /// Whether [`alloc`](Self::alloc) of `len` bytes would succeed now (changes nothing).
    pub fn fits(&self, len: u64) -> bool {
        self.place(len).is_some()
    }

    /// The heap position an allocation of `len` bytes would start at, if it fits now.
    fn place(&self, len: u64) -> Option<u64> {
        if len == 0 || len > self.cap {
            return None;
        }
        let mut start = self.head.checked_next_multiple_of(self.align)?;
        let off = start % self.cap;
        if off + len > self.cap {
            start += self.cap - off;
        }
        if start + len - self.tail > self.cap {
            return None;
        }
        Some(start)
    }

    /// Everything allocated so far is released when `fence` completes.
    pub fn mark(&mut self, fence: u64) {
        let last = self.marks.back().map_or(self.tail, |m| m.1);
        if self.head > last {
            self.marks.push_back((fence, self.head));
        }
    }

    /// Fences up to `completed` were signalled: their ranges are free.
    pub fn retire(&mut self, completed: u64) {
        while let Some(&(f, pos)) = self.marks.front() {
            if f > completed {
                break;
            }
            self.tail = pos;
            self.marks.pop_front();
        }
    }

    /// Whether bytes were allocated since the last [`mark`](Self::mark) (no fence frees them yet).
    pub fn unfenced(&self) -> bool {
        self.head > self.marks.back().map_or(self.tail, |m| m.1)
    }

    /// The oldest fence whose completion frees space.
    pub fn oldest_fence(&self) -> Option<u64> {
        self.marks.front().map(|m| m.0)
    }

    /// Bytes allocated and not yet released.
    pub fn in_use(&self) -> u64 {
        self.head - self.tail
    }
}

/// Buffer-to-buffer blits take offsets and sizes in multiples of this (Metal's rule for
/// `copyFromBuffer:toBuffer:` on macOS, kept for heap-sourced blits even though Apple GPUs
/// are not known to need it); other updates go through staging.
pub const BLIT_ALIGN: usize = 4;

/// Whether a buffer blit of `len` bytes from `src` to `dst` meets [`BLIT_ALIGN`].
pub fn blit_aligned(src: usize, dst: usize, len: usize) -> bool {
    len != 0 && (src | dst | len).is_multiple_of(BLIT_ALIGN)
}

/// A partial update of a buffer the GPU may still read leaves at least this many bytes
/// untouched before it is applied by a blit in the stream instead of a rename (which copies
/// the untouched bytes on the CPU).
pub const BLIT_UNTOUCHED_MIN: usize = 64 << 10;

/// How an update of an unpinned buffer the GPU may still read is applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    /// Copy-on-write into a fresh buffer: the untouched ranges and the update are written
    /// on the CPU; commands already encoded keep the old buffer.
    Rename,
    /// A blit ordered with the surrounding work, from the upload heap or staging: nothing
    /// is renamed and the untouched bytes are not copied.
    Blit,
}

/// The plan for writing `offset..offset + n` of a `len`-byte buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BusyUpdate {
    pub how: Busy,
    /// The untouched ranges (before and after the update; either may be empty).
    pub untouched: [Range<usize>; 2],
}

impl BusyUpdate {
    pub fn untouched_bytes(&self) -> usize {
        self.untouched.iter().map(|r| r.len()).sum()
    }
}

/// Plans an update of a buffer the GPU may still read. A blit is taken only when its offset
/// and size meet [`BLIT_ALIGN`] (the staging fallback blits the same range), it leaves
/// at least [`BLIT_UNTOUCHED_MIN`] bytes uncopied, no render pass is open (on a TBDR GPU
/// a blit ends the pass: a store and a load of every attachment; `pass_open` also covers
/// a job being recorded, which a blit would hand over) and the executor never reads the
/// buffer on the CPU (`cpu_read`: index scans, constant-buffer padding, restrides would
/// wait for the blit). `None` when the update is empty or outside the buffer.
pub fn plan_busy_update(
    len: usize,
    offset: usize,
    n: usize,
    pass_open: bool,
    cpu_read: bool,
) -> Option<BusyUpdate> {
    let end = offset.checked_add(n)?;
    if n == 0 || end > len {
        return None;
    }
    let untouched = [0..offset, end..len];
    let blit = !pass_open
        && !cpu_read
        && blit_aligned(offset, offset, n)
        && offset + (len - end) >= BLIT_UNTOUCHED_MIN;
    Some(BusyUpdate {
        how: if blit { Busy::Blit } else { Busy::Rename },
        untouched,
    })
}

#[cfg(test)]
mod tests;
